//! Bounded same-pane recovery for lost Codex continuations and capacity refusals.
//! The daemon is the sole owner (no viewer is required). Persist the attempt
//! BEFORE typing native /fork; an uncertain write is never replayed on restart.
use crate::agent_state::{AgentState, Source, State, TurnStatus};
use crate::state::DaemonState;
use crate::workflow::pty_tracker::PtyModeTracker;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Instant;

/// `[codex_recovery]` in daemon.toml. Capacity backoff is measured from each
/// failed turn, not from daemon startup or an earlier attempt. Lost continuation
/// recovery keeps its existing immediate, single-attempt policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub max_attempts: u32,
    pub backoff_secs: [u64; 3],
}

impl Default for Config {
    fn default() -> Self {
        Self { enabled: true, max_attempts: 3, backoff_secs: [60, 180, 600] }
    }
}

impl Config {
    // Owner's three-attempt ceiling cannot be raised by configuration.
    fn limit(&self) -> u32 { self.max_attempts.clamp(1, 3) }
}

const FORK_BIND_SECS: f64 = 30.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    #[default]
    LostContinuation,
    Capacity,
}

pub(crate) fn failed_boundary(agent: &AgentState) -> bool {
    agent.source == Source::Relay
        && agent.state == State::Errored
        && agent.last_turn.status == Some(TurnStatus::Failed)
        && agent.detail.retrying != Some(true)
        && agent.detail.input_pending != Some(true)
        && agent.background.complete
        && agent.background.jobs.is_empty()
        && agent.background.crons.is_empty()
}

fn recoverable(agent: &AgentState) -> bool {
    failed_boundary(agent)
        && matches!(agent.detail.error_kind.as_deref(), Some("previous_response_not_found" | "serverOverloaded"))
}

fn active() -> &'static Mutex<HashSet<String>> {
    static ACTIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ACTIVE.get_or_init(Default::default)
}

pub(crate) fn in_progress(uid: &str) -> bool {
    active().lock().unwrap_or_else(|p| p.into_inner()).contains(uid)
}

struct Permit { uid: String, held: bool }
impl Drop for Permit {
    fn drop(&mut self) {
        if self.held { crate::rotation::unhold(&self.uid, crate::rotation::HoldOwner::CodexRecovery); }
        active().lock().unwrap_or_else(|p| p.into_inner()).remove(&self.uid);
    }
}

