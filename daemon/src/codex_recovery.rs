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

mod control;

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
const CAPACITY_FAILURE_WINDOW_SECS: f64 = 600.0;
const CAPACITY_FAILURES_FOR_DOWNGRADE: usize = 2;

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

fn deadlines() -> &'static Mutex<HashMap<String, f64>> {
    static DEADLINES: OnceLock<Mutex<HashMap<String, f64>>> = OnceLock::new();
    DEADLINES.get_or_init(Default::default)
}

pub(crate) fn busy_message(state: &DaemonState, uid: &str) -> Option<String> {
    let now = crate::agent_state::unix_now();
    let persisted = state.daemon_sessions_path.as_ref().and_then(|base| receipt_path(base, uid))
        .and_then(|path| load(&path).ok().flatten())
        .filter(|r| matches!(r.phase.as_str(), "claimed" | "submitted") && now < r.claimed_at + FORK_BIND_SECS + 7.0)
        .map(|r| r.claimed_at + FORK_BIND_SECS + 7.0);
    if !in_progress(uid) && persisted.is_none() { return None; }
    let deadline = deadlines().lock().unwrap_or_else(|p| p.into_inner()).get(uid).copied().or(persisted);
    let seconds = deadline.map(|at| (at - now).max(1.0).ceil() as u64).unwrap_or(1);
    Some(format!("recovery fork in progress, retry in {seconds}s"))
}

pub(crate) fn in_progress(uid: &str) -> bool {
    active().lock().unwrap_or_else(|p| p.into_inner()).contains(uid)
}

struct Permit { uid: String, held: bool }
#[cfg(test)]
pub(crate) fn test_with_permit(uid: &str, body: impl FnOnce()) {
    active().lock().unwrap().insert(uid.into());
    let _permit = Permit { uid:uid.into(), held:false };
    body();
}
impl Drop for Permit {
    fn drop(&mut self) {
        if self.held { crate::rotation::unhold(&self.uid, crate::rotation::HoldOwner::CodexRecovery); }
        active().lock().unwrap_or_else(|p| p.into_inner()).remove(&self.uid);
        deadlines().lock().unwrap_or_else(|p| p.into_inner()).remove(&self.uid);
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

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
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
    #[serde(default)]
    current_model: Option<String>,
    #[serde(default)]
    starting_model: Option<String>,
    #[serde(default)]
    prior_model_source: Option<String>,
    #[serde(default)]
    requested_model: Option<String>,
    #[serde(default)]
    model_request_id: Option<String>,
    #[serde(default)]
    model_phase: String,
    #[serde(default)]
    turn_seq: u64,
    #[serde(default)]
    relay_turn_seq: Option<u64>,
    #[serde(default)]
    refusal_reason: Option<String>,
    #[serde(default)]
    observed_relay_turn_seq: Option<u64>,
    #[serde(default)]
    model_changes: Vec<ModelChange>,
    #[serde(default)]
    capacity_failures: Vec<CapacityFailure>,
    #[serde(default)]
    capacity_window_counted_failures: Vec<f64>,
    #[serde(default)]
    capacity_window_reset: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CapacityFailure {
    failure_at: f64,
    source_transcript: String,
    same_model_fork_verified: bool,
    target_transcript: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ModelChange {
    from: String,
    to: String,
    starting_model: String,
    prior_source: Option<String>,
    at: f64,
    attempt: u32,
    #[serde(default)]
    source_transcript: String,
    target_transcript: String,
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
            if !matches!(receipt.version, 1 | 2 | 3 | 4 | 5) || !receipt.claimed_at.is_finite()
                || !(1..=3).contains(&receipt.attempts)
                || receipt.failure_at.is_some_and(|at| !at.is_finite())
                || receipt.capacity_failures.iter().any(|f| !f.failure_at.is_finite())
                || receipt.capacity_window_counted_failures.iter().any(|at| !at.is_finite())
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
        "reason": receipt.reason, "error_kind": receipt.error_kind,
        "current_model":receipt.current_model, "starting_model":receipt.starting_model,
        "requested_model":receipt.requested_model, "model_phase":receipt.model_phase,
        "turn_seq":receipt.turn_seq, "relay_turn_seq":receipt.relay_turn_seq,
        "refusal_reason":receipt.refusal_reason, "observed_relay_turn_seq":receipt.observed_relay_turn_seq,
        "capacity_failures":receipt.capacity_failures,
        "capacity_window_counted_failures":receipt.capacity_window_counted_failures,
        "capacity_window_reset":receipt.capacity_window_reset,
        "model_changes":receipt.model_changes}))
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
    relay_turn_seq: Option<u64>,
    input: crate::session::InputHandle,
    fanout: Arc<crate::session::PtyByteFanout>,
    cols: u16,
    rows: u16,
    captured: Instant,
    messaging_root: PathBuf,
    label: String,
    config: Config,
    model: Option<String>,
    starting_model: Option<String>,
    model_source: Option<String>,
    owner_locked: bool,
    pid: libc::pid_t,
    incarnation: Option<u64>,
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
                || crate::rotation::in_progress(uid) || crate::handoff::pending(uid)
                || crate::claude_recovery::admission_blocked(uid)
                || in_progress(uid)
            { return None; }
            let (agent, relay_turn_seq) = crate::agent_state::current_recovery_snapshot(s);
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
                transcript, agent, relay_turn_seq,
                input: s.input_handle(), fanout: Arc::clone(&s.fanout),
                cols: s.last_cols, rows: s.last_rows, captured: Instant::now(),
                messaging_root: st.messaging_root.clone(),
                label: s.title.clone(), config: st.config.codex_recovery.clone(),
                model:s.model.clone(), starting_model:s.starting_model.clone().or_else(||s.model.clone()),
                model_source:s.model_source.clone(), owner_locked:s.capacity_downgrade_owner_locked,
                pid:s.pid, incarnation:s.holder_incarnation,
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
    let history = receipt.model_changes.iter().map(|c|format!("{} → {}",c.from,c.to)).collect::<Vec<_>>().join(", ");
    let message = format!("{message} Current model: {}; started on {}; model recovery: {} ({} confirmed downgrade(s): {}).",
        target.model.as_deref().unwrap_or("unknown"), receipt.starting_model.as_deref().unwrap_or("unknown"),
        receipt.model_phase, receipt.model_changes.len(), history);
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

fn confirm_model(target: &Target, receipt: &mut Receipt) -> std::io::Result<bool> {
    let Some(model) = receipt.requested_model.clone().filter(|_| receipt.model_phase != "downgrade_unavailable") else { return Ok(true); };
    let Some(proof) = control::call(&target.messaging_root, &target.uid, target.pid,
        &control::request(target, receipt, "status"))? else { return Ok(false); };
    let thread = crate::session::transcript_id_from_path(&target.transcript);
    if proof["status"] != "confirmed" || proof["model"].as_str() != Some(model.as_str())
        || proof["thread_id"].as_str() != thread.as_deref() { return Ok(false); }
    if let Some(state) = target.state.upgrade() {
        let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(session) = st.sessions.get_mut(&target.uid) else { return Ok(false); };
        if session.pid != target.pid || session.holder_incarnation != target.incarnation
            || session.capacity_downgrade_owner_locked
            || (session.model != receipt.current_model && session.model.as_deref() != Some(model.as_str())) {
            return Ok(false);
        }
        session.starting_model = session.starting_model.clone().or_else(||receipt.starting_model.clone());
        session.model = Some(model.clone());
        session.model_source = Some(crate::models::ModelSource::CapacityDowngrade.as_str().into());
        let entry = serde_json::to_value(session.to_manifest_entry())?;
        st.persist_sessions_best_effort();
        st.manifest_watcher.broadcast(crate::manifest::ManifestDiff::Updated { uid:target.uid.clone(), entry });
    }
    if receipt.model_phase != "confirmed" {
        receipt.model_changes.push(ModelChange {
            from:receipt.current_model.clone().unwrap_or_default(), to:model.clone(),
            starting_model:receipt.starting_model.clone().unwrap_or_default(), prior_source:receipt.prior_model_source.clone(),
            at:crate::agent_state::unix_now(), attempt:receipt.attempts, target_transcript:target.transcript.clone(),
            source_transcript:receipt.source_transcript.clone(),
        });
    }
    receipt.model_phase = "confirmed".into();
    receipt.current_model = Some(model);
    receipt.capacity_failures.clear();
    receipt.capacity_window_reset = true;
    Ok(true)
}

fn mark_same_model_fork_verified(receipt: &mut Receipt, transcript: &str) -> bool {
    if receipt.reason != Reason::Capacity || receipt.model_phase == "confirmed" { return false; }
    let Some(failure_at) = receipt.failure_at else { return false; };
    if let Some(failure) = receipt.capacity_failures.iter_mut().find(|failure|
        failure.failure_at == failure_at && failure.source_transcript == receipt.source_transcript)
    {
        if failure.same_model_fork_verified && failure.target_transcript.as_deref() == Some(transcript) {
            return false;
        }
        failure.same_model_fork_verified = true;
        failure.target_transcript = Some(transcript.to_owned());
        return true;
    }
    false
}

fn model_notice(receipt: &Receipt, limit: u32) -> String {
    let current = receipt.current_model.as_deref().unwrap_or("unknown");
    let starting = receipt.starting_model.as_deref().unwrap_or("unknown");
    let change = receipt.model_changes.last().filter(|c|
        receipt.model_phase == "confirmed" && Some(c.target_transcript.as_str()) == receipt.target_transcript.as_deref());
    let outcome = if let Some(change) = change {
        format!("model {} → {current}",change.from)
    } else {
        let why = match receipt.model_phase.as_str() {
            "owner_locked" => "a later manual model choice is protected",
            "unknown_model" => "unknown model tier",
            "downgrade_unavailable" => "launcher capability unavailable; a normal restart/resume loads the new launcher",
            "same_model_window" => "not enough earlier verified same-model capacity forks in the rolling window",
            "not_capacity_failure" => "this failed turn is not a new capacity failure",
            _ => "starting-model or Terra floor",
        };
        format!("model {current} unchanged ({why})")
    };
    let times = receipt.capacity_window_counted_failures.iter().map(|at|
        chrono::DateTime::<chrono::Utc>::from_timestamp(*at as i64, 0)
            .map(|time| time.format("%H:%M:%SZ").to_string()).unwrap_or_else(|| at.to_string())
    ).collect::<Vec<_>>().join(", ");
    let times = if times.is_empty() { "none" } else { times.as_str() };
    let reset = if receipt.capacity_window_reset { " Window cleared after the confirmed downgrade." } else { "" };
    format!(" Capacity recovery attempt {}/{}: {outcome} (started on {starting}). Window: {} earlier verified same-model capacity forks in the {:.0}s before this failure; {} required (failure times: {times}).{reset} Confirmed model changes persist; no automatic restoration.",receipt.attempts,limit,
        receipt.capacity_window_counted_failures.len(),CAPACITY_FAILURE_WINDOW_SECS,CAPACITY_FAILURES_FOR_DOWNGRADE)
}

fn step_at(mut target: Target, now: f64) -> std::io::Result<()> {
    if !target.config.enabled { return Ok(()); }
    let mut previous = None;
    let mut model_changes = Vec::new();
    let mut capacity_failures = Vec::new();
    if let Some(mut receipt) = load(&target.receipt)? {
        // Late ancestry proof may establish an uncertain same-model fork even
        // after its bind timeout. Preserve the stopped state and never replay it.
        if receipt.phase == "stopped" && receipt.reason == Reason::Capacity
            && (receipt.requested_model.is_none() || receipt.model_phase == "downgrade_unavailable")
            && target.transcript != receipt.source_transcript
            && fork_of(&receipt.source_transcript, &target.transcript)
            && mark_same_model_fork_verified(&mut receipt, &target.transcript)
        {
            save(&target.receipt, &receipt)?;
        }
        if matches!(receipt.phase.as_str(), "claimed" | "submitted" | "write_failed_or_uncertain")
            && target.transcript != receipt.source_transcript
            && fork_of(&receipt.source_transcript, &target.transcript)
        {
            // A fresh thread binding is the receipt, never PTY repaint alone.
            if !confirm_model(&target, &mut receipt)? {
                if now >= receipt.claimed_at + FORK_BIND_SECS {
                    stop_and_alert(&target, &mut receipt, "fork bound but the requested model was not confirmed")?;
                }
                return Ok(());
            }
            receipt.phase = "forked".into();
            receipt.target_transcript = Some(target.transcript.clone());
            mark_same_model_fork_verified(&mut receipt, &target.transcript);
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
            let model = if receipt.reason == Reason::Capacity {
                model_notice(&receipt, target.config.limit())
            } else { String::new() };
            let body = format!("{marker} CM automatically ran native /fork after {cause} (attempt {}).{model} Your CM identity, task and workspace are unchanged. Reconcile the retained conversation, board, inbox and any in-flight work, then continue the interrupted request. Verify prior side effects before repeating them.", receipt.attempts);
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
        model_changes = receipt.model_changes.clone();
        capacity_failures = receipt.capacity_failures.clone();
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
    let current_cause = cause.unwrap();
    let cause = if previous.as_ref().is_some_and(|r| r.reason == Reason::Capacity) {
        Reason::Capacity
    } else { current_cause };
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
    let mut capacity_window_counted_failures = Vec::new();
    if current_cause == Reason::Capacity {
        let Some(failure_at) = target.agent.last_turn.ended_at else { return Ok(()); };
        capacity_failures.retain(|failure| failure.failure_at >= failure_at - CAPACITY_FAILURE_WINDOW_SECS
            && failure.failure_at <= failure_at);
        capacity_window_counted_failures = capacity_failures.iter().filter(|failure|
            failure.same_model_fork_verified && failure.failure_at < failure_at
        ).map(|failure| failure.failure_at).collect();
        if !capacity_failures.iter().any(|failure|
            failure.failure_at == failure_at && failure.source_transcript == target.transcript)
        {
            capacity_failures.push(CapacityFailure { failure_at, source_transcript:target.transcript.clone(),
                same_model_fork_verified:false, target_transcript:None });
        }
    }
    let candidate = (current_cause == Reason::Capacity && !target.owner_locked).then(|| {
        crate::models::capacity_downgrade(target.model.as_deref()?, target.starting_model.as_deref()?).map(str::to_owned)
    }).flatten();
    let requested_model = candidate.clone().filter(|_| capacity_window_counted_failures.len() >= CAPACITY_FAILURES_FOR_DOWNGRADE);
    let model_phase = if cause != Reason::Capacity { "not_capacity" } else if requested_model.is_some() { "claimed" } else if target.owner_locked { "owner_locked" }
        else if current_cause != Reason::Capacity { "not_capacity_failure" }
        else if target.model.as_deref().is_none_or(|m| !crate::models::CODEX_CAPACITY_LADDER.contains(&m))
            || target.starting_model.as_deref().is_none_or(|m| !crate::models::CODEX_CAPACITY_LADDER.contains(&m)) { "unknown_model" }
        else if candidate.is_some() { "same_model_window" }
        else { "unchanged_floor" };
    let mut receipt = Receipt { version: 5, source_transcript: target.transcript.clone(),
        claimed_at: now, phase: "claimed".into(), target_transcript: None,
        attempts: attempts + 1, reason: cause, error_kind: target.agent.detail.error_kind.clone(),
        failure_at: target.agent.last_turn.ended_at, alert_reason: None, alert_id: None,
        model_request_id:requested_model.as_ref().map(|_|format!("capacity-{}-{}",target.uid,(now*1e6) as u64)),
        requested_model, model_phase:model_phase.into(), current_model:target.model.clone(),
        starting_model:target.starting_model.clone(), prior_model_source:target.model_source.clone(),
        model_changes, turn_seq:target.agent.turn_seq, relay_turn_seq:target.relay_turn_seq,
        refusal_reason:None, observed_relay_turn_seq:None,
        capacity_failures, capacity_window_counted_failures, capacity_window_reset:false };
    if let Some(state) = target.state.upgrade() {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if st.restarting || !st.config.codex_recovery.enabled || crate::handoff::pending(&target.uid)
            || !crate::rotation::hold(&st, &target.uid, crate::rotation::HoldOwner::CodexRecovery) {
            return Ok(());
        }
        if let Some(permit) = target._permit.as_mut() { permit.held = true; }
    }
    save(&target.receipt, &receipt)?;
    deadlines().lock().unwrap_or_else(|p|p.into_inner()).insert(target.uid.clone(), now + FORK_BIND_SECS + 7.0);
    let path = target.receipt.clone();
    let uid = target.uid.clone();
    let enter = crate::workflow::pty_tracker::enter_bytes_for_mode(mode.unwrap()).to_vec();
    let spawn_path = path.clone();
    let mut spawn_failure = receipt.clone();
    let spawned = std::thread::Builder::new().name(format!("cm-codex-recovery-{uid}")).spawn(move || {
        let _permit = target._permit.take();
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
                }, || {
                    if receipt.requested_model.is_none() { return Ok(true); }
                    match control::call(&target.messaging_root, &uid, target.pid, &control::request(&target, &receipt, "arm")) {
                        Ok(None) => receipt.model_phase = "downgrade_unavailable".into(),
                        Ok(Some(reply)) if reply["status"] == "armed" => receipt.model_phase = "armed".into(),
                        Ok(Some(reply)) => {
                            receipt.model_phase = "refused".into();
                            receipt.refusal_reason = reply["reason"].as_str().map(str::to_owned);
                            receipt.observed_relay_turn_seq = reply["observed_relay_turn_seq"].as_u64();
                            save(&path, &receipt)?;
                            return Ok(false);
                        },
                        Err(error) => { receipt.model_phase = "arm_uncertain".into(); save(&path, &receipt)?; return Err(error); },
                    }
                    save(&path, &receipt)?;
                    Ok(true)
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
            error_kind:None, failure_at:None, alert_reason:None, alert_id:None, ..Receipt::default() };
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
    fn failure_timestamp_retains_exact_identity_across_json_roundtrips() {
        let at = 1796409984.9433517_f64;
        let relay: crate::agent_state::LastTurn = serde_json::from_str(
            r#"{"ended_at":1796409984.9433517,"status":"failed"}"#).unwrap();
        assert_eq!(relay.ended_at, Some(at));
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("receipt.json");
        let receipt = Receipt { version:4, source_transcript:"source".into(),
            claimed_at:at + 1.0, phase:"claimed".into(), attempts:1,
            failure_at:relay.ended_at, ..Receipt::default() };
        save(&path, &receipt).unwrap();
        assert_eq!(load(&path).unwrap().unwrap().failure_at, Some(at));
        let request: serde_json::Value = serde_json::from_str(
            &json!({"failure_at":receipt.failure_at}).to_string()).unwrap();
        assert_eq!(request["failure_at"].as_f64(), Some(at));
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
            transcript:"old.jsonl".into(), agent, relay_turn_seq:Some(1), input, fanout,
            cols:160, rows:24,captured:Instant::now(),messaging_root:dir.into(),
            label:"Capacity test".into(), config:Config { backoff_secs:[0,0,0], ..Config::default() },
            model:None, starting_model:None, model_source:None, owner_locked:false, pid:0, incarnation:None,
            state:Weak::new(),_permit:None }, writes)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn downgrade_history_requires_relay_confirmation_of_the_exact_new_thread_and_model() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path());
        target.pid = std::process::id() as libc::pid_t;
        target.transcript = d.path().join("11111111-2222-3333-4444-555555555555.jsonl").to_string_lossy().into_owned();
        let mut r = capacity_receipt("submitted", 1, 100.0);
        r.current_model = Some("gpt-6-astra".into()); r.starting_model = r.current_model.clone();
        r.requested_model = Some("gpt-6.1-sol".into()); r.model_request_id = Some("proof".into());
        r.model_phase = "armed".into();
        let registry = crate::notifications::directory(d.path(), &target.uid);
        std::fs::create_dir_all(&registry).unwrap();
        let path = d.path().join("relay.sock");
        let listener = UnixListener::bind(&path).unwrap();
        std::fs::write(registry.join("interrupt-control"), json!({"socket":path,"capacity_fork_override":2}).to_string()).unwrap();
        let server = std::thread::spawn(move || {
            for (model, thread) in [("wrong", "11111111-2222-3333-4444-555555555555"),
                                    ("gpt-6.1-sol", "wrong"),
                                    ("gpt-6.1-sol", "11111111-2222-3333-4444-555555555555"),
                                    ("gpt-6.1-sol", "11111111-2222-3333-4444-555555555555")] {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream); let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                let reply = json!({"status":"confirmed","model":model,"thread_id":thread});
                writeln!(reader.get_mut(), "{reply}").unwrap();
            }
        });
        assert!(!confirm_model(&target, &mut r).unwrap()); assert!(r.model_changes.is_empty());
        assert!(!confirm_model(&target, &mut r).unwrap()); assert!(r.model_changes.is_empty());
        assert!(confirm_model(&target, &mut r).unwrap());
        assert_eq!(r.model_changes.len(), 1);
        assert_eq!(r.model_changes[0].from, "gpt-6-astra");
        assert_eq!(r.model_changes[0].to, "gpt-6.1-sol");
        assert_eq!(r.current_model.as_deref(), Some("gpt-6.1-sol"));
        assert!(confirm_model(&target, &mut r).unwrap()); assert_eq!(r.model_changes.len(), 1);
        r.target_transcript = Some(target.transcript.clone());
        let notice = model_notice(&r, 3);
        assert!(notice.contains("attempt 1/3"));
        assert!(notice.contains("gpt-6-astra → gpt-6.1-sol"));
        server.join().unwrap();
    }

    #[test]
    fn a_restart_does_not_forget_the_bounded_submitted_fork_guard() {
        let d = tempfile::tempdir().unwrap();
        let mut state = DaemonState::new();
        let base = d.path().join("sessions.json");
        state.daemon_sessions_path = Some(base.clone());
        let uid = "persisted-model-fork";
        let path = receipt_path(&base, uid).unwrap();
        let mut r = capacity_receipt("submitted", 1, crate::agent_state::unix_now());
        save(&path, &r).unwrap();
        assert!(busy_message(&state, uid).unwrap().contains("recovery fork in progress, retry in"));
        r.claimed_at -= 38.0; save(&path, &r).unwrap();
        assert!(busy_message(&state, uid).is_none(), "uncertain submission is not an unbounded lifecycle lock");
    }

    #[test]
    fn first_capacity_failure_forks_on_the_same_model_and_records_window_evidence() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), "capacity-model-first");
        target.model = Some("gpt-6-astra".into());
        target.starting_model = target.model.clone();
        target.model_source = Some("explicit".into());
        step(target).unwrap();
        let receipt = submitted(d.path());
        assert_eq!(receipt.attempts, 1);
        assert!(receipt.requested_model.is_none());
        assert_eq!(receipt.current_model.as_deref(), Some("gpt-6-astra"));
        assert_eq!(receipt.prior_model_source.as_deref(), Some("explicit"));
        assert_eq!(receipt.model_phase, "same_model_window");
        assert!(receipt.capacity_window_counted_failures.is_empty());
        assert_eq!(receipt.capacity_failures.len(), 1);
        assert!(!receipt.capacity_failures[0].same_model_fork_verified);
        assert!(model_notice(&receipt, 3).contains("0 earlier verified same-model"));
        assert!(receipt.model_changes.is_empty(), "unavailable is not a confirmed model change");
        assert_eq!(writes.lock().unwrap().len(), 2);
    }

    fn seed_capacity_window(dir: &Path, failure_at: f64, offsets: &[f64]) {
        let mut receipt = capacity_receipt("rearmed", 1, failure_at - 20.0);
        receipt.version = 5;
        receipt.capacity_failures = offsets.iter().enumerate().map(|(index, offset)| CapacityFailure {
            failure_at:failure_at - offset,
            source_transcript:format!("source-{index}"), target_transcript:Some(format!("fork-{index}")),
            same_model_fork_verified:true,
        }).collect();
        save(&dir.join("receipt.json"), &receipt).unwrap();
    }

    #[test]
    fn old_launchers_fall_back_without_clearing_a_qualifying_window() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), "window-legacy");
        target.model = Some("gpt-6.1-sol".into()); target.starting_model = target.model.clone();
        seed_capacity_window(d.path(), target.agent.last_turn.ended_at.unwrap(), &[100.0,200.0]);
        step(target).unwrap();
        let receipt = submitted(d.path());
        assert_eq!(receipt.requested_model.as_deref(), Some("gpt-6.1-terra"));
        assert_eq!(receipt.model_phase, "downgrade_unavailable");
        assert_eq!(receipt.capacity_window_counted_failures.len(), 2);
        assert_eq!(receipt.capacity_failures.len(), 3);
        assert!(!receipt.capacity_window_reset);
        assert_eq!(writes.lock().unwrap().len(), 2);
    }

    #[cfg(target_os = "linux")]
    fn counter_override(uid: &str, reply: serde_json::Value, change_daemon_counter: bool) -> (Receipt, Vec<u8>) {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), uid);
        target.pid = std::process::id() as libc::pid_t;
        target.model = Some("gpt-6.1-sol".into());
        target.starting_model = target.model.clone();
        target.transcript = d.path().join("11111111-2222-3333-4444-555555555555.jsonl").to_string_lossy().into_owned();
        {
            let cell = target.input.test_agent_state();
            let mut cell = cell.lock().unwrap();
            cell.inputs.turn_seq = 2;
            cell.inputs.relay.as_mut().unwrap().transcript_path = Some(target.transcript.clone());
            (target.agent, target.relay_turn_seq) = cell.recovery_snapshot(
                crate::agent_state::unix_now(), Some(&target.transcript));
            assert_eq!(target.agent.turn_seq, 2);
            assert_eq!(target.relay_turn_seq, Some(1));
            if change_daemon_counter { cell.inputs.turn_seq += 1; }
        }
        let failure_at = target.agent.last_turn.ended_at;
        seed_capacity_window(d.path(), failure_at.unwrap(), &[100.0,200.0]);
        let registry = crate::notifications::directory(d.path(), uid);
        std::fs::create_dir_all(&registry).unwrap();
        let socket = d.path().join("relay.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::write(registry.join("interrupt-control"),
            json!({"socket":socket,"capacity_fork_override":2}).to_string()).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["turn_seq"], 2);
            assert_eq!(request["relay_turn_seq"], 1);
            assert_eq!(request["thread_id"], "11111111-2222-3333-4444-555555555555");
            assert_eq!(request["failure_at"], json!(failure_at));
            writeln!(reader.get_mut(), "{reply}").unwrap();
        });
        step(target).unwrap();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        let receipt = loop {
            let receipt = load(&d.path().join("receipt.json")).unwrap().unwrap();
            if receipt.phase != "claimed" { break receipt; }
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        server.join().unwrap();
        let bytes = writes.lock().unwrap().iter().flat_map(|(_, bytes)| bytes.clone()).collect();
        (receipt, bytes)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn separate_relay_counter_arms_without_changing_the_daemon_pty_guard() {
        let (receipt, bytes) = counter_override("counter-arm", json!({"status":"armed"}), false);
        assert_eq!(receipt.phase, "submitted");
        assert_eq!(receipt.model_phase, "armed");
        assert_eq!(receipt.turn_seq, 2);
        assert_eq!(receipt.relay_turn_seq, Some(1));
        assert_eq!(bytes, b"/fork\x1b[13u");
        let (receipt, bytes) = counter_override("counter-daemon-changed", json!({"status":"armed"}), true);
        assert_eq!(receipt.phase, "cancelled_input_or_state_changed");
        assert!(bytes.is_empty(), "a changed daemon counter still prevents all PTY input");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn relay_refusal_persists_reason_and_requested_and_observed_counters() {
        let (receipt, bytes) = counter_override("counter-refused",
            json!({"status":"refused","reason":"failed_boundary_changed","observed_relay_turn_seq":3}), false);
        assert_eq!(receipt.phase, "cancelled_input_or_state_changed");
        assert_eq!(receipt.model_phase, "refused");
        assert_eq!(receipt.refusal_reason.as_deref(), Some("failed_boundary_changed"));
        assert_eq!(receipt.turn_seq, 2);
        assert_eq!(receipt.relay_turn_seq, Some(1));
        assert_eq!(receipt.observed_relay_turn_seq, Some(3));
        assert!(bytes.is_empty());
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("receipt.json");
        save(&path, &receipt).unwrap();
        let loaded = load(&path).unwrap().unwrap();
        assert_eq!(loaded.refusal_reason, receipt.refusal_reason);
        assert_eq!(loaded.observed_relay_turn_seq, Some(3));
    }

    #[test]
    fn later_owner_choice_keeps_same_model_recovery_and_history_across_rearming() {
        let d = tempfile::tempdir().unwrap();
        let mut old = capacity_receipt("rearmed", 3, 1.0);
        old.model_changes.push(ModelChange {
            from:"gpt-6-astra".into(), to:"gpt-6.1-sol".into(), starting_model:"gpt-6-astra".into(),
            prior_source:Some("explicit".into()), at:1.0, attempt:1, source_transcript:"old".into(), target_transcript:"fork".into(),
        });
        save(&d.path().join("receipt.json"), &old).unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), "capacity-owner-lock");
        target.owner_locked = true;
        target.model = Some("gpt-6.1-sol".into());
        target.starting_model = Some("gpt-6.1-sol".into());
        step(target).unwrap();
        let r = submitted(d.path());
        assert_eq!(r.attempts, 1, "successful episode rearms budget");
        assert_eq!(r.model_phase, "owner_locked");
        assert!(r.requested_model.is_none());
        assert_eq!(r.model_changes.len(), 1);
        assert_eq!(writes.lock().unwrap().len(), 2, "same-model recovery remains available");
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
        let cell = target.input.test_agent_state();
        let mut cell = cell.lock().unwrap();
        let relay = cell.inputs.relay.as_mut().unwrap();
        relay.last_turn.ended_at = Some(at);
        relay.turn_started_at = Some(at - 1.0);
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
            failure_at:Some(claimed_at-1.0), alert_reason:None, alert_id:None, ..Receipt::default() }
    }

    #[cfg(target_os = "linux")]
    fn rolling_capacity_episode(offsets: [f64;3], cancel_first: bool, expect_downgrade: bool) -> Vec<Receipt> {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let d = tempfile::tempdir().unwrap();
        let uid = format!("window-{}", uuid::Uuid::new_v4());
        let ids:Vec<_> = (0..4).map(|_|uuid::Uuid::new_v4().to_string()).collect();
        let paths:Vec<_> = ids.iter().map(|id|d.path().join(format!("{id}.jsonl"))).collect();
        std::fs::write(&paths[0], json!({"type":"session_meta","payload":{"id":ids[0]}}).to_string()).unwrap();
        let server = if expect_downgrade {
            let registry = crate::notifications::directory(d.path(), &uid);
            std::fs::create_dir_all(&registry).unwrap();
            let socket = d.path().join("relay.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            std::fs::write(registry.join("interrupt-control"),
                json!({"socket":socket,"capacity_fork_override":2}).to_string()).unwrap();
            let target_thread = ids[3].clone();
            Some(std::thread::spawn(move || {
                for action in ["arm","status"] {
                    let (stream, _) = listener.accept().unwrap();
                    let mut reader = BufReader::new(stream); let mut line=String::new();
                    reader.read_line(&mut line).unwrap();
                    let request:serde_json::Value=serde_json::from_str(&line).unwrap();
                    assert_eq!(request["action"], action);
                    let reply = if action=="arm" { json!({"status":"armed"}) } else {
                        json!({"status":"confirmed","model":"gpt-6.1-terra","thread_id":target_thread})
                    };
                    writeln!(reader.get_mut(),"{reply}").unwrap();
                }
            }))
        } else { None };
        let base = crate::agent_state::unix_now() - 1000.0;
        let mut source=0;
        let mut model="gpt-6.1-sol".to_owned();
        let mut claims=Vec::new();
        for (index, offset) in offsets.into_iter().enumerate() {
            let failure=base+offset; let claimed=failure+60.0;
            let (mut target,writes)=capacity_fixture(d.path(), &uid);
            target.pid=std::process::id() as libc::pid_t;
            target.transcript=paths[source].to_string_lossy().into_owned();
            target.model=Some(model.clone()); target.starting_model=Some("gpt-6.1-sol".into());
            failure_at(&mut target,failure);
            if cancel_first && index==0 {
                let now=Instant::now();
                target.captured=now-std::time::Duration::from_secs(4);
                target.input.stamp_operator_input_at(now-std::time::Duration::from_secs(3));
            }
            step_at(target,claimed).unwrap();
            let deadline=Instant::now()+std::time::Duration::from_secs(5);
            let receipt=loop {
                let receipt=load(&d.path().join("receipt.json")).unwrap().unwrap();
                if receipt.phase!="claimed" { break receipt; }
                assert!(Instant::now()<deadline);
                std::thread::sleep(std::time::Duration::from_millis(20));
            };
            assert_eq!(receipt.attempts,1,"success rearms the attempt budget, not the window");
            claims.push(receipt.clone());
            if cancel_first && index==0 {
                assert_eq!(receipt.phase,"cancelled_input_or_state_changed");
                assert!(writes.lock().unwrap().is_empty());
                assert!(!receipt.capacity_failures[0].same_model_fork_verified);
            } else {
                assert_eq!(receipt.phase,"submitted");
                std::fs::write(&paths[index+1],json!({"type":"session_meta","payload":{
                    "id":ids[index+1],"forked_from_id":ids[source]}}).to_string()).unwrap();
                source=index+1;
                let (mut bound,no_writes)=capacity_fixture(d.path(),&uid);
                bound.pid=std::process::id() as libc::pid_t;
                bound.transcript=paths[source].to_string_lossy().into_owned();
                bound.model=Some(model.clone()); bound.starting_model=Some("gpt-6.1-sol".into());
                // Verify ancestry while the new frontend is still starting;
                // the later completed turn below rearms without queuing a wake.
                bound.agent.state=State::Starting;
                step_at(bound,claimed+2.0).unwrap();
                assert!(no_writes.lock().unwrap().is_empty());
                let verified=load(&d.path().join("receipt.json")).unwrap().unwrap();
                assert_eq!(verified.phase,"forked");
                if expect_downgrade && index==2 {
                    assert!(verified.capacity_failures.is_empty());
                    assert!(verified.capacity_window_reset);
                    assert_eq!(verified.capacity_window_counted_failures.len(),2);
                    assert!(model_notice(&verified,3).contains("Window cleared"));
                    model="gpt-6.1-terra".into();
                } else {
                    assert!(verified.capacity_failures.iter().any(|entry|
                        entry.failure_at==failure && entry.same_model_fork_verified
                            && entry.target_transcript.as_deref()==Some(paths[source].to_str().unwrap())));
                }
            }
            let (mut success,_)=capacity_fixture(d.path(),&uid);
            success.transcript=paths[source].to_string_lossy().into_owned();
            success.agent.state=State::Idle;
            success.agent.last_turn.status=Some(TurnStatus::Completed);
            success.agent.last_turn.ended_at=Some(claimed+3.0);
            step_at(success,claimed+3.0).unwrap();
            assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().phase,"rearmed");
        }
        assert!(claims[0].requested_model.is_none());
        assert!(claims[1].requested_model.is_none());
        assert_eq!(claims[2].requested_model.as_deref(),expect_downgrade.then_some("gpt-6.1-terra"));
        if let Some(server)=server { server.join().unwrap(); }
        claims
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn three_capacity_failures_with_success_between_downgrade_on_the_third() {
        let receipts=rolling_capacity_episode([0.0,200.0,400.0],false,true);
        assert_eq!(receipts[2].capacity_window_counted_failures.len(),2);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn three_capacity_failures_spanning_eleven_minutes_keep_the_same_model() {
        let receipts=rolling_capacity_episode([0.0,330.0,660.0],false,false);
        assert_eq!(receipts[2].capacity_window_counted_failures.len(),1);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_cancelled_fork_does_not_count_toward_the_capacity_window() {
        let receipts=rolling_capacity_episode([0.0,200.0,400.0],true,false);
        assert_eq!(receipts[2].capacity_window_counted_failures.len(),1);
    }

    #[test]
    fn restart_preserves_verified_window_and_measures_age_from_failure_not_retry_time() {
        let d=tempfile::tempdir().unwrap();
        let (mut target,_)=capacity_fixture(d.path(),"window-restart");
        target.model=Some("gpt-6.1-sol".into()); target.starting_model=target.model.clone();
        let failure=target.agent.last_turn.ended_at.unwrap();
        seed_capacity_window(d.path(),failure,&[599.0,598.0]);
        let persisted=load(&d.path().join("receipt.json")).unwrap().unwrap();
        assert_eq!(persisted.capacity_failures.len(),2);
        assert!(persisted.capacity_failures.iter().all(|entry|entry.same_model_fork_verified));
        step_at(target,failure+CAPACITY_FAILURE_WINDOW_SECS+100.0).unwrap();
        let receipt=submitted(d.path());
        assert_eq!(receipt.requested_model.as_deref(),Some("gpt-6.1-terra"));
        assert_eq!(receipt.capacity_window_counted_failures.len(),2);
        assert!(!receipt.capacity_window_reset,"unavailable override is not a downgrade");
    }

    #[test]
    fn late_ancestry_proof_counts_a_stopped_uncertain_same_model_fork_without_replay() {
        let d=tempfile::tempdir().unwrap();
        let source=d.path().join("source.jsonl");
        let fork=d.path().join("fork.jsonl");
        std::fs::write(&source,json!({"type":"session_meta","payload":{"id":"source"}}).to_string()).unwrap();
        std::fs::write(&fork,json!({"type":"session_meta","payload":{"id":"fork","forked_from_id":"source"}}).to_string()).unwrap();
        let now=crate::agent_state::unix_now();
        let mut receipt=capacity_receipt("write_failed_or_uncertain",1,now-40.0);
        receipt.version=5;
        receipt.source_transcript=source.to_string_lossy().into_owned();
        receipt.capacity_failures=vec![CapacityFailure { failure_at:receipt.failure_at.unwrap(),
            source_transcript:receipt.source_transcript.clone(),same_model_fork_verified:false,target_transcript:None }];
        save(&d.path().join("receipt.json"),&receipt).unwrap();
        let (mut unbound,writes)=capacity_fixture(d.path(),"window-late-proof");
        unbound.transcript=receipt.source_transcript.clone();
        step_at(unbound,now).unwrap();
        assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().phase,"stopped");
        assert!(writes.lock().unwrap().is_empty());
        let (mut bound,writes)=capacity_fixture(d.path(),"window-late-proof");
        bound.transcript=fork.to_string_lossy().into_owned();
        bound.agent.state=State::Starting;
        step_at(bound,now+1.0).unwrap();
        let verified=load(&d.path().join("receipt.json")).unwrap().unwrap();
        assert_eq!(verified.phase,"stopped");
        assert!(verified.capacity_failures[0].same_model_fork_verified);
        assert_eq!(verified.capacity_failures[0].target_transcript.as_deref(),Some(fork.to_str().unwrap()));
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn a_qualifying_window_never_bypasses_floor_unknown_model_or_manual_lock() {
        for (index,(current,starting,locked,phase)) in [
            ("gpt-6.1-sol","gpt-6-astra",false,"unchanged_floor"),
            ("gpt-6.1-terra","gpt-6.1-sol",false,"unchanged_floor"),
            ("gpt-6-luna","gpt-6-astra",false,"unchanged_floor"),
            ("gpt-6.1-sol","gpt-6.1-sol",true,"owner_locked"),
            ("custom","gpt-6.1-sol",false,"unknown_model"),
        ].into_iter().enumerate() {
            let d=tempfile::tempdir().unwrap();
            let (mut target,writes)=capacity_fixture(d.path(),&format!("window-floor-{index}"));
            target.model=Some(current.into()); target.starting_model=Some(starting.into());
            target.owner_locked=locked;
            seed_capacity_window(d.path(),target.agent.last_turn.ended_at.unwrap(),&[100.0,200.0]);
            step(target).unwrap();
            let receipt=submitted(d.path());
            assert!(receipt.requested_model.is_none());
            assert_eq!(receipt.model_phase,phase);
            assert_eq!(receipt.capacity_window_counted_failures.len(),2);
            assert_eq!(receipt.capacity_failures.len(),3);
            assert!(!receipt.capacity_window_reset);
            assert_eq!(writes.lock().unwrap().len(),2);
        }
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
                target.agent.last_turn.ended_at, Some("other"), b"\r", || condition != 1, || Ok(true)).unwrap());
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