fn fork_of(source: &str, target: &str) -> bool {
    fn metadata(path: &str) -> Option<serde_json::Value> {
        let file = std::fs::File::open(path).ok()?;
        let mut row = String::new();
        std::io::BufReader::new(file.take(1024 * 1024)).read_line(&mut row).ok()?;
        let value: serde_json::Value = serde_json::from_str(&row).ok()?;
        (value["type"] == "session_meta").then(|| value["payload"].clone())
    }
    let (Some(from), Some(to)) = (metadata(source), metadata(target)) else { return false; };
    from["id"].as_str().is_some_and(|id|
        to["forked_from_id"].as_str().or_else(|| to["forkedFromId"].as_str()) == Some(id))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Receipt {
    version: u32,
    source_transcript: String,
    claimed_at: f64,
    phase: String,
    target_transcript: Option<String>,
    #[serde(default = "first_attempt")]
    attempts: u32,
    #[serde(default)]
    reason: Reason,
    #[serde(default)]
    error_kind: Option<String>,
    #[serde(default)]
    failure_at: Option<f64>,
    #[serde(default)]
    alert_reason: Option<String>,
    #[serde(default)]
    alert_id: Option<String>,
}

fn first_attempt() -> u32 { 1 }

fn receipt_path(base: &Path, uid: &str) -> Option<PathBuf> {
    if uid.is_empty() || uid.len() > 128
        || !uid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(base.with_file_name(format!("daemon-codex-recovery-{uid}.json")))
}

fn load(path: &Path) -> std::io::Result<Option<Receipt>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let receipt: Receipt = serde_json::from_slice(&bytes)?;
            if !matches!(receipt.version, 1 | 2) || !receipt.claimed_at.is_finite()
                || !(1..=3).contains(&receipt.attempts)
                || receipt.failure_at.is_some_and(|at| !at.is_finite())
            {
                return Err(std::io::Error::other("unsupported Codex recovery receipt"));
            }
            Ok(Some(receipt))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn save(path: &Path, receipt: &Receipt) -> std::io::Result<()> {
    crate::state::write_json_atomic(path, &serde_json::to_string(receipt)?, true)
}

/// Small durable receipt summary for authorized transcript reads.
pub(crate) fn status(base: &Path, uid: &str) -> Option<serde_json::Value> {
    let receipt = load(&receipt_path(base, uid)?).ok()??;
    Some(serde_json::json!({"phase": receipt.phase, "attempts": receipt.attempts,
        "reason": receipt.reason, "error_kind": receipt.error_kind}))
}

/// Only a completed, post-attempt turn rearms the episode. Another failure can
/// spend a remaining capacity attempt, but cannot reset its budget.
fn successful_since(agent: &AgentState, receipt: &Receipt) -> bool {
    agent.source == Source::Relay
        && agent.last_turn.status == Some(TurnStatus::Completed)
        && agent.last_turn.ended_at.is_some_and(|at| at > receipt.claimed_at)
}

/// Older live relays expose only `other`/`serverOverloaded`. For those,
/// require the exact terminal error immediately before the current composer,
/// in the rendered screen (not raw replay/history). Never match arbitrary prose.
fn legacy_error_screen(screen: &str) -> bool {
    let compact: String = screen.chars().filter(|c| !c.is_whitespace()).collect();
    let Some((before, _)) = compact.rsplit_once('›') else { return false; };
    let Some((_, error)) = before.rsplit_once('■') else { return false; };
    matches!(error,
        "streamdisconnectedbeforecompletion:Previousresponsewasnotfound;retrywithoutprevious_response_id."
        | "Previousresponsewasnotfound;retrywithoutprevious_response_id.")
}

fn capacity_error_screen(screen: &str) -> bool {
    let compact: String = screen.chars().filter(|c| !c.is_whitespace()).collect();
    let Some((before, _)) = compact.rsplit_once('›') else { return false; };
    let Some((_, error)) = before.rsplit_once('■') else { return false; };
    let error = error.strip_prefix("streamdisconnectedbeforecompletion:").unwrap_or(error);
    matches!(error, "Selectedmodelisatcapacity" | "Selectedmodelisatcapacity."
        | "Selectedmodelisatcapacity.Pleasetryadifferentmodel.")
}

fn reason(agent: &AgentState, screen: &str) -> Option<Reason> {
    if recoverable(agent) {
        return Some(if agent.detail.error_kind.as_deref() == Some("serverOverloaded") {
            Reason::Capacity
        } else { Reason::LostContinuation });
    }
    if !failed_boundary(agent) { return None; }
    match agent.detail.error_kind.as_deref() {
        Some("other") if capacity_error_screen(screen) => Some(Reason::Capacity),
        Some("other") if legacy_error_screen(screen) => Some(Reason::LostContinuation),
        _ => None,
    }
}

fn later_failure(agent: &AgentState, receipt: &Receipt) -> bool {
    failed_boundary(agent) && agent.last_turn.ended_at.is_some_and(|at| at > receipt.claimed_at)
}

fn attempt_due(agent: &AgentState, config: &Config, attempts: u32, now: f64) -> bool {
    attempts < config.limit() && agent.last_turn.ended_at
        .filter(|at| at.is_finite())
        .is_some_and(|at| now >= at + config.backoff_secs[attempts.min(2) as usize] as f64)
}

struct Target {
    uid: String,
    receipt: PathBuf,
    transcript: String,
    agent: AgentState,
    input: crate::session::InputHandle,
    fanout: Arc<crate::session::PtyByteFanout>,
    cols: u16,
    rows: u16,
    captured: Instant,
    messaging_root: PathBuf,
    label: String,
    config: Config,
    state: Weak<Mutex<DaemonState>>,
    _permit: Option<Permit>,
}

/// Called by the existing single agent-state ticker. No I/O or writes while
/// DaemonState is locked. Queued workers hold only handles to that exact process.
pub(crate) fn tick(state: &Arc<Mutex<DaemonState>>) {
    let targets: Vec<_> = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if st.restarting { return; }
        if !st.config.codex_recovery.enabled { return; }
        let Some(base) = &st.daemon_sessions_path else { return; };
        st.sessions.iter().filter_map(|(uid, s)| {
            if s.session_type != "codex" || s.last_exit.kernel_set()
                || s.workflow_run_id.is_some() || s.continuous_task_id.is_some()
                || crate::rotation::in_progress(uid) || crate::handoff::in_progress(uid)
                || crate::claude_recovery::admission_blocked(uid)
                || in_progress(uid)
            { return None; }
            let agent = crate::agent_state::current(s);
            // Successful turns also visit the receipt to rearm it. Idle after
            // a fork visits it to verify the new binding and queue continuation.
            if agent.source != Source::Relay { return None; }
            // All lifecycle admissions share DaemonState -> registry order.
            // Reserve before dropping that mutex, so handoff/rotation cannot
            // replace this process while the recovery worker types into it.
            let receipt = receipt_path(base, uid)?;
            let transcript = s.transcript_path.clone()?;
            active().lock().unwrap_or_else(|p| p.into_inner()).insert(uid.clone());
            Some(Target {
                uid: uid.clone(), receipt,
                transcript, agent,
                input: s.input_handle(), fanout: Arc::clone(&s.fanout),
                cols: s.last_cols, rows: s.last_rows, captured: Instant::now(),
                messaging_root: st.messaging_root.clone(),
                label: s.title.clone(), config: st.config.codex_recovery.clone(),
                state: Arc::downgrade(state), _permit: Some(Permit { uid: uid.clone(), held: false }),
            })
        }).collect()
    };
    for target in targets {
        if let Err(e) = step(target) {
            eprintln!("cm-daemon: Codex recovery skipped: {e}");
        }
    }
}

/// Uses notify_user's self-scoped durable Owner queue. Never replaces another
/// pending alert; keep the stopped receipt eligible for delivery once it clears.
fn stop_and_alert(target: &Target, receipt: &mut Receipt, why: &str) -> std::io::Result<()> {
    if receipt.alert_reason.is_none() {
        receipt.phase = "stopped".into();
        receipt.alert_reason = Some(why.into());
        save(&target.receipt, receipt)?;
        eprintln!("cm-daemon: Codex recovery {} stopped after {} attempts: {why}", target.uid, receipt.attempts);
    }
    if receipt.alert_id.is_some() { return Ok(()); }
    let Some(state) = target.state.upgrade() else { return Ok(()); };
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    if st.restarting { return Ok(()); }
    let message = format!(
        "Codex recovery stopped for {} (uid {}): provider capacity refusal ({}) after {} native /fork attempts. {}. Automatic recovery is held until a later successful completed turn.",
        target.label, target.uid, receipt.error_kind.as_deref().unwrap_or("provider capacity refusal"),
        receipt.attempts, receipt.alert_reason.as_deref().unwrap_or(why));
    // Reconcile a crash after the queue persisted but before this receipt did.
    let pending = crate::owner_attention::snapshot(&st).map_err(std::io::Error::other)?;
    let id = if let Some(alert) = pending.get(&target.uid).filter(|a| a.message == message) {
        Some(alert.id.clone())
    } else {
        crate::owner_attention::raise_system(&st, &target.uid, &message).map_err(std::io::Error::other)?
    };
    if let Some(id) = id {
        receipt.alert_id = Some(id);
        save(&target.receipt, receipt)?;
    }
    Ok(())
}

fn step(target: Target) -> std::io::Result<()> {
    step_at(target, crate::agent_state::unix_now())
}

fn step_at(mut target: Target, now: f64) -> std::io::Result<()> {
    if !target.config.enabled { return Ok(()); }
    let mut previous = None;
    if let Some(mut receipt) = load(&target.receipt)? {
        if matches!(receipt.phase.as_str(), "claimed" | "submitted" | "write_failed_or_uncertain")
            && target.transcript != receipt.source_transcript
            && fork_of(&receipt.source_transcript, &target.transcript)
        {
            // A fresh thread binding is the receipt, never PTY repaint alone.
            receipt.phase = "forked".into();
            receipt.target_transcript = Some(target.transcript.clone());
            save(&target.receipt, &receipt)?;
            eprintln!("cm-daemon: native Codex recovery fork verified for {} (attempt {})", target.uid, receipt.attempts);
        }
        if receipt.phase == "forked" && target.agent.state == State::Idle
            && target.agent.background.complete && target.agent.background.jobs.is_empty()
            && !successful_since(&target.agent, &receipt)
        {
            // Durable native notification, not a duplicate of the failed prompt.
            // The agent must reconcile side effects before continuing its task.
            let id = format!("codex-recovery-{}", (receipt.claimed_at * 1e6) as u64);
            let marker = format!("[cm-codex-recovery {id}]");
            let cause = match receipt.reason {
                Reason::LostContinuation => "a lost provider continuation",
                Reason::Capacity => "a provider capacity refusal; the conversation is retained",
            };
            let body = format!("{marker} CM automatically ran native /fork after {cause} (attempt {}). Your CM identity, task and workspace are unchanged. Reconcile the retained conversation, board, inbox and any in-flight work, then continue the interrupted request. Verify prior side effects before repeating them.", receipt.attempts);
            crate::notifications::publish(&target.messaging_root, &target.uid, &id,
                "codex-recovery", &body, &marker)?;
            receipt.phase = "resume_queued".into();
            save(&target.receipt, &receipt)?;
        }
        if successful_since(&target.agent, &receipt) {
            // Persist rearming before a later failure; preserve the receipt.
            if receipt.phase != "rearmed" {
                if let (Some(state), Some(id)) = (target.state.upgrade(), receipt.alert_id.as_deref()) {
                    let st = state.lock().unwrap_or_else(|p| p.into_inner());
                    crate::owner_attention::clear_system(&st, &target.uid, id).map_err(std::io::Error::other)?;
                }
                receipt.phase = "rearmed".into();
                save(&target.receipt, &receipt)?;
            }
        }
        if receipt.phase != "rearmed" {
            if receipt.phase == "stopped" {
                stop_and_alert(&target, &mut receipt, "recovery stopped")?;
                return Ok(());
            }
            // An unbound/ambiguous command is NEVER replayed, even after a
            // restart or backoff. Alert early rather than fabricate safe retries.
            if receipt.reason == Reason::Capacity
                && matches!(receipt.phase.as_str(), "claimed" | "submitted" | "write_failed_or_uncertain")
                && now >= receipt.claimed_at + FORK_BIND_SECS
            {
                stop_and_alert(&target, &mut receipt, "fork did not bind within 30 seconds; its write may have succeeded")?;
                return Ok(());
            }
            if !matches!(receipt.phase.as_str(), "forked" | "resume_queued")
                || !later_failure(&target.agent, &receipt) { return Ok(()); }
            // The third fork itself isn't failure: wait for a later failed
            // turn (of any error kind), or the unbound timeout above.
            if receipt.reason == Reason::Capacity && receipt.attempts >= target.config.limit() {
                receipt.error_kind = target.agent.detail.error_kind.clone();
                stop_and_alert(&target, &mut receipt, "attempt budget exhausted; the session errored again")?;
                return Ok(());
            }
            previous = Some(receipt);
        }
    }
    if !failed_boundary(&target.agent) { return Ok(()); }
    if !matches!(target.agent.detail.error_kind.as_deref(),
        Some("previous_response_not_found" | "other" | "serverOverloaded")) { return Ok(()); }
    // Unchanged errors can sit for hours. Parse a replay only on new output or
    // a new failed turn, not a MiB per errored session on every one-second tick.
    type ScanKey = (u64, u64, String, Option<String>, Option<u64>);
    // bool: a valid capacity screen deferred only by the clock. Revisit that
    // screen when due, without reparsing a MiB on every backoff tick.
    static SCANNED: OnceLock<Mutex<HashMap<String, (ScanKey, bool)>>> = OnceLock::new();
    let attempts = previous.as_ref().map_or(0, |r| r.attempts);
    let cursor = target.fanout.snapshot_since(Some(u64::MAX)).cursor;
    let key = (cursor, target.agent.turn_seq, target.transcript.clone(), target.agent.detail.error_kind.clone(),
        target.agent.last_turn.ended_at.map(f64::to_bits));
    {
        let scanned = SCANNED.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, capacity)) = scanned.get(&target.uid).filter(|(cached, _)| cached == &key) {
            if !capacity || (attempts < target.config.limit()
                && !attempt_due(&target.agent, &target.config, attempts, now)) { return Ok(()); }
        }
    }
    let snapshot = target.fanout.snapshot_since(None);
    if snapshot.closed { return Ok(()); }
    // Startup keyboard escapes can be older than the retained replay ring.
    // The fanout tracks their live state independently and restores it across
    // brain adoption. A later output change still cancels the guarded write.
    let keyboard = target.fanout.keyboard().0;
    let mut screen = PtyModeTracker::with_size(target.cols.max(1) as usize, target.rows.max(1) as usize);
    screen.feed(&snapshot.bytes, Instant::now());
    let mode = keyboard.or_else(|| screen.composer_ready().then(|| screen.term_mode()));
    let cause = reason(&target.agent, &screen.visible_text());
    if mode.is_none() || !screen.codex_recovery_composer_ready() || cause.is_none()
    {
        // Cache only screen-dependent refusals. Quiet windows and filesystem
        // failures can clear without new output and must remain eligible.
        let mut scanned = SCANNED.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
        if scanned.len() >= 512 { scanned.clear(); }
        scanned.insert(target.uid.clone(), (key, false));
        return Ok(());
    }
    let cause = if previous.as_ref().is_some_and(|r| r.reason == Reason::Capacity) {
        Reason::Capacity
    } else { cause.unwrap() };
    if cause == Reason::Capacity {
        if attempts >= target.config.limit() {
            if let Some(mut receipt) = previous {
                receipt.reason = Reason::Capacity;
                receipt.error_kind = target.agent.detail.error_kind.clone();
                stop_and_alert(&target, &mut receipt, "attempt budget exhausted; the session errored again")?;
            }
            return Ok(());
        }
        if !attempt_due(&target.agent, &target.config, attempts, now) {
            let mut scanned = SCANNED.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
            if scanned.len() >= 512 { scanned.clear(); }
            scanned.insert(target.uid.clone(), (key, true));
            return Ok(());
        }
    } else if attempts != 0 {
        let mut scanned = SCANNED.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
        if scanned.len() >= 512 { scanned.clear(); }
        scanned.insert(target.uid.clone(), (key, false));
        return Ok(()); // Keep continuation-loss recovery's single attempt.
    }
    // Do not wait out a draft: leave the error visible for the operator.
    if target.input.operator_quiet_for().is_some_and(|gap| gap.as_secs() < 2) { return Ok(()); }
    let mut receipt = Receipt { version: 2, source_transcript: target.transcript,
        claimed_at: now, phase: "claimed".into(), target_transcript: None,
        attempts: attempts + 1, reason: cause, error_kind: target.agent.detail.error_kind.clone(),
        failure_at: target.agent.last_turn.ended_at, alert_reason: None, alert_id: None };
    if let Some(state) = target.state.upgrade() {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if st.restarting || !st.config.codex_recovery.enabled
            || !crate::rotation::hold(&st, &target.uid, crate::rotation::HoldOwner::CodexRecovery) {
            return Ok(());
        }
        if let Some(permit) = target._permit.as_mut() { permit.held = true; }
    }
    save(&target.receipt, &receipt)?;
    let path = target.receipt.clone();
    let uid = target.uid.clone();
    let enter = crate::workflow::pty_tracker::enter_bytes_for_mode(mode.unwrap()).to_vec();
    let spawn_path = path.clone();
    let mut spawn_failure = receipt.clone();
    let spawned = std::thread::Builder::new().name(format!("cm-codex-recovery-{uid}")).spawn(move || {
        let _permit = target._permit;
        eprintln!("cm-daemon: Codex recovery {uid}: {:?}; native /fork attempt {} (error {:?})",
            receipt.reason, receipt.attempts, receipt.error_kind);
        let result = (|| {
            let Some(_native_guard) = crate::notifications::recovery_input_guard(&target.messaging_root,
                &uid, target.agent.last_turn.ended_at.unwrap_or(0.0))? else { return Ok(false); };
            target.input.write_codex_recovery_fork(target.captured,
                target.agent.turn_seq, target.agent.last_turn.ended_at,
                target.agent.detail.error_kind.as_deref(), &enter, || {
                    let now = target.fanout.snapshot_since(Some(snapshot.cursor));
                    !now.closed && now.cursor == snapshot.cursor
                })
        })();
        receipt.phase = match result {
            Ok(true) => "submitted",
            Ok(false) => "cancelled_input_or_state_changed",
            Err(_) => "write_failed_or_uncertain",
        }.into();
        if let Err(e) = save(&path, &receipt) {
            eprintln!("cm-daemon: Codex recovery receipt update failed for {uid}: {e}");
        }
        eprintln!("cm-daemon: Codex recovery {uid}: {} (attempt {}; this command will not be replayed)", receipt.phase, receipt.attempts);
        // Retain the lifecycle reservation until the fork binds, or a bounded
        // timeout. A restart can still proceed; the durable receipt forbids replay.
        let until = Instant::now() + std::time::Duration::from_secs(30);
        while receipt.phase == "submitted" && Instant::now() < until {
            let Some(state) = target.state.upgrade() else { break; };
            let st = state.lock().unwrap_or_else(|p| p.into_inner());
            if st.restarting || st.sessions.get(&uid).is_none_or(|s|
                s.last_exit.kernel_set() || s.transcript_path.as_deref() != Some(&receipt.source_transcript))
            { break; }
            drop(st);
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    });
    if let Err(e) = spawned {
        spawn_failure.phase = "worker_unavailable".into();
        save(&spawn_path, &spawn_failure)?;
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn failed() -> AgentState {
        serde_json::from_value(json!({"state":"errored","since":100.0,
            "detail":{"error_kind":"previous_response_not_found"}, "source":"relay",
            "observed_at":100.0,"turn_seq":2,"last_turn":{"ended_at":100.0,"status":"failed"},
            "background":{"complete":true}})).unwrap()
    }

    #[test]
    fn only_exact_terminal_error_without_background_work_is_recoverable() {
        let expected = failed();
        assert!(recoverable(&expected));
        let mut capacity = expected.clone(); capacity.detail.error_kind = Some("serverOverloaded".into());
        assert!(recoverable(&capacity));
        for kind in ["other", "usageLimitExceeded", "rate_limit", "api_error"] {
            let mut a = expected.clone(); a.detail.error_kind = Some(kind.into());
            assert!(!recoverable(&a), "{kind}");
        }
        let mut a = expected.clone(); a.source = Source::Hooks; assert!(!recoverable(&a));
        let mut a = expected.clone(); a.state = State::Working; assert!(!recoverable(&a));
        let mut a = expected.clone(); a.detail.retrying = Some(true); assert!(!recoverable(&a));
        let mut a = expected.clone(); a.detail.input_pending = Some(true); assert!(!recoverable(&a));
        let mut a = expected.clone(); a.background.complete = false; assert!(!recoverable(&a));
        let mut a = expected; a.last_turn.status = Some(TurnStatus::Completed); assert!(!recoverable(&a));
    }

    #[test]
    fn receipt_survives_restart_and_only_new_success_rearms() {
        let d = tempfile::tempdir().unwrap(); let p = d.path().join("receipt.json");
        let r = Receipt { version:1, source_transcript:"old".into(), claimed_at:101.0,
            phase:"claimed".into(), target_transcript:None, attempts:1, reason:Reason::LostContinuation,
            error_kind:None, failure_at:None, alert_reason:None, alert_id:None };
        save(&p, &r).unwrap();
        let loaded = load(&p).unwrap().unwrap();
        let mut a = failed(); assert!(!successful_since(&a, &loaded));
        a.last_turn.ended_at = Some(102.0); assert!(!successful_since(&a, &loaded));
        a.last_turn.status = Some(TurnStatus::Completed); assert!(successful_since(&a, &loaded));
        a.last_turn.ended_at = Some(100.0); assert!(!successful_since(&a, &loaded));
        std::fs::write(&p, "broken").unwrap(); assert!(load(&p).is_err());
        assert!(receipt_path(&p, "../../bad").is_none());
    }

    #[test]
    fn old_relays_require_exact_rendered_error_at_the_composer() {
        let error = "■ stream disconnected before completion: Previous response was not found; retry without previous_response_id.";
        assert!(legacy_error_screen(&format!("{error}\n› Ask Codex to do anything")));
        for screen in [format!("{error}\n■ server overloaded\n›"),
            format!("quoted {error}\nassistant response\n›"),
            "previous_response_not_found\n›".into(),
            "■ Rate limit exceeded\n›".into()] {
            assert!(!legacy_error_screen(&screen), "{screen}");
        }
    }

    fn fixture(dir: &Path) -> (Target, Arc<Mutex<Vec<(Instant, Vec<u8>)>>>) {
        let now = crate::agent_state::unix_now();
        let (input, writes) = crate::session::InputHandle::test_handle_capturing();
        let cell = input.test_agent_state();
        {
            let mut c = cell.lock().unwrap();
            c.inputs.relay = Some(serde_json::from_value(json!({
                "backend_connected":true,"foreground":"idle","observed_at":now,
                "turn_seq":1,"turn_started_at":now-10.0,
                "last_turn":{"ended_at":now-2.0,"status":"failed"},
                "error_kind":"other","background":{"complete":true}
            })).unwrap());
            c.inputs.background.complete = true;
        }
        let agent = cell.lock().unwrap().recompute(now);
        assert!(failed_boundary(&agent));
        let fanout = Arc::new(crate::session::PtyByteFanout::new(4096));
        fanout.push("\x1b[>1u\x1b[?25h\x1b[H■ stream disconnected before completion: Previous response was not found; retry without previous_response_id.\r\n› Ask Codex to do anything\x1b[2;3H".as_bytes());
        (Target { uid:"test-1".into(), receipt:dir.join("receipt.json"),
            transcript:"old.jsonl".into(), agent, input, fanout,
            cols:160, rows:24,captured:Instant::now(),messaging_root:dir.into(),
            label:"Capacity test".into(), config:Config { backoff_secs:[0,0,0], ..Config::default() },
            state:Weak::new(),_permit:None }, writes)
    }

    #[test]
    fn capacity_error_session_forks() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = fixture(d.path());
        target.uid = "capacity-red".into();
        target.agent.detail.error_kind = Some("serverOverloaded".into());
        target.input.test_agent_state().lock().unwrap().inputs.relay.as_mut().unwrap()
            .error_kind = Some("serverOverloaded".into());
        target.fanout.push("\x1b[2J\x1b[H■ Selected model is at capacity\r\n› Ask Codex to do anything\x1b[2;3H".as_bytes());
        step(target).unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while load(&d.path().join("receipt.json")).unwrap().is_none_or(|r| r.phase == "claimed") && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let got: Vec<u8> = writes.lock().unwrap().iter().flat_map(|(_, b)| b.clone()).collect();
        assert_eq!(got, b"/fork\x1b[13u");
    }

    fn capacity_fixture(dir: &Path, uid: &str) -> (Target, Arc<Mutex<Vec<(Instant, Vec<u8>)>>>) {
        let (mut target, writes) = fixture(dir);
        target.uid = uid.into();
        target.agent.detail.error_kind = Some("serverOverloaded".into());
        target.input.test_agent_state().lock().unwrap().inputs.relay.as_mut().unwrap()
            .error_kind = Some("serverOverloaded".into());
        target.fanout.push("\x1b[2J\x1b[H■ Selected model is at capacity. Please try a different model.\r\n› Ask Codex to do anything\x1b[2;3H".as_bytes());
        (target, writes)
    }

    fn failure_at(target: &mut Target, at: f64) {
        target.agent.last_turn.ended_at = Some(at);
        target.input.test_agent_state().lock().unwrap().inputs.relay.as_mut().unwrap()
            .last_turn.ended_at = Some(at);
    }

    fn submitted(dir: &Path) -> Receipt {
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let receipt = load(&dir.join("receipt.json")).unwrap().unwrap();
            if receipt.phase != "claimed" {
                assert_eq!(receipt.phase, "submitted");
                return receipt;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn capacity_receipt(phase: &str, attempts: u32, claimed_at: f64) -> Receipt {
        Receipt { version:2, source_transcript:"old.jsonl".into(), claimed_at,
            phase:phase.into(), target_transcript:Some("fork.jsonl".into()), attempts,
            reason:Reason::Capacity, error_kind:Some("serverOverloaded".into()),
            failure_at:Some(claimed_at-1.0), alert_reason:None, alert_id:None }
    }

    #[test]
    fn capacity_config_defaults_disable_and_hard_ceiling() {
        let default: crate::config::DaemonConfig = toml::from_str("").unwrap();
        assert_eq!(default.codex_recovery, Config::default());
        let configured: crate::config::DaemonConfig = toml::from_str(
            "[codex_recovery]\nenabled = false\nmax_attempts = 99\nbackoff_secs = [1, 2, 3]").unwrap();
        assert!(!configured.codex_recovery.enabled);
        assert_eq!(configured.codex_recovery.limit(), 3);
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), "disabled-capacity");
        target.config = configured.codex_recovery;
        step(target).unwrap();
        assert!(writes.lock().unwrap().is_empty());
        assert!(!d.path().join("receipt.json").exists());
    }

    #[test]
    fn capacity_backoff_is_from_each_failure_and_does_not_cache_quiet_ticks() {
        let config = Config::default();
        let mut agent = failed();
        for (attempts, failure, delay) in [(0,100.0,60.0), (1,250.0,180.0), (2,500.0,600.0)] {
            agent.last_turn.ended_at = Some(failure);
            assert!(!attempt_due(&agent, &config, attempts, failure+delay-0.01));
            assert!(attempt_due(&agent, &config, attempts, failure+delay));
        }
        assert!(!attempt_due(&agent, &config, 3, 100000.0));
        agent.last_turn.ended_at = None;
        assert!(!attempt_due(&agent, &config, 0, 100000.0));

        let d = tempfile::tempdir().unwrap();
        let now = crate::agent_state::unix_now();
        let (mut target, writes) = capacity_fixture(d.path(), "capacity-backoff");
        target.config = config.clone(); failure_at(&mut target, now);
        step_at(target, now+59.99).unwrap();
        assert!(writes.lock().unwrap().is_empty());
        assert!(!d.path().join("receipt.json").exists());
        let (mut target, writes) = capacity_fixture(d.path(), "capacity-backoff");
        target.config = config; failure_at(&mut target, now);
        step_at(target, now+60.0).unwrap();
        assert_eq!(submitted(d.path()).attempts, 1);
        assert_eq!(writes.lock().unwrap().len(), 2);
    }

    #[test]
    fn old_capacity_screen_is_exact_at_the_composer_and_obeys_failed_boundary() {
        let mut agent = failed(); agent.detail.error_kind = Some("other".into());
        let error = "■ Selected model is at capacity. Please try a different model.";
        assert_eq!(reason(&agent, &format!("{error}\n›")), Some(Reason::Capacity));
        for screen in [format!("{error}\n■ some other error\n›"),
            format!("{error}\nassistant prose\n›"), format!("quoted {error}\nmore prose\n›"),
            "Selected model is at capacity\n›".into(), "■ Selected model is at capacity soon\n›".into()] {
            assert_eq!(reason(&agent, &screen), None, "{screen}");
        }
        agent.detail.retrying = Some(true);
        assert_eq!(reason(&agent, &format!("{error}\n›")), None);
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), "legacy-capacity");
        target.agent.detail.error_kind = Some("other".into());
        target.input.test_agent_state().lock().unwrap().inputs.relay.as_mut().unwrap().error_kind = Some("other".into());
        step(target).unwrap();
        assert_eq!(submitted(d.path()).reason, Reason::Capacity);
        assert_eq!(writes.lock().unwrap().len(), 2);
    }

    #[test]
    fn three_verified_forks_then_failure_alerts_once_even_after_ack_and_restart() {
        let d = tempfile::tempdir().unwrap();
        let uid = "capacity-three";
        let mut transcript = d.path().join("source.jsonl");
        let mut thread = "source".to_owned();
        std::fs::write(&transcript, json!({"type":"session_meta","payload":{"id":thread}}).to_string()).unwrap();
        for attempt in 1..=3 {
            let (mut target, writes) = capacity_fixture(d.path(), uid);
            target.transcript = transcript.to_string_lossy().into_owned();
            failure_at(&mut target, crate::agent_state::unix_now());
            step(target).unwrap();
            assert_eq!(submitted(d.path()).attempts, attempt);
            assert_eq!(writes.lock().unwrap().len(), 2);
            let next = d.path().join(format!("fork-{attempt}.jsonl"));
            let next_thread = format!("fork-{attempt}");
            std::fs::write(&next, json!({"type":"session_meta","payload":{"id":next_thread,"forked_from_id":thread}}).to_string()).unwrap();
            let (mut bound, no_writes) = capacity_fixture(d.path(), uid);
            bound.transcript = next.to_string_lossy().into_owned(); bound.agent.state = State::Idle;
            step(bound).unwrap();
            assert!(no_writes.lock().unwrap().is_empty());
            assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().phase, "resume_queued");
            let (events, _) = crate::notifications::snapshot(d.path(), uid).unwrap();
            assert_eq!(events.len(), attempt as usize);
            assert!(events.iter().all(|e| e["text"].as_str().unwrap().contains("provider capacity refusal; the conversation is retained")));
            transcript = next; thread = next_thread;
        }
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(d.path().join("daemon-sessions.json"));
        daemon.messaging_root = d.path().into();
        let state = Arc::new(Mutex::new(daemon));
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        let (mut failure, writes) = capacity_fixture(d.path(), uid);
        failure.transcript = transcript.to_string_lossy().into_owned();
        failure.state = Arc::downgrade(&state); failure_at(&mut failure, crate::agent_state::unix_now());
        step(failure).unwrap();
        assert!(writes.lock().unwrap().is_empty());
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        assert_eq!(alerts.len(), 1);
        let alert = &alerts[uid];
        assert_eq!(alert.session_uid, uid);
        assert!(alert.message.contains("Capacity test"));
        assert!(alert.message.contains(uid));
        assert!(alert.message.contains("provider capacity refusal (serverOverloaded) after 3 native /fork attempts"));
        assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().alert_id.as_deref(), Some(alert.id.as_str()));
        crate::owner_attention::clear_system(&state.lock().unwrap(), uid, &alert.id).unwrap();
        // Fresh targets only use disk state: equivalent to another brain/tick.
        for _ in 0..2 {
            let (mut restart, writes) = capacity_fixture(d.path(), uid);
            restart.state = Arc::downgrade(&state);
            step(restart).unwrap();
            assert!(writes.lock().unwrap().is_empty());
            assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        }
    }

    #[test]
    fn successful_completed_turn_rearms_a_spent_capacity_episode() {
        let d = tempfile::tempdir().unwrap();
        let now = crate::agent_state::unix_now();
        save(&d.path().join("receipt.json"), &capacity_receipt("stopped", 3, now-10.0)).unwrap();
        let (mut success, _) = capacity_fixture(d.path(), "capacity-rearm");
        success.agent.state = State::Idle;
        success.agent.last_turn.status = Some(TurnStatus::Completed);
        success.agent.last_turn.ended_at = Some(now);
        step(success).unwrap();
        assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().phase, "rearmed");
        let (target, _) = capacity_fixture(d.path(), "capacity-rearm");
        step(target).unwrap();
        assert_eq!(submitted(d.path()).attempts, 1);
    }

    #[test]
    fn uncertain_or_unbound_receipts_never_replay_on_restart_and_alert() {
        for phase in ["claimed", "submitted", "write_failed_or_uncertain"] {
            let d = tempfile::tempdir().unwrap();
            let mut daemon = DaemonState::new();
            daemon.daemon_sessions_path = Some(d.path().join("daemon-sessions.json"));
            daemon.messaging_root = d.path().into();
            let state = Arc::new(Mutex::new(daemon));
            let now = crate::agent_state::unix_now();
            save(&d.path().join("receipt.json"), &capacity_receipt(phase, 3, now-31.0)).unwrap();
            let (mut target, writes) = capacity_fixture(d.path(), "capacity-unbound");
            target.state = Arc::downgrade(&state);
            step(target).unwrap();
            assert!(writes.lock().unwrap().is_empty());
            let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
            assert_eq!(alerts.len(), 1);
            assert!(alerts["capacity-unbound"].message.contains("fork did not bind"));
            let (target, writes) = capacity_fixture(d.path(), "capacity-unbound");
            step(target).unwrap();
            assert!(writes.lock().unwrap().is_empty());
            assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().attempts, 3);
        }
    }

    #[test]
    fn legacy_receipt_without_count_is_not_replayed_or_given_a_fresh_budget() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("receipt.json"), json!({
            "version":1,"source_transcript":"old.jsonl","claimed_at":100.0,
            "phase":"claimed","target_transcript":null
        }).to_string()).unwrap();
        let (target, writes) = capacity_fixture(d.path(), "legacy-receipt");
        step(target).unwrap();
        assert!(writes.lock().unwrap().is_empty());
        let receipt = load(&d.path().join("receipt.json")).unwrap().unwrap();
        assert_eq!(receipt.attempts, 1);
        assert_eq!(receipt.phase, "claimed");
    }

    #[test]
    fn capacity_alert_preserves_a_pending_owner_request_then_delivers_once() {
        let d = tempfile::tempdir().unwrap();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(d.path().join("daemon-sessions.json"));
        daemon.messaging_root = d.path().into();
        let state = Arc::new(Mutex::new(daemon));
        let uid = "capacity-pending";
        let existing = crate::owner_attention::raise_system(&state.lock().unwrap(), uid, "Existing decision").unwrap().unwrap();
        let now = crate::agent_state::unix_now();
        save(&d.path().join("receipt.json"), &capacity_receipt("resume_queued", 3, now-10.0)).unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), uid);
        target.state = Arc::downgrade(&state);
        step(target).unwrap();
        assert!(writes.lock().unwrap().is_empty());
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap()[uid].id, existing);
        assert!(load(&d.path().join("receipt.json")).unwrap().unwrap().alert_id.is_none());
        crate::owner_attention::clear_system(&state.lock().unwrap(), uid, &existing).unwrap();
        let (mut target, _) = capacity_fixture(d.path(), uid);
        target.state = Arc::downgrade(&state);
        step(target).unwrap();
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        assert_eq!(alerts.len(), 1);
        assert!(alerts[uid].message.contains("3 native /fork attempts"));
        assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().alert_id.as_deref(), Some(alerts[uid].id.as_str()));
    }

    #[test]
    fn exact_legacy_error_forks_once_and_survives_duplicate_ticks() {
        let d = tempfile::tempdir().unwrap();
        let (target, writes) = fixture(d.path());
        step(target).unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while load(&d.path().join("receipt.json")).unwrap().unwrap().phase == "claimed" {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().phase, "submitted");
        let got: Vec<u8> = writes.lock().unwrap().iter().flat_map(|(_, b)| b.clone()).collect();
        assert_eq!(got, b"/fork\x1b[13u");
        let (again, duplicate_writes) = fixture(d.path());
        step(again).unwrap();
        assert!(duplicate_writes.lock().unwrap().is_empty());
        // Fork identity confirmed -> one native resume envelope, preserving uid.
        let (mut forked, _) = fixture(d.path());
        let old = d.path().join("old.jsonl"); let fresh = d.path().join("fresh.jsonl");
        std::fs::write(&old, json!({"type":"session_meta","payload":{"id":"source"}}).to_string()).unwrap();
        std::fs::write(&fresh,json!({"type":"session_meta","payload":{"id":"new","forked_from_id":"source"}}).to_string()).unwrap();
        let mut r = load(&d.path().join("receipt.json")).unwrap().unwrap();
        r.source_transcript = old.to_string_lossy().into_owned();
        r.phase = "claimed".into(); // crash after command accepted, before submitted was saved
        save(&d.path().join("receipt.json"), &r).unwrap();
        forked.transcript = fresh.to_string_lossy().into_owned(); forked.agent.state = State::Idle;
        step(forked).unwrap();
        let r = load(&d.path().join("receipt.json")).unwrap().unwrap();
        assert_eq!(r.phase, "resume_queued");
        assert_eq!(r.target_transcript.as_deref(), Some(fresh.to_str().unwrap()));
        let (events, _) = crate::notifications::snapshot(d.path(), "test-1").unwrap();
        assert_eq!(events.len(), 1);
    }

    #[test]
    fn evicted_keyboard_startup_survives_brain_adoption() {
        for adopted in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let (mut target, writes) = fixture(d.path());
            target.uid = format!("evicted-keyboard-{adopted}");
            let screen = b"\x1b[2J\x1b[H\x1b[?25h\xe2\x96\xa0 Previous response was not found; retry without previous_response_id.\r\n\xe2\x80\xba Ask Codex to do anything\x1b[2;3H";
            target.fanout.push(&vec![b' '; 4096]);
            target.fanout.push(screen);
            let ring = target.fanout.snapshot_since(None).bytes;
            let mut replay = PtyModeTracker::with_size(160, 24);
            replay.feed(&ring, Instant::now());
            assert!(!replay.composer_ready(), "startup mode was evicted");
            assert!(replay.codex_recovery_composer_ready());
            if adopted {
                let (_, keyboard) = target.fanout.keyboard();
                target.fanout = Arc::new(crate::session::PtyByteFanout::new(4096));
                target.fanout.seed_adopted(Some(&ring), Some(keyboard));
            }
            step(target).unwrap();
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            while load(&d.path().join("receipt.json")).unwrap().unwrap().phase == "claimed" {
                assert!(Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let got: Vec<u8> = writes.lock().unwrap().iter().flat_map(|(_, b)| b.clone()).collect();
            assert_eq!(got, b"/fork\x1b[13u");
        }
    }

    #[test]
    fn unknown_keyboard_without_startup_evidence_is_skipped() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = fixture(d.path());
        target.uid = "unknown-keyboard".into();
        let ring = target.fanout.snapshot_since(None).bytes;
        target.fanout = Arc::new(crate::session::PtyByteFanout::new(4096));
        target.fanout.seed_adopted(Some(&ring[b"\x1b[>1u".len()..]), None);
        assert!(target.fanout.keyboard().0.is_none());
        step(target).unwrap();
        assert!(writes.lock().unwrap().is_empty());
        assert!(!d.path().join("receipt.json").exists());
    }

    #[test]
    fn human_drafts_changed_screen_and_new_turn_block_the_writer() {
        let d = tempfile::tempdir().unwrap();
        for condition in 0..3 {
            let (target, writes) = fixture(d.path());
            if condition == 0 { target.input.stamp_operator_input_at(Instant::now()); }
            if condition == 2 { target.input.test_agent_state().lock().unwrap().note_input(crate::agent_state::unix_now()); }
            assert!(!target.input.write_codex_recovery_fork(target.captured, target.agent.turn_seq,
                target.agent.last_turn.ended_at, Some("other"), b"\r", || condition != 1).unwrap());
            assert!(writes.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn cursor_composer_check_rejects_real_drafts_and_old_prompt_rows() {
        for (row, col, expected) in [("› Ask Codex to do anything",3,true),
            ("› ",3,true),("› continue",3,false),("› Ask Codex to do anything",8,false)] {
            let mut screen = PtyModeTracker::with_size(80,24);
            screen.feed(format!("\x1b[?25h\x1b[H{row}\x1b[1;{col}H").as_bytes(),Instant::now());
            assert_eq!(screen.codex_recovery_composer_ready(),expected,"{row}, {col}");
        }
    }

    #[test]
    fn native_delivery_already_in_flight_is_not_forked() {
        let d = tempfile::tempdir().unwrap();
        crate::notifications::publish(d.path(), "test-guard", "notice", "chat", "[notice]", "[notice]").unwrap();
        let dir = crate::notifications::directory(d.path(), "test-guard");
        let path = std::fs::read_dir(dir).unwrap().flatten().map(|e|e.path())
            .find(|p|p.extension().is_some_and(|s|s == "json")).unwrap();
        let mut event: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        event["status"] = json!("submitting");
        std::fs::write(&path,event.to_string()).unwrap();
        assert!(crate::notifications::recovery_input_guard(d.path(), "test-guard",f64::MAX).unwrap().is_none());
        event["status"] = json!("observed");
        std::fs::write(&path,event.to_string()).unwrap();
        assert!(crate::notifications::recovery_input_guard(d.path(), "test-guard",0.0).unwrap().is_some());
    }

    #[test]
    fn persistence_failure_does_not_cache_an_eligible_screen() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path()); target.uid = "persist-retry".into();
        std::fs::set_permissions(d.path(),std::fs::Permissions::from_mode(0o500)).unwrap();
        assert!(step(target).is_err());
        std::fs::set_permissions(d.path(),std::fs::Permissions::from_mode(0o700)).unwrap();
        let (mut target, _) = fixture(d.path()); target.uid = "persist-retry".into();
        step(target).unwrap();
        assert!(load(&d.path().join("receipt.json")).unwrap().is_some());
        let until = Instant::now() + std::time::Duration::from_secs(5);
        while load(&d.path().join("receipt.json")).unwrap().unwrap().phase == "claimed" {
            assert!(Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

}
