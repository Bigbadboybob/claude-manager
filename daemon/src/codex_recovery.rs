//! Same-pane recovery for lost Codex continuations and capacity refusals.
//! The daemon is the sole owner (no viewer is required). Persist the attempt
//! BEFORE typing native /fork; an uncertain write is never replayed on restart.
//! Receipts retain the v6 three-attempt field for older brains; the optional
//! persistent count carries later attempts. On rollback the older brain accepts
//! the receipt but stops after its third-attempt budget on the next failure.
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
        Self { enabled: true, max_attempts: 3, backoff_secs: [20, 180, 600] }
    }
}

impl Config {
    // The configured threshold selects the last downgrade opportunity.
    fn limit(&self) -> u32 { self.max_attempts.clamp(1, 3) }
}

const FORK_BIND_SECS: f64 = 30.0;
const CAPACITY_FAILURE_WINDOW_SECS: f64 = 1800.0;
const CAPACITY_FAILURES_FOR_DOWNGRADE: usize = 2;
const PERSISTENT_RETRY_SECS: u64 = 600;
const PERSISTENT_ALERT_ATTEMPT: u32 = 6;
const MAX_CANCELS_PER_FAILURE: u32 = 3;

/// Every cancellation is proof that no PTY bytes were written. I/O errors
/// remain ambiguous and must never enter this retryable path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CancelCause {
    OperatorTypedAfterCapture,
    InputAfterCapture,
    TypedAfterLastInput,
    ScreenChanged,
    BeforeWriteRefused,
    AgentStateChanged,
    NativeNotificationInFlight,
    LegacyUnknown,
}

impl CancelCause {
    fn description(self) -> &'static str {
        match self {
            Self::OperatorTypedAfterCapture => "operator typed after capture",
            Self::InputAfterCapture => "input after capture",
            Self::TypedAfterLastInput => "typed > last input (recent typing)",
            Self::ScreenChanged => "screen changed",
            Self::BeforeWriteRefused => "before_write refused",
            Self::AgentStateChanged => "agent state changed",
            Self::NativeNotificationInFlight => "native notification in flight (recovery_input_guard)",
            Self::LegacyUnknown => "legacy cancellation (guard cause was not recorded)",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForkWriteOutcome {
    Submitted,
    Cancelled(CancelCause),
}

#[derive(Clone, Debug)]
pub(crate) struct PendingRecovery {
    until: f64,
    attempt: u32,
    turn_seq: u64,
    failure_at: Option<f64>,
    transcript: String,
}

impl PendingRecovery {
    pub(crate) fn matches_transcript(&self, transcript: Option<&str>) -> bool {
        transcript == Some(self.transcript.as_str())
    }
    pub(crate) fn annotate(&self, agent: &mut AgentState, now: f64) {
        // Manual input/fork or a newer turn invalidates the countdown even
        // before the next recovery tick clears the transient record.
        if self.until > now && failed_boundary(agent) && agent.turn_seq == self.turn_seq
            && agent.last_turn.ended_at == self.failure_at
        {
            agent.detail.recovery_pending_until = Some(self.until);
            agent.detail.recovery_attempt = Some(self.attempt);
            agent.detail.recovery_max_attempts = None;
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    #[default]
    LostContinuation,
    Capacity,
    Quota,
    Transport,
    Attention,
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

pub(crate) fn reconcile_input_busy(base: &Path, uid: &str) -> bool {
    let Some(path) = extra_receipt_path(base, uid) else { return true; };
    match load(&path) {
        Ok(Some(r)) => matches!(r.reason, Reason::Quota | Reason::Transport)
            && matches!(r.phase.as_str(), "claimed" | "resume_queued" | "write_failed_or_uncertain" | "restarting"),
        Ok(None) => false,
        Err(_) => true,
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    persistent_attempts: Option<u32>,
    #[serde(default)]
    cancel_count: u32,
    #[serde(default)]
    cancel_cause: Option<CancelCause>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quota_alert_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    persistent_alert_id: Option<String>,
    /// The stop itself can follow the attempted turn (budget exhausted on the
    /// fork's next failure). Keep that boundary separate from write identity.
    #[serde(default)]
    stopped_at: Option<f64>,
    #[serde(default)]
    stopped_turn: Option<(String, u64)>,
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
    #[serde(default)]
    capacity_final_attempt_downgrade: bool,
    /// Account-pool quota park: when the pool first showed room after this
    /// episode's failure (Owner is alerted 30 minutes later if still parked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pool_room_at: Option<f64>,
    /// When CM last restarted the session's process for this quota episode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restart_at: Option<f64>,
    /// The process that restart stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restart_pid: Option<i32>,
    /// Restarts in this quota episode (the backoff counts from these).
    #[serde(default, skip_serializing_if = "is_zero")]
    restarts: u32,
}

fn is_zero(v: &u32) -> bool { *v == 0 }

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

fn extra_receipt_path(base: &Path, uid: &str) -> Option<PathBuf> {
    receipt_path(base, uid)?;
    Some(base.with_file_name(format!("daemon-codex-extra-recovery-{uid}.json")))
}

pub(crate) fn extra_recovery_active(base: &Path, uid: &str) -> bool {
    let Some(path) = extra_receipt_path(base, uid) else { return true; };
    match load(&path) {
        Ok(Some(r)) => r.reason == Reason::Transport
            && matches!(r.phase.as_str(), "waiting" | "claimed" | "resume_queued" | "write_failed_or_uncertain"),
        Ok(None) => false,
        Err(_) => true,
    }
}

fn load(path: &Path) -> std::io::Result<Option<Receipt>> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let mut receipt: Receipt = serde_json::from_slice(&bytes)?;
            if !matches!(receipt.version, 1..=7) || !receipt.claimed_at.is_finite()
                || (receipt.attempts > 3 && (receipt.version < 7 || !matches!(receipt.reason, Reason::Capacity | Reason::Quota)))
                || receipt.persistent_attempts.is_some_and(|n| receipt.version != 6
                    || receipt.reason != Reason::Capacity || receipt.attempts != 3 || n <= 3)
                || (receipt.attempts == 0 && receipt.version < 6)
                || receipt.failure_at.is_some_and(|at| !at.is_finite())
                || receipt.stopped_at.is_some_and(|at| !at.is_finite())
                || receipt.capacity_failures.iter().any(|f| !f.failure_at.is_finite())
                || receipt.capacity_window_counted_failures.iter().any(|at| !at.is_finite())
            {
                return Err(std::io::Error::other("unsupported Codex recovery receipt"));
            }
            if let Some(attempts) = receipt.persistent_attempts {
                receipt.attempts = attempts;
            }
            // Old receipts charged a provably unwritten command to the attempt
            // budget. Normalize only that phase, once; ambiguous writes retain
            // their existing budget and replay prohibition.
            if receipt.version < 6 && receipt.phase == "cancelled_input_or_state_changed" {
                receipt.version = 6;
                receipt.attempts -= 1;
                receipt.cancel_count = 1;
                receipt.cancel_cause = Some(CancelCause::LegacyUnknown);
            }
            if receipt.phase == "stopped" && receipt.stopped_at.is_none() {
                // Legacy receipts name the attempted turn, not necessarily the
                // later failure that exhausted the budget. Their durable write
                // time fences off that failure without requiring an observed
                // successful turn between the stop and a later error.
                receipt.stopped_at = Some(path.metadata()?.modified()?
                    .duration_since(std::time::UNIX_EPOCH).map_err(std::io::Error::other)?
                    .as_secs_f64().max(receipt.claimed_at)
                    .max(receipt.failure_at.unwrap_or(receipt.claimed_at)));
            }
            Ok(Some(receipt))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn save(path: &Path, receipt: &Receipt) -> std::io::Result<()> {
    let mut wire = receipt.clone();
    if wire.reason == Reason::Quota && wire.attempts > 3 {
        wire.version = 7;
    } else if wire.version >= 6 {
        wire.version = 6;
        wire.persistent_attempts = (wire.reason == Reason::Capacity && wire.attempts > 3)
            .then_some(wire.attempts);
        if wire.persistent_attempts.is_some() { wire.attempts = 3; }
    }
    crate::state::write_json_atomic(path, &serde_json::to_string(&wire)?, true)
}

/// Small durable receipt summary for authorized transcript reads.
pub(crate) fn status(base: &Path, uid: &str) -> Option<serde_json::Value> {
    let legacy = load(&receipt_path(base, uid)?).ok()?;
    let receipt = if legacy.as_ref().is_some_and(|r| r.phase != "rearmed") {
        legacy
    } else {
        let extra = load(&extra_receipt_path(base, uid)?).ok()?;
        if extra.as_ref().is_some_and(|r| r.phase != "rearmed") { extra } else { legacy.or(extra) }
    }?;
    Some(serde_json::json!({"phase": receipt.phase, "attempts": receipt.attempts,
        "stopped_at":receipt.stopped_at, "stopped_turn":receipt.stopped_turn,
        "cancel_count":receipt.cancel_count, "cancel_cause":receipt.cancel_cause,
        "persistent_alert_id":receipt.persistent_alert_id,
        "reason": receipt.reason, "error_kind": receipt.error_kind,
        "current_model":receipt.current_model, "starting_model":receipt.starting_model,
        "requested_model":receipt.requested_model, "model_phase":receipt.model_phase,
        "turn_seq":receipt.turn_seq, "relay_turn_seq":receipt.relay_turn_seq,
        "refusal_reason":receipt.refusal_reason, "observed_relay_turn_seq":receipt.observed_relay_turn_seq,
        "capacity_failures":receipt.capacity_failures,
        "capacity_window_counted_failures":receipt.capacity_window_counted_failures,
        "capacity_window_reset":receipt.capacity_window_reset,
        "capacity_final_attempt_downgrade":receipt.capacity_final_attempt_downgrade,
        "model_changes":receipt.model_changes}))
}

/// An observed completed, post-attempt turn rearms the episode. An active
/// episode's next failure spends its remaining capacity budget; stopped
/// episodes additionally use their durable stop boundary below.
fn successful_since(agent: &AgentState, receipt: &Receipt) -> bool {
    agent.source == Source::Relay
        && agent.last_turn.status == Some(TurnStatus::Completed)
        && agent.last_turn.ended_at.is_some_and(|at| at > receipt.claimed_at)
}

fn failure_after_stop(target: &Target, receipt: &Receipt) -> bool {
    let agent = &target.agent;
    receipt.phase == "stopped" && receipt.reason == Reason::Capacity
        && receipt.stopped_turn.as_ref().is_none_or(|(transcript, turn)|
            *transcript != target.transcript || *turn != agent.turn_seq)
        && failed_boundary(agent) && receipt.stopped_at.is_some_and(|stopped|
            agent.last_turn.ended_at.is_some_and(|at| at > stopped.max(receipt.claimed_at)
                .max(receipt.failure_at.unwrap_or(receipt.claimed_at))))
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
    agent.last_turn.ended_at
        .filter(|at| at.is_finite())
        .is_some_and(|at| now >= at + retry_delay(config, attempts))
}

fn retry_delay(config: &Config, attempts: u32) -> f64 {
    if attempts >= 3 { PERSISTENT_RETRY_SECS as f64 }
    else { config.backoff_secs[attempts as usize] as f64 }
}

fn same_failure(target: &Target, receipt: &Receipt) -> bool {
    failed_boundary(&target.agent) && target.transcript == receipt.source_transcript
        && target.agent.last_turn.ended_at == receipt.failure_at
        && target.agent.turn_seq == receipt.turn_seq
        && target.relay_turn_seq == receipt.relay_turn_seq
}

fn same_extra_failure(target: &Target, receipt: &Receipt) -> bool {
    if same_failure(target, receipt) { return true; }
    // A relay restart can make the daemon count the restored start again.
    // The persisted park binds the original thread, relay counter and failure
    // time, so the same quota receipt must not become a fresh episode.
    if receipt.reason != Reason::Quota || !failed_boundary(&target.agent)
        || target.agent.detail.turn_start_observed != Some(true)
        || !same_thread(&target.transcript, &receipt.source_transcript)
        || target.agent.last_turn.ended_at != receipt.failure_at
        || target.relay_turn_seq.is_none() || target.relay_turn_seq != receipt.relay_turn_seq {
        return false;
    }
    let Some(thread) = crate::session::transcript_id_from_path(&target.transcript) else { return false; };
    let path = crate::notifications::directory(&target.messaging_root, &target.uid).join("codex-park");
    std::fs::read(path).ok().and_then(|v| serde_json::from_slice::<serde_json::Value>(&v).ok())
        .is_some_and(|park| park["thread_id"].as_str() == Some(thread.as_str())
            && park["turn_id"].as_str().is_some_and(|id| !id.is_empty())
            && park["turn_start_observed"] == true
            && park["failed_at"].as_f64() == receipt.failure_at
            && park["relay_turn_seq"].as_u64() == receipt.relay_turn_seq)
}

/// A resumed Codex process may rebind the session to a different rollout
/// path for the same thread; the thread id is the conversation's identity.
fn same_thread(a: &str, b: &str) -> bool {
    a == b || crate::session::transcript_id_from_path(a)
        .is_some_and(|id| crate::session::transcript_id_from_path(b).as_deref() == Some(id.as_str()))
}

fn cancel_retry_at(receipt: &Receipt, config: &Config) -> Option<f64> {
    let step = receipt.attempts.saturating_add(receipt.cancel_count).min(2) as usize;
    receipt.failure_at.map(|at| (at + config.backoff_secs[step] as f64)
        // Once all absolute backoff steps have passed, keep retries spaced.
        .max(receipt.claimed_at + config.backoff_secs[0] as f64))
}

fn pending_until(target: &Target, until: f64, attempt: u32) {
    target.input.set_codex_recovery_pending(Some(PendingRecovery {
        until, attempt, turn_seq:target.agent.turn_seq,
        failure_at:target.agent.last_turn.ended_at,
        transcript:target.transcript.clone(),
    }));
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
    /// This host's Codex routes through CM's account pool (codex-lb).
    pool: bool,
    /// Wall-clock start of the session's current process, when readable.
    started_at: Option<f64>,
    /// The latest successful turn end of another Codex session on this host.
    host_success_at: Option<f64>,
    /// The host's canary while the pool shows no room.
    canary: bool,
    /// A workflow participant or continuous session (A-R refuses these).
    managed: bool,
    /// The session's codex-park is active (not left stale by a later turn).
    park_active: bool,
    /// Set by `extra_step` when a quota-recovery restart is due: the failure
    /// it is for. `step_at` hands the target to the restart worker.
    restart: std::cell::Cell<Option<f64>>,
}

/// Called by the existing single agent-state ticker. No I/O or writes while
/// DaemonState is locked. Queued workers hold only handles to that exact process.
pub(crate) fn tick(state: &Arc<Mutex<DaemonState>>) {
    // Independent of recovery being enabled: a superseded park only fences wakes.
    release_superseded_parks(state, crate::agent_state::unix_now());
    // A config read (one key, cached by mtime), so it stays outside the lock.
    let pool = pool_provider();
    let base_dir;
    let mut successes = Vec::new();
    let mut targets: Vec<_> = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if st.restarting { return; }
        // Clear intent for disabled/excluded/replaced sessions as well as
        // targets. Eligible targets below replace it with their current due time.
        for session in st.sessions.values() {
            session.agent_state.lock().unwrap_or_else(|p| p.into_inner()).codex_recovery_pending = None;
        }
        if !st.config.codex_recovery.enabled { return; }
        let Some(base) = &st.daemon_sessions_path else { return; };
        base_dir = base.parent().map(Path::to_path_buf);
        if pool {
            // Every Codex session's latest successful turn: evidence that the
            // pool routes work again, even from a session not targeted here.
            successes = st.sessions.iter().filter(|(_, s)| s.session_type == "codex" && !s.last_exit.kernel_set())
                .filter_map(|(uid, s)| {
                    let (agent, _) = crate::agent_state::current_recovery_snapshot(s);
                    (agent.source == Source::Relay && agent.last_turn.status == Some(TurnStatus::Completed))
                        .then_some(())?;
                    Some((uid.clone(), agent.last_turn.ended_at?))
                }).collect();
        }
        st.sessions.iter().filter_map(|(uid, s)| {
            if s.session_type != "codex" || s.last_exit.kernel_set()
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
            // One bounded marker read, only for a quota failure on a pool host.
            let park_active = pool && failed_boundary(&agent)
                && agent.detail.error_kind.as_deref().is_some_and(|kind| QUOTA_KINDS.contains(&kind))
                && park_active(&st.messaging_root, uid, s);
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
                pool, started_at: None, host_success_at: None, canary: false,
                managed: s.workflow_run_id.is_some() || s.continuous_task_id.is_some(),
                park_active,
                restart: std::cell::Cell::new(None),
            })
        }).collect()
    };
    if pool { pool_evidence(&mut targets, &successes, process_started_at); }
    if let Some(dir) = base_dir { orphaned_restarts(state, &dir, crate::agent_state::unix_now()); }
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
        receipt.stopped_at = Some(crate::agent_state::unix_now().max(receipt.claimed_at)
            .max(receipt.failure_at.unwrap_or(receipt.claimed_at))
            .max(target.agent.last_turn.ended_at.unwrap_or(receipt.claimed_at)));
        receipt.stopped_turn = Some((target.transcript.clone(), target.agent.turn_seq));
        save(&target.receipt, receipt)?;
        eprintln!("cm-daemon: Codex recovery {} stopped after {} attempts: {why}", target.uid, receipt.attempts);
    }
    if receipt.alert_id.is_some() { return Ok(()); }
    let Some(state) = target.state.upgrade() else { return Ok(()); };
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    if st.restarting { return Ok(()); }
    let message = format!(
        "Codex recovery stopped for {} (uid {}): provider capacity refusal ({}) after {} native /fork attempts. {}. Automatic recovery is held for this failure; a later completed turn or a new failed turn can rearm capacity recovery.",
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

/// Escalate once per episode without stopping retries. The stable message lets
/// a later tick reconcile a crash between queue persistence and receipt save.
fn alert_persistent_capacity(target: &Target, receipt: &mut Receipt) -> std::io::Result<()> {
    if receipt.reason != Reason::Capacity || receipt.attempts < PERSISTENT_ALERT_ATTEMPT
        || receipt.persistent_alert_id.is_some()
        || !matches!(receipt.phase.as_str(), "submitted" | "forked" | "resume_queued")
    { return Ok(()); }
    let Some(state) = target.state.upgrade() else { return Ok(()); };
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    if st.restarting { return Ok(()); }
    let message = format!("Codex session {} has reached 6 capacity recovery attempts. Automatic recovery continues every 600 seconds; check provider capacity and the session.", target.uid);
    let pending = crate::owner_attention::snapshot(&st).map_err(std::io::Error::other)?;
    let id = if let Some(alert) = pending.get(&target.uid).filter(|a| a.message == message) {
        Some(alert.id.clone())
    } else {
        crate::owner_attention::raise_system(&st, &target.uid, &message).map_err(std::io::Error::other)?
    };
    if let Some(id) = id {
        receipt.persistent_alert_id = Some(id);
        save(&target.receipt, receipt)?;
    }
    Ok(())
}

fn save_cancel(target: &Target, receipt: &mut Receipt) -> std::io::Result<()> {
    if receipt.cancel_count >= MAX_CANCELS_PER_FAILURE {
        let why = format!("cancelled {} times on the same failure; last cancel cause: {}",
            receipt.cancel_count, receipt.cancel_cause.unwrap_or(CancelCause::LegacyUnknown).description());
        stop_and_alert(target, receipt, &why)
    } else { save(&target.receipt, receipt) }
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

fn model_notice(receipt: &Receipt) -> String {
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
    let final_attempt = if receipt.capacity_final_attempt_downgrade {
        " Initial downgrade threshold requested an eligible downgrade because an earlier verified same-model fork in this episode failed."
    } else { "" };
    format!(" Capacity recovery attempt {} (persistent): {outcome} (started on {starting}). Window: {} earlier verified same-model capacity forks in the {:.0}s before this failure; rolling threshold {} (failure times: {times}).{reset}{final_attempt} Confirmed model changes persist; no automatic restoration.",receipt.attempts,
        receipt.capacity_window_counted_failures.len(),CAPACITY_FAILURE_WINDOW_SECS,CAPACITY_FAILURES_FOR_DOWNGRADE)
}

fn extra_reason(target: &Target) -> Option<Reason> {
    if !failed_boundary(&target.agent) || target.agent.detail.turn_start_observed != Some(true) { return None; }
    match target.agent.detail.error_kind.as_deref() {
        Some("usageLimitExceeded" | "usage_limit_exceeded" | "accounts_unavailable" | "owner_account_unavailable") => Some(Reason::Quota),
        Some("transient_transport") => Some(Reason::Transport),
        Some("serverOverloaded" | "previous_response_not_found") => None,
        Some("other") => {
            let snapshot = target.fanout.snapshot_since(None);
            if snapshot.closed { return None; }
            let mut screen = PtyModeTracker::with_size(target.cols.max(1) as usize, target.rows.max(1) as usize);
            screen.feed(&snapshot.bytes, Instant::now());
            if !screen.codex_recovery_composer_ready() { return None; }
            if reason(&target.agent, &screen.visible_text()).is_some() { None } else { Some(Reason::Attention) }
        }
        _ => Some(Reason::Attention),
    }
}

fn extra_alert(target: &Target, receipt: &mut Receipt, why: &str) -> std::io::Result<()> {
    let extra_path = extra_receipt_path(&target.receipt, &target.uid).ok_or_else(|| std::io::Error::other("invalid session uid"))?;
    if receipt.alert_id.is_some() { return Ok(()); }
    if receipt.alert_reason.is_none() {
        receipt.alert_reason = Some(why.into());
        save(&extra_path, receipt)?;
    }
    let why = receipt.alert_reason.as_deref().unwrap_or(why);
    let Some(state) = target.state.upgrade() else { return Ok(()); };
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    if st.restarting { return Ok(()); }
    // Provider text can contain credentials; show only a bounded safe kind.
    let kind = match receipt.error_kind.as_deref() {
        Some("cyber_policy") => "cyber_policy",
        Some("unauthorized" | "auth" | "authentication") => "auth",
        Some("usageLimitExceeded" | "usage_limit_exceeded") => "usage_limit_exceeded",
        Some("accounts_unavailable") => "accounts_unavailable",
        Some("owner_account_unavailable") => "owner_account_unavailable",
        Some("transient_transport") => "transient_transport",
        Some("invalid_request") => "invalid_request",
        Some("other") => "other",
        _ => "unknown",
    };
    let detail = match kind {
        "cyber_policy" => "provider flagged the request for possible cybersecurity risk",
        "auth" => "provider authentication was rejected",
        "invalid_request" => "provider rejected an incompatible parallel_tool_calls request",
        "usage_limit_exceeded" => "provider reported that the usage limit was reached",
        "accounts_unavailable" => "the provider account pool is unavailable",
        "owner_account_unavailable" => "the previous response's owner account is unavailable",
        "transient_transport" => "provider transport failed",
        _ => "provider error text withheld because it is not safely classified",
    };
    let message = format!("Codex session {} (uid {}) needs attention: {} ({kind}); {}.", target.label, target.uid, why, detail);
    let pending = crate::owner_attention::snapshot(&st).map_err(std::io::Error::other)?;
    let id = if let Some(alert) = pending.get(&target.uid).filter(|a| a.message == message) {
        Some(alert.id.clone())
    } else {
        crate::owner_attention::raise_system(&st, &target.uid, &message).map_err(std::io::Error::other)?
    };
    if let Some(id) = id { receipt.alert_id = Some(id); save(&extra_path, receipt)?; }
    Ok(())
}

fn clear_extra_alert(target: &Target, receipt: &mut Receipt) -> std::io::Result<()> {
    let Some(id) = receipt.alert_id.as_deref() else { return Ok(()); };
    let Some(state) = target.state.upgrade() else { return Ok(()); };
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    crate::owner_attention::clear_system(&st, &target.uid, id).map_err(std::io::Error::other)?;
    receipt.alert_id = None;
    Ok(())
}

fn quota_retry_due(uid: &str, failure_at: f64, reset_at: Option<f64>, attempts: u32) -> f64 {
    let hash = uid.bytes().fold(attempts as u64, |h,b| h.wrapping_mul(31).wrapping_add(b as u64));
    let jitter = (hash % 241) as f64;
    match reset_at.filter(|at| at.is_finite()) {
        Some(reset) => reset.max(failure_at) + 60.0 + jitter,
        None if attempts == 0 => failure_at + 900.0,
        None => failure_at + 1800.0 + jitter,
    }
}

/// Probe files are local observations, not a network poll. Recheck a newly
/// written scoped proof immediately; cache a failed hash validation until the
/// probe changes so a bad proof cannot make the ticker hash a binary each second.
fn scoped_quota_ready(target: &Target, failure_at: f64, now: f64) -> bool {
    let Some(root) = target.receipt.parent() else { return false; };
    let config = root.join("codex-probe-config.json");
    let state = root.join("codex-probe-state.json");
    let Some(modified) = std::fs::metadata(&state).ok().and_then(|m| m.modified().ok())
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()) else { return false; };
    let Some(config_modified) = std::fs::metadata(&config).ok().and_then(|m| m.modified().ok())
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_nanos()) else { return false; };
    let Some(probe) = std::fs::read(&state).ok().and_then(|v| serde_json::from_slice::<serde_json::Value>(&v).ok()) else { return false; };
    let Some(checked) = probe["checked_at"].as_f64() else { return false; };
    if checked > now || now - checked > 3660.0 { return false; }
    let thread = crate::session::transcript_id_from_path(&target.transcript);
    if probe["session_uid"].as_str() != Some(target.uid.as_str())
        || !thread.as_deref().is_some_and(|id| probe["thread_id"].as_str() == Some(id)) { return false; }
    let model_matches = target.model.as_ref().is_some_and(|model| std::fs::read(&config).ok()
        .and_then(|v| serde_json::from_slice::<serde_json::Value>(&v).ok())
        .is_some_and(|v| v["requested_model"].as_str() == Some(model.as_str())));
    if !model_matches { return false; }
    type ProbeCache = HashMap<String, (u128, u128, u64, bool, f64)>;
    static CACHE: OnceLock<Mutex<ProbeCache>> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    if let Some((stamp, config_stamp, failure, result, checked_at)) = cache.get(&target.uid) {
        if *stamp == modified && *config_stamp == config_modified && *failure == failure_at.to_bits()
            && (!*result || now < *checked_at + 10.0) { return *result; }
    }
    // Drop the lock before the executable/auth helper hashes.
    drop(cache);
    let ready = crate::continuous::codex_account::ok_after(&config, &state, failure_at as u64, now);
    cache = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    if cache.len() >= 4096 { cache.clear(); }
    cache.insert(target.uid.clone(), (modified, config_modified, failure_at.to_bits(), ready, now));
    ready
}

// ---------------------------------------------------------------------------
// Account-pool quota parks: restart in place once the pool has room.
//
// Behind CM's codex-lb pool (`model_provider = "cm_pool"`), a park's
// `resumes_at` is one exhausted account's reset, and a retry in the process
// that failed stays bound to that account (the previous response's owner).
// Only a new process is routed afresh, so CM restarts the session in place
// (A-R's primitive: same uid, conversation resumed) once the pool shows room,
// then delivers the reconcile notice. A direct `openai` provider keeps the
// schedule above. See doc/messaging/NATIVE_NOTIFICATIONS.md.
// ---------------------------------------------------------------------------

/// `killed_by` for CM's quota-recovery restart. The TUI and session monitors
/// read it as a stop that comes straight back, like a transcript rotation.
pub(crate) const QUOTA_RECOVERY_KILLER: &str = "codex-quota-recovery";
/// `killed_by` announced when that restart could not bring the session back.
pub(crate) const QUOTA_RECOVERY_FAILED: &str = "codex-quota-recovery failed";
/// At most this many quota-recovery restarts per host per minute.
const RESTARTS_PER_MINUTE: usize = 2;
/// Owner is alerted when a session is still parked this long after CM first
/// saw the pool with room.
const ROOM_ALERT_SECS: f64 = 1800.0;
/// Gaps before restarting the same session again, after its 1st, 2nd and
/// later restarts in one quota episode.
const RESTART_BACKOFF_SECS: [f64; 3] = [900.0, 1800.0, 3600.0];
/// While the pool shows no room, one parked session per host is the canary:
/// restarted 15 minutes after its failure, then 30 minutes and an hour after
/// the previous canary, then hourly.
const CANARY_FIRST_SECS: f64 = 900.0;
const CANARY_BACKOFF_SECS: [f64; 2] = [1800.0, 3600.0];
/// How long a restart may take to come back before it counts as lost.
const RESTART_SETTLE_SECS: f64 = 300.0;
/// Recent terminal input (Owner typing in the pane) defers a restart.
const INPUT_QUIET: std::time::Duration = std::time::Duration::from_secs(120);

const QUOTA_KINDS: [&str; 4] = ["usageLimitExceeded", "usage_limit_exceeded", "accounts_unavailable", "owner_account_unavailable"];

/// Whether this host's Codex routes through CM's account pool. Reads only the
/// top-level `model_provider` key: the line scan stops at the first table, so
/// provider definitions and auth settings below it are never read.
fn pool_provider() -> bool {
    crate::codex_trust::codex_config_path().is_some_and(|path| pool_provider_at(&path))
}

fn pool_provider_at(path: &Path) -> bool {
    type Stamp = (PathBuf, Option<std::time::SystemTime>, u64);
    static CACHE: OnceLock<Mutex<Option<(Stamp, bool)>>> = OnceLock::new();
    let Ok(meta) = std::fs::metadata(path) else { return false; };
    let stamp = (path.to_path_buf(), meta.modified().ok(), meta.len());
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    if let Some((cached, value)) = cache.as_ref() {
        if *cached == stamp { return *value; }
    }
    let value = std::fs::File::open(path).ok()
        .and_then(|file| top_level_provider(std::io::BufReader::new(file)))
        .is_some_and(|provider| provider == "cm_pool");
    *cache = Some((stamp, value));
    value
}

/// The top-level `model_provider` of a Codex config.toml, if set before the
/// first `[table]` header. Reads nothing past that header.
fn top_level_provider(reader: impl BufRead) -> Option<String> {
    for line in reader.lines() {
        let line = line.ok()?;
        let line = line.trim();
        if line.starts_with('[') { return None; }
        let Some(rest) = line.strip_prefix("model_provider") else { continue; };
        let Some(value) = rest.trim_start().strip_prefix('=') else { continue; };
        let value = value.trim();
        let value = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => value[1..].split(quote).next()?,
            _ => value.split('#').next()?.trim(),
        };
        return Some(value.to_string());
    }
    None
}

/// The session's codex-park still holds its failed boundary (an unreadable
/// marker counts as active). A park left behind by a later turn is stale.
fn park_active(root: &Path, uid: &str, session: &crate::session::DaemonSession) -> bool {
    crate::control::codex_park_state(root, uid, session).is_active()
}

/// native_codex.py deletes the park when the first post-failure turn
/// completes. The daemon waits this long before it does the same, so it only
/// covers completions the relay could not (another thread, a relay restarted
/// mid-turn) and never races the relay's own release.
const PARK_RELEASE_GRACE_SECS: f64 = 60.0;

/// The park a completed post-failure turn superseded: after an A-R, or input
/// that went through, the marker no longer describes the process, and while
/// the file exists it still holds every automatic wake and continuous redrive.
fn superseded_park(root: &Path, uid: &str, session: &crate::session::DaemonSession, now: f64) -> Option<serde_json::Value> {
    let (agent, _) = crate::agent_state::current_recovery_snapshot(session);
    if agent.source != Source::Relay || agent.last_turn.status != Some(TurnStatus::Completed) { return None; }
    let ended = agent.last_turn.ended_at.filter(|ended| ended + PARK_RELEASE_GRACE_SECS <= now)?;
    // One stat for idle sessions; the marker is read only when it exists.
    if !crate::notifications::directory(root, uid).join("codex-park").try_exists().ok()? { return None; }
    match crate::control::codex_park_state(root, uid, session) {
        crate::control::CodexParkState::Stale(park)
            if park["failed_at"].as_f64().is_some_and(|failed| ended > failed) => Some(park),
        _ => None,
    }
}

/// Release every superseded park, each only while it is unchanged.
fn release_superseded_parks(state: &Arc<Mutex<DaemonState>>, now: f64) {
    let (root, parks): (PathBuf, Vec<_>) = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if st.restarting { return; }
        let parks = st.sessions.iter().filter(|(_, s)| s.session_type == "codex" && !s.last_exit.kernel_set())
            .filter_map(|(uid, s)| Some((uid.clone(), superseded_park(&st.messaging_root, uid, s, now)?)))
            .collect();
        (st.messaging_root.clone(), parks)
    };
    for (uid, park) in parks {
        match crate::notifications::release_codex_park_if(&root, &uid, &park) {
            Ok(true) => eprintln!("cm-daemon: released the Codex quota park of {uid}: a turn completed after its failure"),
            Ok(false) => {}
            Err(e) => eprintln!("cm-daemon: Codex quota park release for {uid} failed: {e}"),
        }
    }
}

/// Wall-clock start of `pid`: now, less the time since boot, plus its start
/// ticks. `/proc/uptime` keeps this to a clock tick; `btime` is whole seconds,
/// too coarse to order a restart against the failure it recovers.
fn process_started_at(pid: libc::pid_t) -> Option<f64> {
    if pid <= 0 { return None; }
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz <= 0 { return None; }
    let ticks = crate::adopt::proc_starttime(pid).ok()?;
    let uptime: f64 = std::fs::read_to_string("/proc/uptime").ok()?.split_whitespace().next()?.parse().ok()?;
    Some(crate::agent_state::unix_now() - uptime + ticks as f64 / hz as f64)
}

fn quota_boundary(target: &Target) -> bool {
    failed_boundary(&target.agent) && target.agent.detail.turn_start_observed == Some(true)
        && target.agent.detail.error_kind.as_deref().is_some_and(|kind| QUOTA_KINDS.contains(&kind))
}

/// Whether CM may restart this session for a quota park: pooled, not owned
/// by a workflow or the continuous scheduler (A-R refuses both), with a
/// readable process start and an active park.
fn restart_capable(target: &Target) -> bool {
    target.pool && !target.managed && target.started_at.is_some() && target.park_active
}

/// One pass over this tick's targets: process starts for quota-parked
/// sessions, the latest successful turn of every OTHER Codex session on the
/// host, and the canary (the longest-parked restartable session that is
/// still on the process that failed).
fn pool_evidence(targets: &mut [Target], successes: &[(String, f64)], started: impl Fn(libc::pid_t) -> Option<f64>) {
    for target in targets.iter_mut() {
        if quota_boundary(target) { target.started_at = started(target.pid); }
        target.host_success_at = successes.iter().filter(|(uid, _)| *uid != target.uid)
            .map(|(_, at)| *at).fold(None, |max: Option<f64>, at| Some(max.map_or(at, |m| m.max(at))));
    }
    let canary = targets.iter().enumerate().filter(|(_, t)| restart_capable(t) && quota_boundary(t)
            && t.agent.last_turn.ended_at.zip(t.started_at).is_some_and(|(failed, started)| started <= failed))
        .min_by(|(_, a), (_, b)| a.agent.last_turn.ended_at.partial_cmp(&b.agent.last_turn.ended_at)
            .unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.uid.cmp(&b.uid)))
        .map(|(i, _)| i);
    if let Some(i) = canary { targets[i].canary = true; }
}

/// Room in the pool after `failure_at`: another session here completed a
/// turn, a scoped probe succeeded, or the provider's reported reset passed.
fn pool_room(target: &Target, failure_at: f64, now: f64) -> bool {
    target.host_success_at.is_some_and(|at| at > failure_at)
        || target.agent.detail.resumes_at.is_some_and(|at| at.is_finite() && now >= at.max(failure_at) + 60.0)
        || scoped_quota_ready(target, failure_at, now)
}

/// Per-host restart pacing and canary schedule. In memory: a brain restart
/// starts it afresh (at most one early canary per brain restart).
#[derive(Default)]
struct HostPool {
    restarts: std::collections::VecDeque<f64>,
    canary_at: Option<f64>,
    canaries: u32,
}

fn hosts() -> &'static Mutex<HashMap<PathBuf, HostPool>> {
    static HOSTS: OnceLock<Mutex<HashMap<PathBuf, HostPool>>> = OnceLock::new();
    HOSTS.get_or_init(Default::default)
}

fn host_key(target: &Target) -> PathBuf {
    target.receipt.parent().map(Path::to_path_buf).unwrap_or_default()
}

fn stagger_admit(host: &Path, now: f64) -> bool {
    let mut hosts = hosts().lock().unwrap_or_else(|p| p.into_inner());
    let pool = hosts.entry(host.to_path_buf()).or_default();
    pool.restarts.retain(|at| *at <= now && now - *at < 60.0);
    if pool.restarts.len() >= RESTARTS_PER_MINUTE { return false; }
    pool.restarts.push_back(now);
    true
}

fn canary_due(host: &Path, failure_at: f64, now: f64) -> bool {
    let hosts = hosts().lock().unwrap_or_else(|p| p.into_inner());
    match hosts.get(host).and_then(|pool| pool.canary_at.map(|at| (at, pool.canaries))) {
        None => now >= failure_at + CANARY_FIRST_SECS,
        // Room was seen at `at`: the schedule starts over from then.
        Some((at, 0)) => now >= at + CANARY_FIRST_SECS,
        Some((at, n)) => now >= at + CANARY_BACKOFF_SECS[(n as usize - 1).min(1)],
    }
}

fn canary_record(host: &Path, now: f64) {
    let mut hosts = hosts().lock().unwrap_or_else(|p| p.into_inner());
    let pool = hosts.entry(host.to_path_buf()).or_default();
    pool.canary_at = Some(now);
    pool.canaries += 1;
}

fn canary_reset(host: &Path, now: f64) {
    let mut hosts = hosts().lock().unwrap_or_else(|p| p.into_inner());
    let pool = hosts.entry(host.to_path_buf()).or_default();
    pool.canary_at = Some(now);
    pool.canaries = 0;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PoolStep { Wait, Notice, Restart { canary: bool } }

fn quota_alert_reason(receipt: &Receipt) -> &'static str {
    if receipt.pool_room_at.is_some() {
        "still quota-parked 30 minutes after the account pool had room; automatic restarts did not recover it"
    } else {
        "quota or account pool remains unavailable"
    }
}

/// When to act on a pooled quota park. A process that started after the
/// failure (CM's restart, or Owner's A-R) is never restarted for it again: it
/// gets the reconcile notice once there is room or the schedule is due.
fn pool_step(target: &Target, receipt: &mut Receipt, extra_path: &Path, failure_at: f64, attempts: u32, now: f64) -> std::io::Result<PoolStep> {
    let room = pool_room(target, failure_at, now);
    if room {
        canary_reset(&host_key(target), now);
        if receipt.pool_room_at.is_none() {
            receipt.pool_room_at = Some(now);
            let deadline = now + ROOM_ALERT_SECS;
            receipt.quota_alert_at = Some(receipt.quota_alert_at.map_or(deadline, |at| at.min(deadline)));
            save(extra_path, receipt)?;
        }
    }
    let due = now >= quota_retry_due(&target.uid, failure_at, target.agent.detail.resumes_at, attempts);
    let notice = |ready: bool| if ready { PoolStep::Notice } else { PoolStep::Wait };
    let fresh = target.started_at.is_some_and(|started| started > failure_at);
    // CM's own restart: notice at once, whatever the park marker says now.
    if fresh && receipt.phase == "restarted" { return Ok(PoolStep::Notice); }
    if !restart_capable(target) {
        return Ok(notice(scoped_quota_ready(target, failure_at, now) || due));
    }
    if fresh { return Ok(notice(room || due)); }
    if room {
        let next = receipt.restart_at.filter(|_| receipt.restarts > 0)
            .map(|at| at + RESTART_BACKOFF_SECS[(receipt.restarts as usize - 1).min(2)]);
        return Ok(if next.is_some_and(|next| now < next) { PoolStep::Wait } else { PoolStep::Restart { canary: false } });
    }
    if target.canary && canary_due(&host_key(target), failure_at, now) {
        return Ok(PoolStep::Restart { canary: true });
    }
    Ok(PoolStep::Wait)
}

/// Claim a restart after every notice fence passed: persist it, then hand
/// the target to the restart worker (see `step_at`).
fn queue_restart(target: &Target, receipt: &mut Receipt, extra_path: &Path, failure_at: f64, canary: bool, now: f64) -> std::io::Result<bool> {
    let lifecycle = crate::claude_recovery::lifecycle_gate(&target.uid);
    let Ok(_lifecycle) = lifecycle.try_write() else { return Ok(true); };
    let eligible = target.state.upgrade().is_some_and(|state| {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        !st.restarting && !st.draining && st.sessions.get(&target.uid).is_some_and(|s| {
            s.pid == target.pid && s.holder_incarnation == target.incarnation
                && s.transcript_path.as_deref() == Some(target.transcript.as_str())
                && s.workflow_run_id.is_none() && s.continuous_task_id.is_none()
                && !s.last_input_at.lock().unwrap_or_else(|p| p.into_inner()).is_some_and(|at| at.elapsed() < INPUT_QUIET)
        })
    });
    let host = host_key(target);
    if !eligible || !stagger_admit(&host, now) { return Ok(true); }
    if canary { canary_record(&host, now); }
    receipt.phase = "restarting".into();
    receipt.restart_at = Some(now);
    receipt.restart_pid = Some(target.pid);
    receipt.restarts = receipt.restarts.saturating_add(1);
    save(extra_path, receipt)?;
    target.restart.set(Some(failure_at));
    Ok(true)
}

/// Stop exactly the process the restart was claimed for, under the state
/// lock that also checks its identity.
fn stop_for_restart(state: &Arc<Mutex<DaemonState>>, target: &Target) -> Result<(), String> {
    let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
    if st.restarting || st.draining { return Err("the daemon is restarting".into()); }
    let session = st.sessions.get_mut(&target.uid).ok_or("the session exited before the restart")?;
    if session.pid != target.pid || session.holder_incarnation != target.incarnation
        || session.transcript_path.as_deref() != Some(target.transcript.as_str())
        || session.workflow_run_id.is_some() || session.continuous_task_id.is_some() {
        return Err("the session changed before the restart".into());
    }
    if process_started_at(session.pid).zip(target.started_at).is_none_or(|(now, then)| (now - then).abs() > 0.5) {
        return Err("the session's process changed before the restart".into());
    }
    session.last_exit.mark_operator_kill_requested();
    session.set_kill_attribution(QUOTA_RECOVERY_KILLER);
    session.kill().map_err(|e| format!("stop outcome unknown: {e}"))?;
    st.record_kill_request(&target.uid, QUOTA_RECOVERY_KILLER, crate::agent_state::unix_now());
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAKE_RESTART: std::cell::RefCell<Option<Box<dyn FnMut(&Target) -> Result<(), String>>>> = const { std::cell::RefCell::new(None) };
}

/// A-R's primitive: stop the process, wait for the reaper, revive the uid
/// (conversation, task, model, effort and permissions come from the record).
fn restart_in_place(state: &Arc<Mutex<DaemonState>>, target: &Target) -> Result<(), String> {
    #[cfg(test)]
    if let Some(result) = FAKE_RESTART.with(|fake| fake.borrow_mut().as_mut().map(|f| f(target))) { return result; }
    stop_for_restart(state, target)?;
    if !crate::rotation::wait_gone(state, &target.uid) {
        return Err("the stopped process did not exit".into());
    }
    crate::control::methods::revive_session(state, &serde_json::json!({"uid": target.uid}))
        .map(|_| ()).map_err(|(_, e)| e)
}

fn restart_worker(mut target: Target, failure_at: f64) {
    let _permit = target._permit.take();
    let Some(state) = target.state.upgrade() else { return; };
    let outcome = restart_in_place(&state, &target);
    let Some(extra_path) = extra_receipt_path(&target.receipt, &target.uid) else { return; };
    let mut receipt = match load(&extra_path) {
        Ok(Some(r)) if r.phase == "restarting" && r.restart_pid == Some(target.pid) && r.failure_at == Some(failure_at) => r,
        other => { eprintln!("cm-daemon: Codex quota restart of {}: receipt changed ({:?})", target.uid, other.map(|r| r.map(|r| r.phase))); return; }
    };
    let now = crate::agent_state::unix_now();
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    let live_pid = st.sessions.get(&target.uid).map(|s| s.pid);
    receipt.phase = match (&outcome, live_pid) {
        (Ok(()), _) => "restarted",
        // Another restart (Owner's A-R) won the race: a new process is up.
        (Err(_), Some(pid)) if pid != target.pid => "restarted",
        // Never stopped: wait for the next opportunity.
        (Err(_), Some(_)) => "parked",
        (Err(_), None) => "stopped",
    }.into();
    if receipt.phase == "stopped" {
        let why = outcome.as_ref().err().map(String::as_str).unwrap_or("unknown");
        receipt.stopped_at = Some(now);
        receipt.stopped_turn = Some((target.transcript.clone(), target.agent.turn_seq));
        crate::rotation::announce_not_back(&st, &target.uid, QUOTA_RECOVERY_FAILED);
        let message = format!("CM stopped Codex session {} (uid {}) to recover it from a quota park, but could not bring it back ({why}). It is NOT running; A-R revives it.", target.label, target.uid);
        match crate::owner_attention::raise_system(&st, &target.uid, &message) {
            Ok(Some(id)) => receipt.alert_id = Some(id),
            Ok(None) => {}
            Err(e) => eprintln!("cm-daemon: Codex quota restart alert for {}: {e}", target.uid),
        }
    }
    drop(st);
    match &outcome {
        Ok(()) => eprintln!("cm-daemon: Codex quota restart of {} (restart {}): restarted in place", target.uid, receipt.restarts),
        Err(e) => eprintln!("cm-daemon: Codex quota restart of {} (restart {}): {e}; now {}", target.uid, receipt.restarts, receipt.phase),
    }
    if let Err(e) = save(&extra_path, &receipt) { eprintln!("cm-daemon: Codex quota restart receipt for {}: {e}", target.uid); }
}

/// A brain that died between a restart's stop and its revive leaves the
/// receipt in `restarting` and the uid gone. Within the new brain's first 15
/// minutes, tell viewers it is not coming back and alert Owner. No automatic
/// revive: the holder may still be handing the process over.
fn orphaned_restarts(state: &Arc<Mutex<DaemonState>>, dir: &Path, now: f64) {
    static STARTED: OnceLock<Instant> = OnceLock::new();
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let uptime = STARTED.get_or_init(Instant::now).elapsed().as_secs();
    if !(120..900).contains(&uptime) { return; }
    {
        let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
        if last.is_some_and(|at| at.elapsed().as_secs() < 60) { return; }
        *last = Some(Instant::now());
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return; };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(uid) = name.to_str().and_then(|n| n.strip_prefix("daemon-codex-extra-recovery-")).and_then(|n| n.strip_suffix(".json")) else { continue; };
        let Ok(Some(mut receipt)) = load(&entry.path()) else { continue; };
        if receipt.phase != "restarting" || receipt.restart_at.is_none_or(|at| now < at + RESTART_SETTLE_SECS) || in_progress(uid) { continue; }
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if st.restarting || st.sessions.contains_key(uid) { continue; }
        receipt.phase = "stopped".into();
        receipt.stopped_at = Some(now);
        crate::rotation::announce_not_back(&st, uid, QUOTA_RECOVERY_FAILED);
        let message = format!("CM stopped Codex session {uid} to recover it from a quota park, but the daemon restarted before it came back. It is NOT running; A-R revives it.");
        if let Ok(Some(id)) = crate::owner_attention::raise_system(&st, uid, &message) { receipt.alert_id = Some(id); }
        drop(st);
        if let Err(e) = save(&entry.path(), &receipt) { eprintln!("cm-daemon: Codex quota restart receipt for {uid}: {e}"); }
    }
}

/// Handle the non-fork error classes. Return false only for the original fork
/// handler. Every external submission is fenced by the same failure identity.
fn extra_step(target: &Target, now: f64) -> std::io::Result<bool> {
    let extra_path = extra_receipt_path(&target.receipt, &target.uid).ok_or_else(|| std::io::Error::other("invalid session uid"))?;
    // Let the original capacity handler settle an attention failure exactly as
    // before, while recording the new failure's own once-only notification.
    if let Some(legacy) = load(&target.receipt)? {
        if matches!(legacy.phase.as_str(), "forked" | "resume_queued")
            && later_failure(&target.agent, &legacy) && extra_reason(target) == Some(Reason::Attention) {
            let mut alert = load(&extra_path)?.filter(|r| r.reason == Reason::Attention && same_failure(target, r))
                .unwrap_or_else(|| Receipt { version: 6, source_transcript: target.transcript.clone(), claimed_at: now,
                    phase: "stopped".into(), attempts: 0, reason: Reason::Attention,
                    error_kind: target.agent.detail.error_kind.clone(), failure_at: target.agent.last_turn.ended_at,
                    turn_seq: target.agent.turn_seq, stopped_at: Some(now), ..Default::default() });
            save(&extra_path, &alert)?;
            extra_alert(target, &mut alert, "non-retryable or unknown failure")?;
            return Ok(false);
        }
    }
    if load(&target.receipt)?.is_some_and(|r| {
        let new_failure_after_stop = r.phase == "stopped" && failed_boundary(&target.agent)
            && target.agent.last_turn.ended_at.zip(r.stopped_at).is_some_and(|(end, stop)| end > stop)
            && (target.transcript != r.source_transcript || target.agent.turn_seq != r.turn_seq);
        let new_nonfork_failure = matches!(r.phase.as_str(), "forked" | "resume_queued")
            && later_failure(&target.agent, &r) && extra_reason(target).is_some();
        r.phase != "rearmed" && !new_failure_after_stop && !new_nonfork_failure
    }) {
        return Ok(false); // Never replace or bypass an active legacy fork episode.
    }
    let existing = load(&extra_path)?;
    let special = |r: &Receipt| matches!(r.reason, Reason::Quota | Reason::Transport | Reason::Attention);
    if existing.as_ref().is_some_and(|r| !special(r) && r.phase != "rearmed") {
        return Ok(true); // An unexpected sidecar must not authorize a replay.
    }
    let current = if existing.as_ref().is_some_and(|r| r.reason == Reason::Attention && same_failure(target, r)) {
        Some(Reason::Attention)
    } else { extra_reason(target) };
    if current.is_none() && !existing.as_ref().is_some_and(special) { return Ok(false); }
    let inherited_changes = existing.as_ref().map_or_else(Vec::new, |r| r.model_changes.clone());
    let inherited_capacity = existing.as_ref().map_or_else(Vec::new, |r| r.capacity_failures.clone());
    let mut old = existing.filter(special);
    if let Some(r) = old.as_mut() {
        // A restart's worker holds this uid's permit until it settles the
        // receipt; seeing `restarting` here means a brain restart cut it off.
        if r.phase == "restarting" {
            r.phase = if r.restart_pid == Some(target.pid) { "parked" } else { "restarted" }.into();
            save(&extra_path, r)?;
        }
        if r.phase == "resume_queued" && successful_since(&target.agent, r) {
            let id = format!("codex-reconcile-{}-{}", (r.failure_at.unwrap_or(0.0) * 1e6) as u64, r.attempts);
            let event = crate::notifications::get(&target.messaging_root, &target.uid, &id)?;
            let observed = event.as_ref().is_some_and(|event| event["status"] == "observed");
            let still_parked = r.reason == Reason::Quota
                && crate::notifications::directory(&target.messaging_root, &target.uid).join("codex-park").try_exists()?;
            if r.reason == Reason::Quota && !still_parked
                && same_thread(&target.transcript, &r.source_transcript) && target.agent.turn_seq > r.turn_seq
                && event.as_ref().is_some_and(|event| event["status"] == "pending") {
                crate::notifications::stop_codex_recovery(&target.messaging_root, &target.uid, &id)?;
                r.phase = "rearmed".into();
                clear_extra_alert(target, r)?;
                save(&extra_path, r)?;
                return Ok(true);
            }
            if !observed || still_parked {
                if now >= r.claimed_at + 60.0 {
                    crate::notifications::stop_codex_recovery(&target.messaging_root, &target.uid, &id)?;
                    r.phase = "stopped".into(); r.stopped_at = Some(now);
                    r.stopped_turn = Some((target.transcript.clone(), target.agent.turn_seq));
                    save(&extra_path, r)?;
                    extra_alert(target, r, "recovery completion could not be attributed safely")?;
                }
                return Ok(true);
            }
            r.phase = "rearmed".into();
            clear_extra_alert(target, r)?;
            save(&extra_path, r)?;
            return Ok(true);
        }
        if r.reason == Reason::Quota && r.quota_alert_at.is_some_and(|at| now >= at) {
            let why = quota_alert_reason(r);
            extra_alert(target, r, why)?;
        }
        if matches!(r.phase.as_str(), "claimed" | "submitted" | "write_failed_or_uncertain") {
            if now >= r.claimed_at + 30.0 {
                r.phase = "stopped".into(); r.stopped_at = Some(now);
                r.stopped_turn = Some((r.source_transcript.clone(), r.turn_seq));
                save(&extra_path, r)?;
                extra_alert(target, r, "recovery submission was uncertain and was not replayed")?;
            }
            return Ok(true);
        }
        if r.phase == "stopped" {
            let newer = failed_boundary(&target.agent) && target.agent.last_turn.ended_at.zip(r.stopped_at)
                .is_some_and(|(end, stop)| end > stop)
                && (!same_thread(&target.transcript, &r.source_transcript) || target.agent.turn_seq != r.turn_seq);
            if !newer { extra_alert(target, r, "automatic recovery stopped")?; return Ok(true); }
            clear_extra_alert(target, r)?;
            old = None;
        }
    }
    let Some(cause) = current else {
        if let Some(r) = old.as_mut() {
            if r.phase == "rearmed" { return Ok(false); }
            if r.phase == "restarted" {
                // The resumed process completed a turn (the agent's own or an
                // Owner prompt) before the notice: it recovered.
                let restart_at = r.restart_at.unwrap_or(r.claimed_at);
                if target.agent.last_turn.status == Some(TurnStatus::Completed)
                    && target.agent.last_turn.ended_at.is_some_and(|at| at > restart_at) {
                    r.phase = "rearmed".into();
                    clear_extra_alert(target, r)?;
                    save(&extra_path, r)?;
                    return Ok(true);
                }
                // Back, but its parked failure never reappeared, so no notice
                // can be fenced to it: Owner checks the session.
                if now >= restart_at + RESTART_SETTLE_SECS
                    && matches!(target.agent.state, State::Idle | State::Errored | State::WaitingOnHuman) {
                    extra_alert(target, r, "CM restarted it after a quota park, but could not deliver the reconcile notice")?;
                }
                return Ok(true);
            }
            if r.phase == "parked" && successful_since(&target.agent, r) {
                let park = crate::notifications::directory(&target.messaging_root, &target.uid).join("codex-park");
                if r.reason == Reason::Quota && same_thread(&target.transcript, &r.source_transcript)
                    && target.agent.turn_seq > r.turn_seq && !park.try_exists()? {
                    r.phase = "rearmed".into();
                    clear_extra_alert(target, r)?;
                    save(&extra_path, r)?;
                    return Ok(true);
                }
                r.phase = "stopped".into(); r.stopped_at = Some(now);
                r.stopped_turn = Some((target.transcript.clone(), target.agent.turn_seq));
                save(&extra_path, r)?;
                extra_alert(target, r, "a different turn changed the parked failure boundary")?;
                return Ok(true);
            }
            if r.phase == "resume_queued" && failed_boundary(&target.agent)
                && target.agent.last_turn.ended_at.is_some_and(|at| at > r.claimed_at)
                && (!same_thread(&target.transcript, &r.source_transcript) || target.agent.turn_seq != r.turn_seq) {
                r.phase = "rearmed".into(); save(&extra_path, r)?;
                return Ok(false);
            }
        }
        return Ok(old.is_some());
    };
    let Some(failure_at) = target.agent.last_turn.ended_at else { return Ok(true); };
    let same = old.as_ref().is_some_and(|r| same_extra_failure(target, r));
    if old.as_ref().is_some_and(|r| r.phase == "resume_queued" && same) {
        let r = old.as_mut().unwrap();
        let id = format!("codex-reconcile-{}-{}", (failure_at * 1e6) as u64, r.attempts);
        let event = crate::notifications::get(&target.messaging_root, &target.uid, &id)?;
        let status = event.as_ref().and_then(|e| e["status"].as_str());
        // A pending notice is provably unwritten. The relay may be advancing
        // a bounded receipt scan; alert on delay without cancelling that scan.
        if status == Some("pending") && now >= r.claimed_at + 60.0 {
            extra_alert(target, r, "recovery notification is still awaiting safe admission")?;
            return Ok(true);
        }
        if matches!(status, Some("uncertain" | "cancelled"))
            || (now >= r.claimed_at + 60.0 && !matches!(status, Some("observed"))) {
            crate::notifications::stop_codex_recovery(&target.messaging_root, &target.uid, &id)?;
            r.phase = "stopped".into(); r.stopped_at = Some(now);
            r.stopped_turn = Some((target.transcript.clone(), target.agent.turn_seq));
            save(&extra_path, r)?;
            extra_alert(target, r, "recovery notification was not safely observed")?;
        }
        return Ok(true);
    }
    let episode = old.as_ref().filter(|r| r.reason == cause && matches!(cause, Reason::Transport | Reason::Quota)
        && matches!(r.phase.as_str(), "resume_queued" | "waiting" | "parked" | "restarted"));
    let attempts = episode.map_or(0, |r| r.attempts);
    // A quota episode's restarts pace the next restart and keep its alert.
    let carried = episode.filter(|r| r.reason == Reason::Quota)
        .map(|r| (r.pool_room_at, r.restart_at, r.restart_pid, r.restarts)).unwrap_or_default();
    if let Some(r) = old.as_mut() {
        if !same && r.phase == "resume_queued"
            && (failure_at <= r.claimed_at
                || (same_thread(&target.transcript, &r.source_transcript) && target.agent.turn_seq == r.turn_seq)) {
            return Ok(true);
        }
        if !same && r.phase != "resume_queued" && r.phase != "rearmed" {
            let newer = matches!(r.phase.as_str(), "waiting" | "parked" | "restarted")
                && failure_at > r.failure_at.unwrap_or(f64::INFINITY)
                && (!same_thread(&target.transcript, &r.source_transcript) || target.agent.turn_seq != r.turn_seq);
            if !newer {
                if r.phase == "restarted" && r.restart_at.is_some_and(|at| now >= at + RESTART_SETTLE_SECS) {
                    extra_alert(target, r, "CM restarted it after a quota park, but could not deliver the reconcile notice")?;
                }
                return Ok(true);
            }
        }
    }
    let inherited_alert = old.as_ref().filter(|r| r.reason == cause && (attempts > 0 || carried.3 > 0))
        .map(|r| (r.alert_id.clone(), r.alert_reason.clone())).unwrap_or_default();
    let quota_alert_at = if cause == Reason::Quota {
        let old_deadline = old.as_ref().filter(|r| r.reason == Reason::Quota && (attempts > 0 || carried.3 > 0)).and_then(|r| r.quota_alert_at);
        let new_deadline = target.agent.detail.resumes_at.filter(|v| v.is_finite()).map(|v| v + 900.0);
        match (old_deadline, new_deadline) { (Some(a), Some(b)) => Some(a.min(b)), (a, b) => a.or(b) }
    } else { None };
    let mut receipt = if same { old.unwrap() } else { Receipt {
        version: 6, source_transcript: target.transcript.clone(), claimed_at: now,
        phase: if cause == Reason::Quota { "parked" } else { "waiting" }.into(),
        attempts, reason: cause, error_kind: target.agent.detail.error_kind.clone(),
        failure_at: Some(failure_at), turn_seq: target.agent.turn_seq,
        relay_turn_seq: target.relay_turn_seq, model_changes: inherited_changes,
        capacity_failures: inherited_capacity, alert_id: inherited_alert.0, alert_reason: inherited_alert.1, quota_alert_at,
        pool_room_at: carried.0, restart_at: carried.1, restart_pid: carried.2, restarts: carried.3, ..Default::default()
    }};
    if !same { save(&extra_path, &receipt)?; }
    // A pooled session that CM can restart keeps recovering with backoff;
    // Owner is alerted at the fourth attempt instead.
    let restartable = cause == Reason::Quota && restart_capable(target);
    if restartable && attempts >= 4 {
        extra_alert(target, &mut receipt, "quota recovery failed four attempts; CM keeps restarting it with backoff")?;
    }
    if cause == Reason::Attention || (cause == Reason::Transport && attempts >= 3) || (cause == Reason::Quota && attempts >= 4 && !restartable) {
        receipt.phase = "stopped".into(); receipt.stopped_at = Some(now);
        receipt.stopped_turn = Some((target.transcript.clone(), target.agent.turn_seq));
        save(&extra_path, &receipt)?;
        extra_alert(target, &mut receipt, match cause { Reason::Attention => "non-retryable or unknown failure", Reason::Quota => "quota recovery exhausted four attempts", _ => "transport recovery exhausted three attempts" })?;
        return Ok(true);
    }
    let mut restart = None;
    if cause == Reason::Quota && target.pool {
        let step = pool_step(target, &mut receipt, &extra_path, failure_at, attempts, now)?;
        if receipt.quota_alert_at.is_some_and(|deadline| now >= deadline) {
            let why = quota_alert_reason(&receipt);
            extra_alert(target, &mut receipt, why)?;
        }
        match step {
            PoolStep::Wait => return Ok(true),
            PoolStep::Notice => {}
            PoolStep::Restart { canary } => restart = Some(canary),
        }
    } else if cause == Reason::Quota {
        if receipt.quota_alert_at.is_some_and(|deadline| now >= deadline) {
            extra_alert(target, &mut receipt, "quota or account pool remains unavailable")?;
        }
        // A scoped proof can resume immediately. Otherwise the reconciliation
        // itself is the bounded readiness probe, subject to all admission gates.
        if !scoped_quota_ready(target, failure_at, now)
            && now < quota_retry_due(&target.uid, failure_at, target.agent.detail.resumes_at, attempts) { return Ok(true); }
    } else {
        let jitter = target.uid.bytes().fold(attempts as u64, |h,b| h.wrapping_mul(31).wrapping_add(b as u64)) % 6;
        let delay = [20.0, 180.0, 600.0][attempts.min(2) as usize] + jitter as f64;
        if now < failure_at + delay { return Ok(true); }
    }
    let (events, _) = crate::notifications::snapshot_strict(&target.messaging_root, &target.uid)?;
    if events.iter().any(|event| {
        let status = event["status"].as_str();
        let at = event["updated_at"].as_f64().or_else(|| event["created_at"].as_f64()).unwrap_or(f64::INFINITY);
        matches!(status, Some("submitting" | "uncertain")) || (status == Some("submitted") && at >= failure_at)
    }) {
        receipt.phase = "stopped".into(); receipt.stopped_at = Some(now);
        receipt.stopped_turn = Some((target.transcript.clone(), target.agent.turn_seq));
        save(&extra_path, &receipt)?;
        extra_alert(target, &mut receipt, "an automatic notification has an uncertain delivery")?;
        return Ok(true);
    }
    if crate::claude_recovery::has_pending_input(&target.uid) { return Ok(true); }
    let uncertain = crate::control::input_receipt::uncertain(&target.messaging_root, &target.uid);
    if uncertain.get("error").is_some() || uncertain["truncated"] != false
        || uncertain["items"].as_array().is_none_or(|items| !items.is_empty()) {
        receipt.phase = "stopped".into(); receipt.stopped_at = Some(now);
        receipt.stopped_turn = Some((target.transcript.clone(), target.agent.turn_seq));
        save(&extra_path, &receipt)?;
        extra_alert(target, &mut receipt, "an input receipt is uncertain")?;
        return Ok(true);
    }
    if let Some(canary) = restart {
        return queue_restart(target, &mut receipt, &extra_path, failure_at, canary, now);
    }
    let Some(relay_seq) = target.relay_turn_seq else { return Ok(true); };
    let Some(thread_id) = crate::session::transcript_id_from_path(&target.transcript) else { return Ok(true); };
    let id = format!("codex-reconcile-{}-{}", (failure_at * 1e6) as u64, attempts + 1);
    let marker = format!("[cm-codex-recovery {id}]");
    let text = if receipt.phase == "restarted" {
        format!("{marker} CM restarted this session to recover it from a Codex quota park. Background terminals from before the restart are gone. Reconcile the retained conversation, board, inbox and in-flight work, and verify prior side effects and any work that was in flight before continuing the interrupted request.")
    } else {
        format!("{marker} CM observed a recoverable Codex failure. Reconcile the retained conversation, board, inbox and in-flight work, and verify prior side effects before continuing the interrupted request.")
    };
    let scope = serde_json::json!({"thread_id":thread_id, "relay_turn_seq":relay_seq, "failed_at":failure_at});
    let park = cause == Reason::Quota;
    let lifecycle = crate::claude_recovery::lifecycle_gate(&target.uid);
    let Ok(_lifecycle) = lifecycle.try_write() else { return Ok(true); };
    let eligible = target.state.upgrade().is_some_and(|state| {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        !st.restarting && st.sessions.get(&target.uid).is_some_and(|s| {
            s.pid == target.pid && s.holder_incarnation == target.incarnation
                && s.transcript_path.as_deref() == Some(target.transcript.as_str())
        })
    });
    if !eligible { return Ok(true); }
    let published = target.input.admit_codex_reconcile_notice(target.captured, target.agent.turn_seq,
        Some(failure_at), target.agent.detail.error_kind.as_deref(), &target.agent.background, || {
        if crate::claude_recovery::has_pending_input(&target.uid) { return Ok(false); }
        let unresolved = crate::control::input_receipt::uncertain(&target.messaging_root, &target.uid);
        if unresolved.get("error").is_some() || unresolved["truncated"] != false
            || unresolved["items"].as_array().is_none_or(|items| !items.is_empty()) { return Ok(false); }
        crate::notifications::publish_codex_recovery_if(&target.messaging_root, &target.uid,
            &id, &text, &marker, failure_at, &scope, park, || {
                receipt.phase = "claimed".into(); receipt.claimed_at = now; receipt.attempts = attempts + 1;
                save(&extra_path, &receipt)?; Ok(true)
            }, || target.input.codex_reconcile_boundary_matches(target.agent.turn_seq,
                Some(failure_at), target.agent.detail.error_kind.as_deref(), &target.agent.background))
            .map(|event| event.is_some())
    })?;
    if published { receipt.phase = "resume_queued".into(); save(&extra_path, &receipt)?; }
    Ok(true)
}

fn step_at(mut target: Target, now: f64) -> std::io::Result<()> {
    target.input.set_codex_recovery_pending(None);
    if !target.config.enabled { return Ok(()); }
    if extra_step(&target, now)? {
        if let Some(failure_at) = target.restart.get() {
            // The worker keeps this uid's permit until the restart settles,
            // so no other tick acts on the session meanwhile.
            let uid = target.uid.clone();
            if let Err(e) = std::thread::Builder::new().name(format!("cm-codex-restart-{uid}"))
                .spawn(move || restart_worker(target, failure_at)) {
                eprintln!("cm-daemon: Codex quota restart thread for {uid}: {e}");
            }
        }
        return Ok(());
    }
    // Existing native /fork ownership deliberately excludes workflow and
    // continuous sessions. New non-fork handling can guard them, without
    // changing that established capacity/lost-continuation behavior.
    if target.state.upgrade().is_some_and(|state| {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        st.sessions.get(&target.uid).is_some_and(|s| s.workflow_run_id.is_some() || s.continuous_task_id.is_some())
    }) { return Ok(()); }
    let mut previous = None;
    let mut model_changes = Vec::new();
    let mut capacity_failures = Vec::new();
    if let Some(mut receipt) = load(&target.receipt)? {
        // Convert receipts written by the earlier persistent implementation
        // before waiting out any backoff, so rollback is safe during the wait.
        if receipt.version == 7 {
            receipt.version = 6;
            save(&target.receipt, &receipt)?;
        }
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
                Reason::Quota | Reason::Transport | Reason::Attention => unreachable!("non-fork recovery cannot enter fork phase"),
            };
            let model = if receipt.reason == Reason::Capacity {
                model_notice(&receipt)
            } else { String::new() };
            let body = format!("{marker} CM automatically ran native /fork after {cause} (attempt {}).{model} Your CM identity, task and workspace are unchanged. Reconcile the retained conversation, board, inbox and any in-flight work, then continue the interrupted request. Verify prior side effects before repeating them.", receipt.attempts);
            crate::notifications::publish(&target.messaging_root, &target.uid, &id,
                "codex-recovery", &body, &marker)?;
            receipt.phase = "resume_queued".into();
            save(&target.receipt, &receipt)?;
        }
        let later_stopped_failure = failure_after_stop(&target, &receipt);
        if successful_since(&target.agent, &receipt) || later_stopped_failure {
            // Successful boundaries can pass before a brain deploy or between
            // snapshots. A failure newer than the durable stop is a fresh
            // episode too; an uncertain in-flight write never takes this path.
            if receipt.phase != "rearmed" {
                if let (Some(state), Some(id)) = (target.state.upgrade(), receipt.alert_id.as_deref()) {
                    let st = state.lock().unwrap_or_else(|p| p.into_inner());
                    crate::owner_attention::clear_system(&st, &target.uid, id).map_err(std::io::Error::other)?;
                }
                if let (Some(state), Some(id)) = (target.state.upgrade(), receipt.persistent_alert_id.as_deref()) {
                    let st = state.lock().unwrap_or_else(|p| p.into_inner());
                    crate::owner_attention::clear_system(&st, &target.uid, id).map_err(std::io::Error::other)?;
                }
                receipt.phase = "rearmed".into();
                save(&target.receipt, &receipt)?;
                if later_stopped_failure {
                    eprintln!("cm-daemon: Codex recovery {} rearmed for a failed turn newer than the stopped episode (turn {})", target.uid, target.agent.turn_seq);
                }
            }
        }
        model_changes = receipt.model_changes.clone();
        capacity_failures = receipt.capacity_failures.clone();
        if receipt.phase != "rearmed" {
            if let Err(error) = alert_persistent_capacity(&target, &mut receipt) {
                eprintln!("cm-daemon: Codex recovery {} persistent alert deferred: {error}", target.uid);
            }
            if receipt.phase == "stopped" {
                stop_and_alert(&target, &mut receipt, "recovery stopped")?;
                return Ok(());
            }
            if receipt.phase == "cancelled_input_or_state_changed" {
                let cause = receipt.cancel_cause.unwrap_or(CancelCause::LegacyUnknown).description();
                if receipt.cancel_count >= MAX_CANCELS_PER_FAILURE {
                    let why = format!("cancelled {} times on the same failure; last cancel cause: {cause}", receipt.cancel_count);
                    stop_and_alert(&target, &mut receipt, &why)?;
                    return Ok(());
                }
                if !failed_boundary(&target.agent) { return Ok(()); }
                if !same_failure(&target, &receipt) {
                    stop_and_alert(&target, &mut receipt,
                        &format!("cancelled recovery no longer matches the failed turn; last cancel cause: {cause}"))?;
                    return Ok(());
                }
                let Some(until) = cancel_retry_at(&receipt, &target.config) else {
                    stop_and_alert(&target, &mut receipt, "cancelled recovery has no failed-turn timestamp")?;
                    return Ok(());
                };
                if now < until {
                    if receipt.reason == Reason::Capacity { pending_until(&target, until, receipt.attempts.saturating_add(1)); }
                    return Ok(());
                }
                // The model override can be armed before a later screen/state
                // guard cancels the PTY write. Retire that one-use arm before
                // creating a new request; otherwise every retry is refused as
                // another_override_armed, even after its expiry.
                if receipt.model_phase == "armed" {
                    match control::call(&target.messaging_root, &target.uid, target.pid,
                        &control::request(&target, &receipt, "cancel"))
                    {
                        Ok(None) => {}, // Legacy launcher: same-model fallback.
                        Ok(Some(reply)) if matches!(reply["status"].as_str(), Some("cancelled" | "missing" | "expired")) => {},
                        _ => {
                            stop_and_alert(&target, &mut receipt,
                                &format!("could not retire cancelled model override; last cancel cause: {cause}"))?;
                            return Ok(());
                        },
                    }
                }
                previous = Some(receipt);
            } else {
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
                if receipt.reason == Reason::Capacity && receipt.attempts >= target.config.limit()
                    && !matches!(target.agent.detail.error_kind.as_deref(), Some("serverOverloaded" | "other")) {
                    receipt.error_kind = target.agent.detail.error_kind.clone();
                    stop_and_alert(&target, &mut receipt, "attempt budget exhausted; the session errored again")?;
                    return Ok(());
                }
                previous = Some(receipt);
            }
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
        if let Some((_, capacity)) = scanned.get(&target.uid).filter(|(cached, _)| cached == &key
            && previous.as_ref().is_none_or(|r| r.phase != "cancelled_input_or_state_changed")) {
            if !capacity || !attempt_due(&target.agent, &target.config, attempts, now) {
                if *capacity {
                    if let Some(at) = target.agent.last_turn.ended_at {
                        pending_until(&target, at + retry_delay(&target.config, attempts), attempts.saturating_add(1));
                    }
                }
                return Ok(());
            }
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
    if previous.as_ref().is_some_and(|r| r.reason == Reason::Capacity && attempts >= target.config.limit())
        && cause != Some(Reason::Capacity)
    {
        let mut receipt = previous.unwrap();
        receipt.error_kind = target.agent.detail.error_kind.clone();
        stop_and_alert(&target, &mut receipt, "attempt budget exhausted; the session errored again")?;
        return Ok(());
    }
    if mode.is_none() || !screen.codex_recovery_composer_ready() || cause.is_none()
    {
        // A due cancelled retry must not become permanently hidden behind the
        // screen-refusal cache. This is another provably unwritten cancel;
        // preserve the budget and let the same bounded policy alert the Owner.
        if let Some(mut receipt) = previous.filter(|r| r.phase == "cancelled_input_or_state_changed") {
            receipt.claimed_at = now;
            receipt.cancel_count += 1;
            receipt.cancel_cause = Some(CancelCause::ScreenChanged);
            save_cancel(&target, &mut receipt)?;
            eprintln!("cm-daemon: Codex recovery {}: {} ({} cancels; {} attempts; cancel cause: screen changed)",
                target.uid, receipt.phase, receipt.cancel_count, receipt.attempts);
            return Ok(());
        }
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
        if !attempt_due(&target.agent, &target.config, attempts, now) {
            if let Some(at) = target.agent.last_turn.ended_at {
                pending_until(&target, at + retry_delay(&target.config, attempts), attempts.saturating_add(1));
            }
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
    // A verified same-model fork led to this new failed turn, so the last
    // budget slot must try the eligible lower model even if older failures
    // aged out of the rolling window. Keep that decision across safe cancels.
    let earlier_episode_fork_failed = previous.as_ref().is_some_and(|r|
        r.reason == Reason::Capacity && r.current_model == target.model
            && ((matches!(r.phase.as_str(), "forked" | "resume_queued")
                && r.target_transcript.as_deref() == Some(target.transcript.as_str())
                && (r.requested_model.is_none() || r.model_phase == "downgrade_unavailable"))
                || r.capacity_failures.iter().any(|failure| failure.same_model_fork_verified
                    && failure.target_transcript.as_deref() == Some(target.transcript.as_str()))
                || (same_failure(&target, r) && r.capacity_final_attempt_downgrade)));
    let capacity_final_attempt_downgrade = candidate.is_some()
        && attempts > 0 && attempts.saturating_add(1) == target.config.limit() && earlier_episode_fork_failed;
    let requested_model = candidate.clone().filter(|_| capacity_final_attempt_downgrade
        || capacity_window_counted_failures.len() >= CAPACITY_FAILURES_FOR_DOWNGRADE);
    let model_phase = if cause != Reason::Capacity { "not_capacity" } else if requested_model.is_some() { "claimed" } else if target.owner_locked { "owner_locked" }
        else if current_cause != Reason::Capacity { "not_capacity_failure" }
        else if target.model.as_deref().is_none_or(|m| crate::models::capacity_tier(m).is_none())
            || target.starting_model.as_deref().is_none_or(|m| crate::models::capacity_tier(m).is_none()) { "unknown_model" }
        else if candidate.is_some() { "same_model_window" }
        else { "unchanged_floor" };
    let cancelled = previous.as_ref().filter(|r| same_failure(&target, r));
    let mut receipt = Receipt { version: 6, source_transcript: target.transcript.clone(),
        claimed_at: now, phase: "claimed".into(), target_transcript: None,
        attempts: attempts.saturating_add(1), reason: cause, error_kind: target.agent.detail.error_kind.clone(),
        persistent_attempts: None,
        cancel_count:cancelled.map_or(0, |r| r.cancel_count),
        cancel_cause:cancelled.and_then(|r| r.cancel_cause),
        failure_at: target.agent.last_turn.ended_at, alert_reason: None, alert_id: None, quota_alert_at: None,
        persistent_alert_id: previous.as_ref().and_then(|r| r.persistent_alert_id.clone()),
        stopped_at: None, stopped_turn: None,
        model_request_id:requested_model.as_ref().map(|_|format!("capacity-{}-{}",target.uid,(now*1e6) as u64)),
        requested_model, model_phase:model_phase.into(), current_model:target.model.clone(),
        starting_model:target.starting_model.clone(), prior_model_source:target.model_source.clone(),
        model_changes, turn_seq:target.agent.turn_seq, relay_turn_seq:target.relay_turn_seq,
        refusal_reason:None, observed_relay_turn_seq:None,
        capacity_failures, capacity_window_counted_failures, capacity_window_reset:false,
        capacity_final_attempt_downgrade, pool_room_at:None, restart_at:None, restart_pid:None, restarts:0 };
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
                &uid, target.agent.last_turn.ended_at.unwrap_or(0.0))? else {
                    return Ok(ForkWriteOutcome::Cancelled(CancelCause::NativeNotificationInFlight));
                };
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
            Ok(ForkWriteOutcome::Submitted) => "submitted",
            Ok(ForkWriteOutcome::Cancelled(cause)) => {
                receipt.attempts -= 1;
                receipt.cancel_count += 1;
                receipt.cancel_cause = Some(cause);
                "cancelled_input_or_state_changed"
            },
            Err(_) => "write_failed_or_uncertain",
        }.into();
        let saved = if receipt.phase == "cancelled_input_or_state_changed" {
            save_cancel(&target, &mut receipt)
        } else { save(&path, &receipt) };
        if let Err(e) = saved {
            eprintln!("cm-daemon: Codex recovery receipt update failed for {uid}: {e}");
        } else if let Err(error) = alert_persistent_capacity(&target, &mut receipt) {
            // Keep recovery running; a later tick can retry the Owner alert.
            eprintln!("cm-daemon: Codex recovery {uid} persistent alert deferred: {error}");
        }
        if let Ok(ForkWriteOutcome::Cancelled(cause)) = result {
            eprintln!("cm-daemon: Codex recovery {uid}: {} ({} cancels; {} attempts; cancel cause: {})",
                receipt.phase, receipt.cancel_count, receipt.attempts, cause.description());
        } else {
            eprintln!("cm-daemon: Codex recovery {uid}: {} (attempt {}; this command will not be replayed)", receipt.phase, receipt.attempts);
        }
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
    fn quota_park_persists_without_fabricating_readiness() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = fixture(d.path());
        target.agent.detail.error_kind = Some("usageLimitExceeded".into());
        let failed_at = target.agent.last_turn.ended_at.unwrap();
        for delay in [1.0, 61.0, 121.0, 181.0] {
            assert!(extra_step(&target, failed_at + delay).unwrap());
        }
        let receipt = load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap();
        assert_eq!(receipt.reason, Reason::Quota);
        assert_eq!(receipt.phase, "parked");
        assert_eq!(receipt.attempts, 0);
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn restored_quota_park_retains_failure_identity_after_relay_epoch_change() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path());
        target.transcript = d.path().join("11111111-2222-3333-4444-555555555555.jsonl").to_string_lossy().into_owned();
        target.agent.detail.error_kind = Some("usageLimitExceeded".into());
        target.agent.detail.turn_start_observed = Some(true);
        let at = target.agent.last_turn.ended_at.unwrap();
        let receipt = Receipt { version: 6, source_transcript: target.transcript.clone(), claimed_at: at + 1.0,
            phase: "parked".into(), attempts: 2, reason: Reason::Quota, failure_at: Some(at),
            turn_seq: target.agent.turn_seq, relay_turn_seq: target.relay_turn_seq, ..Default::default() };
        target.agent.turn_seq += 1; // The daemon counted the restored relay start in a new epoch.
        let dir = crate::notifications::directory(&target.messaging_root, &target.uid);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("codex-park");
        let mut park = json!({"thread_id":"11111111-2222-3333-4444-555555555555", "turn_id":"turn",
            "turn_start_observed":true, "failed_at":at, "relay_turn_seq":target.relay_turn_seq});
        std::fs::write(&path, park.to_string()).unwrap();
        assert!(!same_failure(&target, &receipt));
        assert!(same_extra_failure(&target, &receipt));
        park["failed_at"] = json!(at + 1.0);
        std::fs::write(&path, park.to_string()).unwrap();
        assert!(!same_extra_failure(&target, &receipt));
        park["failed_at"] = json!(at);
        park["turn_start_observed"] = json!(false);
        std::fs::write(&path, park.to_string()).unwrap();
        assert!(!same_extra_failure(&target, &receipt));
    }

    #[test]
    fn unmatched_failure_never_enters_new_recovery_path() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = fixture(d.path());
        for kind in ["usageLimitExceeded", "accounts_unavailable", "transient_transport"] {
            target.agent.detail.error_kind = Some(kind.into());
            target.agent.detail.turn_start_observed = Some(false);
            assert!(failed_boundary(&target.agent));
            assert_eq!(extra_reason(&target), None);
            assert!(!extra_step(&target, target.agent.last_turn.ended_at.unwrap() + 1000.0).unwrap());
            assert!(!extra_receipt_path(&target.receipt, &target.uid).unwrap().exists());
        }
        assert!(writes.lock().unwrap().is_empty());
        target.agent.detail.error_kind = Some("serverOverloaded".into());
        assert_eq!(reason(&target.agent, ""), Some(Reason::Capacity));
        target.agent.detail.error_kind = Some("previous_response_not_found".into());
        assert_eq!(reason(&target.agent, ""), Some(Reason::LostContinuation));
        target.agent.detail.turn_start_observed = Some(true);
        target.agent.detail.error_kind = Some("transient_transport".into());
        assert_eq!(extra_reason(&target), Some(Reason::Transport));
    }

    #[test]
    fn reconcile_admission_requires_observed_start_at_the_final_boundary() {
        let d = tempfile::tempdir().unwrap();
        let (target, _) = fixture(d.path());
        let cell = target.input.test_agent_state();
        cell.lock().unwrap().inputs.relay.as_mut().unwrap().turn_start_observed = Some(true);
        assert!(target.input.codex_reconcile_boundary_matches(target.agent.turn_seq,
            target.agent.last_turn.ended_at, target.agent.detail.error_kind.as_deref(), &target.agent.background));
        cell.lock().unwrap().inputs.relay.as_mut().unwrap().turn_start_observed = Some(false);
        assert!(!target.input.codex_reconcile_boundary_matches(target.agent.turn_seq,
            target.agent.last_turn.ended_at, target.agent.detail.error_kind.as_deref(), &target.agent.background));
    }

    #[test]
    fn successful_operator_turn_rearms_a_cleared_quota_park() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path());
        target.agent.detail.error_kind = Some("usageLimitExceeded".into());
        let failed_at = target.agent.last_turn.ended_at.unwrap();
        assert!(extra_step(&target, failed_at + 1.0).unwrap());
        target.agent.state = State::Idle;
        target.agent.turn_seq += 1;
        target.agent.last_turn.status = Some(TurnStatus::Completed);
        target.agent.last_turn.ended_at = Some(failed_at + 2.0);
        assert!(extra_step(&target, failed_at + 3.0).unwrap());
        let receipt = load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap();
        assert_eq!(receipt.phase, "rearmed");
    }

    #[test]
    fn quota_fallback_schedule_and_episode_cap() {
        let failure = 1_000.0;
        assert_eq!(quota_retry_due("quota", failure, None, 0), failure + 900.0);
        let next = quota_retry_due("quota", failure, None, 1);
        assert!((failure + 1800.0..=failure + 2040.0).contains(&next));
        for reset in [failure - 100.0, failure + 1000.0] {
            let due = quota_retry_due("quota", failure, Some(reset), 2);
            assert!((reset.max(failure) + 60.0..=reset.max(failure) + 300.0).contains(&due));
        }
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path());
        target.agent.turn_seq = 1;
        target.agent.detail.error_kind = Some("usageLimitExceeded".into());
        let at = target.agent.last_turn.ended_at.unwrap();
        let path = extra_receipt_path(&target.receipt, &target.uid).unwrap();
        let prior = Receipt { version: 7, source_transcript: target.transcript.clone(), claimed_at: at - 10.0,
            phase: "resume_queued".into(), attempts: 4, reason: Reason::Quota,
            failure_at: Some(at - 20.0), turn_seq: target.agent.turn_seq - 1, ..Default::default() };
        save(&path, &prior).unwrap();
        assert!(extra_step(&target, at + 1.0).unwrap());
        let stopped = load(&path).unwrap().unwrap();
        assert_eq!(stopped.attempts, 4);
        assert_eq!(stopped.phase, "stopped");
        assert_eq!(stopped.version, 7);
        assert!(stopped.alert_reason.is_some());
    }

    #[test]
    fn quota_new_failure_preserves_attempts_and_earliest_reset_alert() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path());
        target.agent.turn_seq = 1;
        target.agent.detail.error_kind = Some("accounts_unavailable".into());
        let at = target.agent.last_turn.ended_at.unwrap();
        target.agent.detail.resumes_at = Some(at + 600.0);
        let path = extra_receipt_path(&target.receipt, &target.uid).unwrap();
        let prior = Receipt { version: 6, source_transcript: target.transcript.clone(), claimed_at: at - 10.0,
            phase: "resume_queued".into(), attempts: 2, reason: Reason::Quota,
            failure_at: Some(at - 20.0), turn_seq: target.agent.turn_seq - 1,
            quota_alert_at: Some(at + 100.0), ..Default::default() };
        save(&path, &prior).unwrap();
        assert!(extra_step(&target, at + 1.0).unwrap());
        let parked = load(&path).unwrap().unwrap();
        assert_eq!(parked.attempts, 2);
        assert_eq!(parked.phase, "parked");
        assert_eq!(parked.quota_alert_at, Some(at + 100.0));
        assert!(extra_step(&target, at + 101.0).unwrap());
        assert!(load(&path).unwrap().unwrap().alert_reason.is_some());
    }

    #[test]
    fn quota_alert_deadline_is_checked_while_reconciliation_is_queued() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path());
        target.agent.detail.error_kind = Some("usageLimitExceeded".into());
        let at = target.agent.last_turn.ended_at.unwrap();
        let path = extra_receipt_path(&target.receipt, &target.uid).unwrap();
        let prior = Receipt { version: 6, source_transcript: target.transcript.clone(), claimed_at: at + 900.0,
            phase: "resume_queued".into(), attempts: 1, reason: Reason::Quota,
            failure_at: Some(at), turn_seq: target.agent.turn_seq,
            quota_alert_at: Some(at + 910.0), ..Default::default() };
        save(&path, &prior).unwrap();
        assert!(extra_step(&target, at + 911.0).unwrap());
        let queued = load(&path).unwrap().unwrap();
        assert_eq!(queued.phase, "resume_queued");
        assert!(queued.alert_reason.is_some());
    }

    #[test]
    fn pending_reconciliation_remains_admissible_while_receipts_are_scanned() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path());
        target.agent.detail.error_kind = Some("usageLimitExceeded".into());
        let at = target.agent.last_turn.ended_at.unwrap();
        let path = extra_receipt_path(&target.receipt, &target.uid).unwrap();
        let r = Receipt { version: 6, source_transcript: target.transcript.clone(), claimed_at: at + 1.0,
            phase: "resume_queued".into(), attempts: 1, reason: Reason::Quota,
            failure_at: Some(at), turn_seq: target.agent.turn_seq, relay_turn_seq: target.relay_turn_seq, ..Default::default() };
        save(&path, &r).unwrap();
        let id = format!("codex-reconcile-{}-1", (at * 1e6) as u64);
        crate::notifications::publish(&target.messaging_root, &target.uid, &id,
            "codex-reconcile", "[m] continue", "[m]").unwrap();
        assert!(extra_step(&target, at + 62.0).unwrap());
        let pending = load(&path).unwrap().unwrap();
        assert_eq!(pending.phase, "resume_queued");
        assert!(pending.alert_reason.is_some());
        assert_eq!(crate::notifications::get(&target.messaging_root, &target.uid, &id).unwrap().unwrap()["status"], "pending");
    }

    #[test]
    fn quota_does_not_resume_from_an_unscoped_pool_probe() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = fixture(d.path());
        target.uid = "quota-unscoped-probe".into();
        target.agent.detail.error_kind = Some("usageLimitExceeded".into());
        target.model = Some("model-a".into());
        let failure = target.agent.last_turn.ended_at.unwrap();
        std::fs::write(d.path().join("codex-probe-config.json"), json!({"requested_model":"model-a"}).to_string()).unwrap();
        std::fs::write(d.path().join("codex-probe-state.json"), json!({"status":"OK"}).to_string()).unwrap();
        assert!(extra_step(&target, failure + 1200.0).unwrap());
        let receipt = load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap();
        assert_eq!(receipt.phase, "parked");
        assert_eq!(receipt.attempts, 0);
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn extra_receipt_does_not_replace_existing_capacity_history() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path());
        let previous = capacity_receipt("rearmed", 2, 100.0);
        save(&target.receipt, &previous).unwrap();
        let before = std::fs::read(&target.receipt).unwrap();
        target.agent.detail.error_kind = Some("usageLimitExceeded".into());
        let at = target.agent.last_turn.ended_at.unwrap();
        assert!(extra_step(&target, at + 1.0).unwrap());
        assert_eq!(std::fs::read(&target.receipt).unwrap(), before);
        assert_eq!(load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap().reason, Reason::Quota);
    }

    #[test]
    fn quota_after_stopped_lost_continuation_uses_a_new_extra_episode() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path());
        let at = target.agent.last_turn.ended_at.unwrap();
        let legacy = Receipt { version:6, source_transcript:"previous-thread.jsonl".into(),
            claimed_at:at - 10.0, phase:"stopped".into(), attempts:1,
            reason:Reason::LostContinuation, failure_at:Some(at - 10.0),
            stopped_at:Some(at - 1.0), turn_seq:target.agent.turn_seq.saturating_sub(1),
            ..Default::default() };
        save(&target.receipt, &legacy).unwrap();
        let before = std::fs::read(&target.receipt).unwrap();
        target.agent.detail.error_kind = Some("usageLimitExceeded".into());
        assert!(extra_step(&target, at + 1.0).unwrap());
        assert_eq!(std::fs::read(&target.receipt).unwrap(), before);
        assert_eq!(load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap().reason, Reason::Quota);
    }

    #[test]
    fn quota_after_completed_capacity_fork_gets_its_own_park() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path());
        let at = target.agent.last_turn.ended_at.unwrap();
        let mut legacy = capacity_receipt("resume_queued", 1, at - 20.0);
        legacy.source_transcript = target.transcript.clone();
        legacy.turn_seq = target.agent.turn_seq.saturating_sub(1);
        save(&target.receipt, &legacy).unwrap();
        let before = std::fs::read(&target.receipt).unwrap();
        target.agent.detail.error_kind = Some("usageLimitExceeded".into());
        assert!(extra_step(&target, at + 1.0).unwrap());
        assert_eq!(std::fs::read(&target.receipt).unwrap(), before);
        let parked = load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap();
        assert_eq!(parked.reason, Reason::Quota);
        assert_eq!(parked.phase, "parked");
    }

    #[test]
    fn unknown_and_policy_failures_stop_without_a_retry() {
        for kind in ["cyber_policy", "unauthorized", "unknown", "parallel_tool_calls"] {
            let d = tempfile::tempdir().unwrap();
            let (mut target, writes) = fixture(d.path());
            target.agent.detail.error_kind = Some(kind.into());
            let failed_at = target.agent.last_turn.ended_at.unwrap();
            assert!(extra_step(&target, failed_at + 1.0).unwrap());
            let receipt = load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap();
            assert_eq!(receipt.reason, Reason::Attention);
            assert_eq!(receipt.phase, "stopped");
            assert_eq!(receipt.attempts, 0);
            assert!(writes.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn transient_failure_waits_and_three_attempts_stop() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = fixture(d.path());
        target.agent.detail.error_kind = Some("transient_transport".into());
        target.config.backoff_secs = [20, 180, 600];
        let failed_at = target.agent.last_turn.ended_at.unwrap();
        assert!(extra_step(&target, failed_at + 1.0).unwrap());
        let mut r = load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap();
        assert_eq!(r.phase, "waiting");
        assert_eq!(r.attempts, 0);
        r.attempts = 3; r.phase = "resume_queued".into();
        r.claimed_at = failed_at + 1.0; save(&extra_receipt_path(&target.receipt, &target.uid).unwrap(), &r).unwrap();
        target.agent.turn_seq += 1;
        target.agent.last_turn.ended_at = Some(failed_at + 3.0);
        assert!(extra_step(&target, failed_at + 4.0).unwrap());
        let stopped = load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap();
        assert_eq!(stopped.phase, "stopped");
        assert_eq!(stopped.attempts, 3);
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn uncertain_input_and_uncertain_recovery_are_never_replayed() {
        use sha2::{Digest, Sha256};
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = fixture(d.path());
        target.agent.detail.error_kind = Some("transient_transport".into());
        let uid_dir = format!("{:x}", Sha256::digest(target.uid.as_bytes()));
        let path = d.path().join("input-deliveries").join(uid_dir).join("unresolved");
        std::fs::create_dir_all(&path).unwrap();
        let id = "0-00000000-0000-4000-8000-000000000001";
        std::fs::write(path.join(format!("{id}.json")), json!({"id":id,"session_uid":target.uid,"status":"uncertain"}).to_string()).unwrap();
        let failed_at = target.agent.last_turn.ended_at.unwrap();
        assert!(extra_step(&target, failed_at + 100.0).unwrap());
        let mut r = load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap();
        assert_eq!(r.phase, "stopped");
        assert_eq!(r.attempts, 0);
        r.phase = "claimed".into(); r.attempts = 1; r.claimed_at = failed_at + 100.0; r.stopped_at = None;
        save(&extra_receipt_path(&target.receipt, &target.uid).unwrap(), &r).unwrap();
        assert!(extra_step(&target, failed_at + 131.0).unwrap());
        let stopped = load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap();
        assert_eq!(stopped.phase, "stopped");
        assert_eq!(stopped.attempts, 1);
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn reconcile_input_fence_is_durable_and_fails_closed() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().join("sessions.json");
        let path = extra_receipt_path(&base, "test-fence").unwrap();
        assert!(!reconcile_input_busy(&base, "test-fence"));
        let mut r = Receipt { version: 6, source_transcript: "thread".into(), claimed_at: 1.0,
            phase: "resume_queued".into(), attempts: 1, reason: Reason::Transport, ..Default::default() };
        save(&path, &r).unwrap();
        assert!(reconcile_input_busy(&base, "test-fence"));
        r.reason = Reason::Capacity;
        save(&path, &r).unwrap();
        assert!(!reconcile_input_busy(&base, "test-fence"));
        std::fs::write(&path, "broken").unwrap();
        assert!(reconcile_input_busy(&base, "test-fence"));
    }

    #[test]
    fn stopped_extra_rearms_only_for_a_strictly_newer_failure() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, _) = fixture(d.path());
        target.agent.detail.error_kind = Some("cyber_policy".into());
        let failed_at = target.agent.last_turn.ended_at.unwrap();
        assert!(extra_step(&target, failed_at + 1.0).unwrap());
        assert!(extra_step(&target, failed_at + 50.0).unwrap());
        assert_eq!(load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap().reason, Reason::Attention);
        target.agent.turn_seq += 1;
        target.agent.last_turn.ended_at = Some(failed_at + 51.0);
        target.agent.detail.error_kind = Some("transient_transport".into());
        assert!(extra_step(&target, failed_at + 52.0).unwrap());
        assert_eq!(load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap().reason, Reason::Transport);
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

    // ---- Pooled quota parks: restart in place once the pool has room ----

    const THREAD: &str = "11111111-2222-3333-4444-555555555555";

    /// A Codex session parked on a quota failure at `failure`, on a pool host:
    /// relay, daemon and receipt all agree on the failed boundary.
    fn quota_target(dir: &Path, uid: &str, failure: f64) -> Target {
        let (mut target, _) = fixture(dir);
        let now = crate::agent_state::unix_now();
        let cell = target.input.test_agent_state();
        cell.lock().unwrap().inputs.relay = Some(serde_json::from_value(json!({
            "backend_connected":true,"foreground":"idle","observed_at":now,
            "turn_seq":1,"turn_started_at":failure - 10.0,"turn_start_observed":true,
            "last_turn":{"ended_at":failure,"status":"failed"},
            "error_kind":"usageLimitExceeded","background":{"complete":true}
        })).unwrap());
        target.agent = cell.lock().unwrap().recompute(now);
        target.uid = uid.into();
        target.receipt = dir.join(format!("receipt-{uid}.json"));
        target.transcript = dir.join(format!("{THREAD}.jsonl")).to_string_lossy().into_owned();
        target.pool = true;
        target.park_active = true;
        assert!(quota_boundary(&target));
        assert_eq!(target.agent.last_turn.ended_at, Some(failure));
        target
    }

    fn extra(target: &Target) -> Receipt {
        load(&extra_receipt_path(&target.receipt, &target.uid).unwrap()).unwrap().unwrap()
    }

    fn write_park(target: &Target, failure: f64) {
        let dir = crate::notifications::directory(&target.messaging_root, &target.uid);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("codex-park"), json!({"thread_id":THREAD, "turn_id":"turn",
            "reason":"usageLimitExceeded", "turn_start_observed":true, "failed_at":failure,
            "relay_turn_seq":target.relay_turn_seq}).to_string()).unwrap();
        std::fs::write(dir.join("transport.json"), json!({"engine":"codex", "status":"ready",
            "thread_id":THREAD, "updated_at":crate::agent_state::unix_now() - 1.0}).to_string()).unwrap();
    }

    /// A daemon with live `/bin/sleep` stand-ins for Codex sessions.
    struct Host { state: Arc<Mutex<DaemonState>> }
    impl Host {
        fn new() -> Self { Host { state: Arc::new(Mutex::new(DaemonState::new())) } }
        /// (Re)start `target`'s session as a new process and bind the target
        /// to it; `started_at` stands in for the process's start time.
        fn attach(&self, target: &mut Target, started_at: f64) {
            let (pid, incarnation) = respawn(&self.state, target);
            target.pid = pid;
            target.incarnation = incarnation;
            target.started_at = Some(started_at);
            target.state = Arc::downgrade(&self.state);
        }
        fn pid(&self, uid: &str) -> Option<libc::pid_t> {
            self.state.lock().unwrap().sessions.get(uid).map(|s| s.pid)
        }
    }
    impl Drop for Host {
        fn drop(&mut self) {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            for session in st.sessions.values_mut() { let _ = session.kill(); }
        }
    }

    fn respawn(state: &Arc<Mutex<DaemonState>>, target: &Target) -> (libc::pid_t, Option<u64>) {
        let mut params = crate::session::SpawnParams::new(&target.uid, &target.label, "/bin/sleep");
        params.args = vec!["120".into()];
        params.session_type = "codex".into();
        let mut session = crate::session::DaemonSession::spawn(params).unwrap();
        session.agent_state = target.input.test_agent_state();
        session.transcript_path = Some(target.transcript.clone());
        let ids = (session.pid, session.holder_incarnation);
        if let Some(mut old) = state.lock().unwrap().sessions.insert(target.uid.clone(), session) { let _ = old.kill(); }
        ids
    }

    fn fake_restart(f: impl FnMut(&Target) -> Result<(), String> + 'static) {
        FAKE_RESTART.with(|fake| *fake.borrow_mut() = Some(Box::new(f)));
    }

    #[test]
    fn pool_provider_reads_only_the_top_level_key() {
        let provider = |text: &str| top_level_provider(std::io::Cursor::new(text.to_string()));
        assert_eq!(provider("model = \"x\"\nmodel_provider = \"cm_pool\"\n").as_deref(), Some("cm_pool"));
        assert_eq!(provider("model_provider='openai' # direct\n").as_deref(), Some("openai"));
        assert_eq!(provider("  model_provider = cm_pool # comment\n").as_deref(), Some("cm_pool"));
        assert_eq!(provider("model_providers = {}\n"), None);
        assert_eq!(provider("[model_providers.cm_pool]\nmodel_provider = \"cm_pool\"\n"), None);
        assert_eq!(provider(""), None);
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("config.toml");
        std::fs::write(&path, "model_provider = \"cm_pool\"\n[model_providers.cm_pool]\nbase_url = \"x\"\n").unwrap();
        assert!(pool_provider_at(&path));
        std::fs::write(&path, "model_provider = \"openai\"\n").unwrap();
        assert!(!pool_provider_at(&path), "a changed config is read again");
        assert!(!pool_provider_at(&d.path().join("missing.toml")));
    }

    #[test]
    fn process_start_is_precise_enough_to_order_a_restart_after_its_failure() {
        let before = crate::agent_state::unix_now();
        let mut child = std::process::Command::new("/bin/sleep").arg("5").spawn().unwrap();
        let started = process_started_at(child.id() as libc::pid_t).unwrap();
        let after = crate::agent_state::unix_now();
        let _ = child.kill(); let _ = child.wait();
        assert!(started >= before - 0.05 && started <= after + 0.05, "{before} {started} {after}");
        assert_eq!(process_started_at(0), None);
    }

    #[test]
    fn pool_evidence_finds_other_sessions_successes_and_one_canary() {
        let d = tempfile::tempdir().unwrap();
        let now = crate::agent_state::unix_now();
        let mut targets: Vec<Target> = [("a", 500.0), ("b", 900.0), ("c", 1000.0), ("d", 950.0), ("e", 990.0)]
            .iter().enumerate().map(|(i, (uid, ago))| {
                let mut t = quota_target(d.path(), uid, now - ago);
                t.pid = 1000 + i as libc::pid_t;
                t
            }).collect();
        targets[3].managed = true; // a workflow participant
        targets[4].park_active = false; // a stale park
        let started = |pid: libc::pid_t| Some(if pid == 1002 { now - 100.0 } else { now - 5000.0 });
        let successes = vec![("a".to_string(), now - 50.0), ("b".to_string(), now - 40.0)];
        pool_evidence(&mut targets, &successes, started);
        // c failed longest ago, but its process started after that failure.
        let canaries: Vec<&str> = targets.iter().filter(|t| t.canary).map(|t| t.uid.as_str()).collect();
        assert_eq!(canaries, ["b"]);
        assert_eq!(targets[0].host_success_at, Some(now - 40.0), "a's own success is not evidence for a");
        assert_eq!(targets[1].host_success_at, Some(now - 50.0));
        assert_eq!(targets[2].host_success_at, Some(now - 40.0));
        assert_eq!(targets[2].started_at, Some(now - 100.0));
        assert!(!restart_capable(&targets[3]) && !restart_capable(&targets[4]));
        assert!(restart_capable(&targets[0]));
    }

    #[test]
    fn park_then_room_then_restart_in_place_then_restart_notice() {
        let d = tempfile::tempdir().unwrap();
        let host = Host::new();
        let failure = crate::agent_state::unix_now() - 100.0;
        let mut target = quota_target(d.path(), "pooled", failure);
        host.attach(&mut target, failure - 3600.0);
        let old_pid = target.pid;
        // Parked with the pool dry: nothing happens before the canary is due.
        assert!(extra_step(&target, failure + 10.0).unwrap());
        assert_eq!(extra(&target).phase, "parked");
        assert_eq!(target.restart.get(), None);
        // Another Codex session on this host completed a turn: room.
        target.host_success_at = Some(failure + 20.0);
        assert!(extra_step(&target, failure + 30.0).unwrap());
        let claimed = extra(&target);
        assert_eq!(claimed.phase, "restarting");
        assert_eq!((claimed.restarts, claimed.restart_pid, claimed.restart_at), (1, Some(old_pid), Some(failure + 30.0)));
        assert_eq!(claimed.pool_room_at, Some(failure + 30.0));
        assert_eq!(claimed.quota_alert_at, Some(failure + 30.0 + 1800.0));
        assert_eq!(target.restart.get(), Some(failure));
        // The worker restarts the uid in place (A-R's primitive, faked here).
        let state = Arc::clone(&host.state);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        fake_restart(move |t| { seen.lock().unwrap().push(t.pid); respawn(&state, t); Ok(()) });
        restart_worker(target, failure);
        assert_eq!(*asked.lock().unwrap(), [old_pid]);
        let new_pid = host.pid("pooled").unwrap();
        assert_ne!(new_pid, old_pid);
        // The resumed process restored the same parked boundary; it gets the
        // restart notice at once, fenced to that failure, and is never
        // restarted for it again.
        let mut fresh = quota_target(d.path(), "pooled", failure);
        host.attach(&mut fresh, failure + 31.0);
        fresh.pid = new_pid;
        {
            let st = host.state.lock().unwrap();
            fresh.incarnation = st.sessions["pooled"].holder_incarnation;
        }
        assert_eq!(extra(&fresh).phase, "restarted");
        write_park(&fresh, failure);
        let fresh_pid = host.pid("pooled").unwrap();
        fresh.pid = fresh_pid;
        assert!(extra_step(&fresh, failure + 40.0).unwrap());
        assert_eq!(fresh.restart.get(), None);
        let queued = extra(&fresh);
        assert_eq!(queued.phase, "resume_queued");
        assert_eq!((queued.attempts, queued.restarts), (1, 1));
        let id = format!("codex-reconcile-{}-1", (failure * 1e6) as u64);
        let event = crate::notifications::get(&fresh.messaging_root, "pooled", &id).unwrap().unwrap();
        let text = event["text"].as_str().unwrap();
        assert!(text.contains("CM restarted this session to recover it from a Codex quota park"), "{text}");
        assert!(text.contains("Background terminals from before the restart are gone"), "{text}");
        assert!(text.contains("verify prior side effects and any work that was in flight"), "{text}");
        FAKE_RESTART.with(|fake| *fake.borrow_mut() = None);
    }

    #[test]
    fn a_session_restarted_by_owner_is_never_restarted_again_for_the_same_park() {
        // 12-19: Owner's A-R resumed a parked lead. The new process restored
        // the parked boundary, whose marker may still read active or already
        // read stale. Neither may cause a second restart, however long the
        // pool shows room.
        for park_active in [true, false] {
            let d = tempfile::tempdir().unwrap();
            let host = Host::new();
            let failure = crate::agent_state::unix_now() - 100.0;
            let mut target = quota_target(d.path(), "owner-revived", failure);
            host.attach(&mut target, failure - 3600.0);
            assert!(extra_step(&target, failure + 1.0).unwrap()); // parked by the old process
            let mut revived = quota_target(d.path(), "owner-revived", failure);
            host.attach(&mut revived, failure + 60.0); // Owner's A-R
            revived.park_active = park_active;
            revived.canary = true;
            revived.host_success_at = Some(failure + 30.0);
            for later in [120.0, 900.0, 1800.0, 3600.0, 7200.0, 86400.0] {
                assert!(extra_step(&revived, failure + later).unwrap());
                assert_eq!(revived.restart.get(), None, "park_active={park_active} at +{later}");
                let receipt = extra(&revived);
                assert_ne!(receipt.phase, "restarting");
                assert_eq!(receipt.restarts, 0);
            }
            let mut receipt = extra(&revived);
            for phase in ["parked", "restarted"] {
                receipt.phase = phase.into();
                for later in [120.0, 7200.0] {
                    let step = pool_step(&revived, &mut receipt, &d.path().join("probe.json"), failure, 0, failure + later).unwrap();
                    assert!(!matches!(step, PoolStep::Restart { .. }), "{phase} {step:?}");
                }
            }
        }
    }

    #[test]
    fn a_park_superseded_by_a_completed_turn_releases_automatic_wakes() {
        // After an A-R the marker stays until a later turn completes; the
        // relay deletes it then. When it could not, the daemon does, once the
        // turn is a minute old, and only while the marker is the one it read.
        let d = tempfile::tempdir().unwrap();
        let host = Host::new();
        let failure = crate::agent_state::unix_now() - 1000.0;
        let mut target = quota_target(d.path(), "superseded", failure);
        host.attach(&mut target, failure + 60.0); // Owner's A-R
        host.state.lock().unwrap().messaging_root = target.messaging_root.clone();
        write_park(&target, failure);
        let park_path = crate::notifications::directory(&target.messaging_root, &target.uid).join("codex-park");
        let release = |now: f64| release_superseded_parks(&host.state, now);
        let relay = |started: f64, ended: f64, status: &str| {
            target.input.test_agent_state().lock().unwrap().inputs.relay = Some(serde_json::from_value(json!({
                "backend_connected":true,"foreground":"idle","observed_at":crate::agent_state::unix_now(),
                "turn_seq":2,"turn_started_at":started,"turn_start_observed":true,
                "last_turn":{"ended_at":ended,"status":status},"background":{"complete":true}
            })).unwrap());
        };
        // Still parked (no turn since the failure): never released.
        release(failure + 86400.0);
        assert!(park_path.exists(), "an active park keeps holding wakes");
        // A post-failure turn is running: wait for it to complete.
        relay(failure + 120.0, failure + 120.0, "failed");
        release(failure + 86400.0);
        assert!(park_path.exists());
        relay(failure + 120.0, failure + 180.0, "completed");
        release(failure + 180.0 + PARK_RELEASE_GRACE_SECS - 1.0);
        assert!(park_path.exists(), "the relay gets the first minute");
        host.state.lock().unwrap().restarting = true;
        release(failure + 180.0 + PARK_RELEASE_GRACE_SECS);
        assert!(park_path.exists(), "nothing moves while the daemon restarts");
        host.state.lock().unwrap().restarting = false;
        release(failure + 180.0 + PARK_RELEASE_GRACE_SECS);
        assert!(!park_path.exists(), "a completed post-failure turn releases the park");
        // A marker rewritten after it was read (a new failure) stays.
        write_park(&target, failure);
        let read = crate::notifications::read_codex_park(&target.messaging_root, &target.uid).unwrap().unwrap();
        write_park(&target, failure + 500.0);
        assert!(!crate::notifications::release_codex_park_if(&target.messaging_root, &target.uid, &read).unwrap());
        assert!(park_path.exists());
        // A newer failure than the completed turn is an active park.
        release(failure + 86400.0);
        assert!(park_path.exists(), "a park newer than the completed turn stays");
        // A park left on an older thread: the session completed a turn on
        // its current thread after the failure.
        let dir = crate::notifications::directory(&target.messaging_root, &target.uid);
        std::fs::write(dir.join("codex-park"), json!({"thread_id":"old-thread", "turn_id":"turn",
            "reason":"usageLimitExceeded", "failed_at":failure}).to_string()).unwrap();
        release(failure + 180.0 + PARK_RELEASE_GRACE_SECS);
        assert!(!park_path.exists(), "a park from another thread is released after a completed turn");
        // Other sessions are untouched: a Claude session's queue never is.
        write_park(&target, failure);
        host.state.lock().unwrap().sessions.get_mut(&target.uid).unwrap().session_type = "claude".into();
        release(failure + 86400.0);
        assert!(park_path.exists());
    }

    #[test]
    fn a_dry_pool_restarts_only_the_canary_with_backoff() {
        let d = tempfile::tempdir().unwrap();
        let failure = crate::agent_state::unix_now() - 100.0;
        let mut canary = quota_target(d.path(), "canary", failure);
        canary.started_at = Some(failure - 3600.0);
        canary.canary = true;
        let mut other = quota_target(d.path(), "other", failure);
        other.started_at = Some(failure - 3600.0);
        let path = d.path().join("probe.json");
        let host = host_key(&canary);
        let step = |target: &Target, at: f64| {
            let mut receipt = Receipt { reason: Reason::Quota, phase: "parked".into(), failure_at: Some(failure), ..Default::default() };
            pool_step(target, &mut receipt, &path, failure, 0, failure + at).unwrap()
        };
        assert_eq!(step(&canary, 899.0), PoolStep::Wait);
        assert_eq!(step(&canary, 900.0), PoolStep::Restart { canary: true });
        canary_record(&host, failure + 900.0);
        let mut last = 900.0;
        for gap in [1800.0, 3600.0, 3600.0, 3600.0] {
            assert_eq!(step(&canary, last + gap - 1.0), PoolStep::Wait, "{gap}");
            assert_eq!(step(&canary, last + gap), PoolStep::Restart { canary: true }, "{gap}");
            last += gap;
            canary_record(&host, failure + last);
        }
        for at in [900.0, 3600.0, 86400.0] {
            assert_eq!(step(&other, at), PoolStep::Wait, "only the canary probes a dry pool");
        }
        // Room resets the canary schedule.
        canary.host_success_at = Some(failure + 1.0);
        assert_eq!(step(&canary, last + 10.0), PoolStep::Restart { canary: false });
        canary.host_success_at = None;
        assert_eq!(step(&canary, last + 20.0), PoolStep::Wait);
        assert_eq!(step(&canary, last + 10.0 + 899.0), PoolStep::Wait);
        assert_eq!(step(&canary, last + 10.0 + 900.0), PoolStep::Restart { canary: true });
    }

    #[test]
    fn room_restarts_back_off_and_alert_owner_thirty_minutes_after_room() {
        let d = tempfile::tempdir().unwrap();
        let failure = crate::agent_state::unix_now() - 100.0;
        let mut target = quota_target(d.path(), "backoff", failure);
        target.started_at = Some(failure - 3600.0);
        target.host_success_at = Some(failure + 5.0);
        let path = d.path().join("probe.json");
        let mut receipt = Receipt { reason: Reason::Quota, phase: "parked".into(), failure_at: Some(failure), ..Default::default() };
        assert_eq!(pool_step(&target, &mut receipt, &path, failure, 0, failure + 10.0).unwrap(), PoolStep::Restart { canary: false });
        assert_eq!(receipt.pool_room_at, Some(failure + 10.0));
        assert_eq!(receipt.quota_alert_at, Some(failure + 1810.0));
        let mut at = failure + 10.0;
        for (restarts, gap) in [(1, 900.0), (2, 1800.0), (3, 3600.0), (4, 3600.0)] {
            receipt.restarts = restarts; receipt.restart_at = Some(at);
            assert_eq!(pool_step(&target, &mut receipt, &path, failure, 0, at + gap - 1.0).unwrap(), PoolStep::Wait);
            assert_eq!(pool_step(&target, &mut receipt, &path, failure, 0, at + gap).unwrap(), PoolStep::Restart { canary: false });
            at += gap;
        }
        assert_eq!(receipt.pool_room_at, Some(failure + 10.0), "first room is kept");
        // Through extra_step: no live session, so no restart, and the alert
        // fires 30 minutes after room was first seen.
        assert!(extra_step(&target, failure + 10.0).unwrap());
        assert_eq!(extra(&target).quota_alert_at, Some(failure + 1810.0));
        assert!(extra_step(&target, failure + 1809.0).unwrap());
        assert_eq!(extra(&target).alert_reason, None);
        assert!(extra_step(&target, failure + 1810.0).unwrap());
        let alerted = extra(&target);
        assert!(alerted.alert_reason.as_deref().is_some_and(|r| r.contains("30 minutes after the account pool had room")), "{:?}", alerted.alert_reason);
        assert_eq!(alerted.restarts, 0);
        // An earlier provider reset deadline still wins.
        let mut early = Receipt { reason: Reason::Quota, phase: "parked".into(), quota_alert_at: Some(failure + 600.0), ..Default::default() };
        pool_step(&target, &mut early, &path, failure, 0, failure + 10.0).unwrap();
        assert_eq!(early.quota_alert_at, Some(failure + 600.0));
    }

    #[test]
    fn restarts_are_staggered_to_two_per_minute_per_host() {
        let d = tempfile::tempdir().unwrap();
        let host = Host::new();
        let failure = crate::agent_state::unix_now() - 100.0;
        let targets: Vec<Target> = ["s1", "s2", "s3"].iter().map(|uid| {
            let mut t = quota_target(d.path(), uid, failure);
            host.attach(&mut t, failure - 3600.0);
            t.host_success_at = Some(failure + 1.0);
            t
        }).collect();
        let now = failure + 10.0;
        for t in &targets { assert!(extra_step(t, now).unwrap()); }
        let phases: Vec<String> = targets.iter().map(|t| extra(t).phase).collect();
        assert_eq!(phases, ["restarting", "restarting", "parked"]);
        assert_eq!(targets[2].restart.get(), None);
        assert!(extra_step(&targets[2], now + 59.0).unwrap());
        assert_eq!(extra(&targets[2]).phase, "parked");
        assert!(extra_step(&targets[2], now + 60.0).unwrap());
        assert_eq!(extra(&targets[2]).phase, "restarting");
        // Another host has its own budget.
        let e = tempfile::tempdir().unwrap();
        assert!(stagger_admit(e.path(), now) && stagger_admit(e.path(), now) && !stagger_admit(e.path(), now + 1.0));
    }

    #[test]
    fn every_existing_fence_blocks_a_restart() {
        type Setup = fn(&Host, &mut Target) -> Option<crate::claude_recovery::PendingInput>;
        let cases: [(&str, Setup); 8] = [
            ("pending input", |_, t| Some(crate::claude_recovery::reserve_pending_input(&t.uid).unwrap())),
            ("uncertain input receipt", |_, t| {
                let mut r = crate::control::input_receipt::create(&t.messaging_root, &t.uid,
                    &crate::control::input_receipt::allocate_id(), None, t.pid as i64, None).unwrap();
                crate::control::input_receipt::update(&t.messaging_root, &t.uid, &mut r, "uncertain").unwrap();
                None
            }),
            ("workflow participant", |h, t| {
                t.managed = true;
                h.state.lock().unwrap().sessions.get_mut(&t.uid).unwrap().workflow_run_id = Some("run".into());
                None
            }),
            ("continuous session", |h, t| {
                h.state.lock().unwrap().sessions.get_mut(&t.uid).unwrap().continuous_task_id = Some("ct".into());
                None
            }),
            ("recent terminal input", |h, t| {
                let st = h.state.lock().unwrap();
                *st.sessions[&t.uid].last_input_at.lock().unwrap() = Some(Instant::now());
                None
            }),
            ("draining", |h, _| { h.state.lock().unwrap().draining = true; None }),
            ("daemon restarting", |h, _| { h.state.lock().unwrap().restarting = true; None }),
            ("another process", |_, t| { t.pid += 1; None }),
        ];
        for (name, setup) in cases {
            let d = tempfile::tempdir().unwrap();
            let host = Host::new();
            let failure = crate::agent_state::unix_now() - 100.0;
            let mut target = quota_target(d.path(), "fenced", failure);
            host.attach(&mut target, failure - 3600.0);
            target.host_success_at = Some(failure + 1.0);
            let _held = setup(&host, &mut target);
            assert!(extra_step(&target, failure + 10.0).unwrap(), "{name}");
            assert_eq!(target.restart.get(), None, "{name}");
            let receipt = extra(&target);
            assert_ne!(receipt.phase, "restarting", "{name}");
            assert_eq!(receipt.restarts, 0, "{name}");
            let mut st = host.state.lock().unwrap();
            st.draining = false; st.restarting = false;
        }
    }

    #[test]
    fn the_direct_openai_provider_keeps_the_old_schedule() {
        let d = tempfile::tempdir().unwrap();
        let host = Host::new();
        let failure = crate::agent_state::unix_now() - 100.0;
        let mut target = quota_target(d.path(), "direct", failure);
        host.attach(&mut target, failure - 3600.0);
        target.pool = false;
        target.canary = true;
        target.host_success_at = Some(failure + 1.0);
        for later in [10.0, 900.0, 3600.0] {
            assert!(extra_step(&target, failure + later).unwrap());
            assert_eq!(target.restart.get(), None);
            let receipt = extra(&target);
            assert_eq!(receipt.phase, "parked");
            assert_eq!((receipt.restarts, receipt.pool_room_at), (0, None));
        }
    }

    #[test]
    fn a_restart_cut_off_by_a_brain_restart_settles_on_the_next_tick() {
        for (restart_pid_is_current, expected) in [(true, "parked"), (false, "restarted")] {
            let d = tempfile::tempdir().unwrap();
            let failure = crate::agent_state::unix_now() - 100.0;
            let mut target = quota_target(d.path(), "cut-off", failure);
            target.pid = 4242;
            target.started_at = Some(if restart_pid_is_current { failure - 3600.0 } else { failure + 60.0 });
            let receipt = Receipt { version: 6, source_transcript: target.transcript.clone(), claimed_at: failure + 1.0,
                phase: "restarting".into(), reason: Reason::Quota, failure_at: Some(failure),
                turn_seq: target.agent.turn_seq, relay_turn_seq: target.relay_turn_seq,
                restart_at: Some(failure + 30.0), restart_pid: Some(if restart_pid_is_current { 4242 } else { 4241 }),
                restarts: 1, ..Default::default() };
            save(&extra_receipt_path(&target.receipt, &target.uid).unwrap(), &receipt).unwrap();
            assert!(extra_step(&target, failure + 40.0).unwrap());
            assert_eq!(extra(&target).phase, expected);
            assert_eq!(target.restart.get(), None);
        }
    }

    #[test]
    fn a_restarted_session_that_never_shows_its_park_again_alerts_or_rearms() {
        let d = tempfile::tempdir().unwrap();
        let failure = crate::agent_state::unix_now() - 1000.0;
        let mut target = quota_target(d.path(), "no-boundary", failure);
        let restart_at = failure + 30.0;
        save(&extra_receipt_path(&target.receipt, &target.uid).unwrap(), &Receipt { version: 6,
            source_transcript: target.transcript.clone(), claimed_at: failure + 1.0, phase: "restarted".into(),
            reason: Reason::Quota, failure_at: Some(failure), turn_seq: target.agent.turn_seq,
            restart_at: Some(restart_at), restart_pid: Some(1), restarts: 1, ..Default::default() }).unwrap();
        target.agent.state = State::Idle;
        target.agent.last_turn.status = Some(TurnStatus::Completed);
        target.agent.last_turn.ended_at = Some(failure);
        assert!(extra_step(&target, restart_at + 299.0).unwrap());
        assert_eq!(extra(&target).alert_reason, None);
        assert!(extra_step(&target, restart_at + 300.0).unwrap());
        assert!(extra(&target).alert_reason.as_deref().is_some_and(|r| r.contains("could not deliver the reconcile notice")));
        target.agent.last_turn.ended_at = Some(restart_at + 400.0);
        assert!(extra_step(&target, restart_at + 401.0).unwrap());
        assert_eq!(extra(&target).phase, "rearmed");
    }

    #[test]
    fn the_restart_worker_settles_every_outcome() {
        // (fake outcome, what happens to the session, expected phase)
        for (ok, change, expected) in [(true, "respawn", "restarted"), (false, "respawn", "restarted"),
                                       (false, "none", "parked"), (false, "remove", "stopped")] {
            let d = tempfile::tempdir().unwrap();
            let host = Host::new();
            let failure = crate::agent_state::unix_now() - 100.0;
            let mut target = quota_target(d.path(), "worker", failure);
            host.attach(&mut target, failure - 3600.0);
            target.host_success_at = Some(failure + 1.0);
            assert!(extra_step(&target, failure + 10.0).unwrap());
            assert_eq!(target.restart.get(), Some(failure));
            let state = Arc::clone(&host.state);
            fake_restart(move |t| {
                match change {
                    "respawn" => { respawn(&state, t); }
                    "remove" => { if let Some(mut s) = state.lock().unwrap().sessions.remove(&t.uid) { let _ = s.kill(); } }
                    _ => {}
                }
                if ok { Ok(()) } else { Err("revive refused".into()) }
            });
            restart_worker(target, failure);
            FAKE_RESTART.with(|fake| *fake.borrow_mut() = None);
            let receipt = load(&extra_receipt_path(&d.path().join("receipt-worker.json"), "worker").unwrap()).unwrap().unwrap();
            assert_eq!(receipt.phase, expected, "ok={ok} {change}");
            assert_eq!(receipt.stopped_at.is_some(), expected == "stopped");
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
        let mut agent = cell.lock().unwrap().recompute(now);
        agent.detail.turn_start_observed = Some(true);
        assert!(failed_boundary(&agent));
        let fanout = Arc::new(crate::session::PtyByteFanout::new(4096));
        fanout.push("\x1b[>1u\x1b[?25h\x1b[H■ stream disconnected before completion: Previous response was not found; retry without previous_response_id.\r\n› Ask Codex to do anything\x1b[2;3H".as_bytes());
        (Target { uid:"test-1".into(), receipt:dir.join("receipt.json"),
            transcript:"old.jsonl".into(), agent, relay_turn_seq:Some(1), input, fanout,
            cols:160, rows:24,captured:Instant::now(),messaging_root:dir.into(),
            label:"Capacity test".into(), config:Config { backoff_secs:[0,0,0], ..Config::default() },
            model:None, starting_model:None, model_source:None, owner_locked:false, pid:0, incarnation:None,
            state:Weak::new(),_permit:None,
            pool:false, started_at:None, host_success_at:None, canary:false, managed:false, park_active:false,
            restart:std::cell::Cell::new(None) }, writes)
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
        let notice = model_notice(&r);
        assert!(notice.contains("attempt 1 (persistent)"));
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
        assert!(model_notice(&receipt).contains("0 earlier verified same-model"));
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
            assert_eq!(receipt.attempts,if cancel_first && index==0 { 0 } else { 1 },
                "cancels spend no attempts; success rearms the attempt budget, not the window");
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
                    assert!(model_notice(&verified).contains("Window cleared"));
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
    fn three_capacity_failures_spanning_eleven_minutes_downgrade_on_the_third() {
        let receipts=rolling_capacity_episode([0.0,330.0,660.0],false,true);
        assert_eq!(receipts[2].capacity_window_counted_failures.len(),2);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn successful_turns_keep_the_rolling_window_bounded_to_thirty_minutes() {
        let receipts=rolling_capacity_episode([0.0,1000.0,2000.0],false,false);
        assert_eq!(receipts[2].capacity_window_counted_failures.len(),1);
        assert!(!receipts[2].capacity_final_attempt_downgrade,
            "successful turns rearm the episode, so there is no last-attempt fallback");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_cancelled_fork_does_not_count_toward_the_capacity_window() {
        let receipts=rolling_capacity_episode([0.0,200.0,400.0],true,false);
        assert_eq!(receipts[2].capacity_window_counted_failures.len(),1);
    }

    #[cfg(target_os = "linux")]
    fn capacity_budget_timeline(offsets: [f64; 4], expected_window: usize) {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let d = tempfile::tempdir().unwrap();
        let uid = format!("budget-timeline-{}", uuid::Uuid::new_v4());
        let ids: Vec<_> = (0..4).map(|_| uuid::Uuid::new_v4().to_string()).collect();
        let paths: Vec<_> = ids.iter().map(|id| d.path().join(format!("{id}.jsonl"))).collect();
        std::fs::write(&paths[0], json!({"type":"session_meta","payload":{"id":ids[0]}}).to_string()).unwrap();
        let registry = crate::notifications::directory(d.path(), &uid);
        std::fs::create_dir_all(&registry).unwrap();
        let socket = d.path().join("relay.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::write(registry.join("interrupt-control"),
            json!({"socket":socket,"capacity_fork_override":2}).to_string()).unwrap();
        let final_thread = ids[3].clone();
        let server = std::thread::spawn(move || {
            for action in ["arm", "status"] {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new(); reader.read_line(&mut line).unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["action"], action);
                assert_eq!(request["model"], "gpt-6.1-terra");
                let reply = if action == "arm" { json!({"status":"armed"}) } else {
                    json!({"status":"confirmed","model":"gpt-6.1-terra","thread_id":final_thread})
                };
                writeln!(reader.get_mut(), "{reply}").unwrap();
            }
        });
        let base = crate::agent_state::unix_now() - 10000.0;
        for index in 0..3 {
            let (mut target, writes) = capacity_fixture(d.path(), &uid);
            target.pid = std::process::id() as libc::pid_t;
            target.transcript = paths[index].to_string_lossy().into_owned();
            target.model = Some("gpt-6.1-sol".into()); target.starting_model = target.model.clone();
            target.config = Config::default(); failure_at(&mut target, base + offsets[index]);
            let claimed = base + offsets[index] + target.config.backoff_secs[index] as f64;
            step_at(target, claimed).unwrap();
            let receipt = submitted(d.path());
            assert_eq!(receipt.attempts, index as u32 + 1);
            assert_eq!(receipt.requested_model.as_deref(), (index == 2).then_some("gpt-6.1-terra"));
            if index == 2 {
                assert_eq!(receipt.capacity_window_counted_failures.len(), expected_window);
                assert!(receipt.capacity_final_attempt_downgrade);
                assert!(model_notice(&receipt).contains("Initial downgrade threshold requested an eligible downgrade"));
            }
            assert_eq!(writes.lock().unwrap().len(), 2);
            std::fs::write(&paths[index + 1], json!({"type":"session_meta","payload":{
                "id":ids[index + 1],"forked_from_id":ids[index]}}).to_string()).unwrap();
            let (mut bound, writes) = capacity_fixture(d.path(), &uid);
            bound.pid = std::process::id() as libc::pid_t;
            bound.transcript = paths[index + 1].to_string_lossy().into_owned();
            bound.model = Some("gpt-6.1-sol".into()); bound.starting_model = bound.model.clone();
            bound.agent.state = State::Starting;
            step_at(bound, claimed + 2.0).unwrap();
            let verified = load(&d.path().join("receipt.json")).unwrap().unwrap();
            assert_eq!(verified.phase, "forked");
            assert_eq!(verified.current_model.as_deref(), Some(if index == 2 { "gpt-6.1-terra" } else { "gpt-6.1-sol" }));
            assert!(writes.lock().unwrap().is_empty());
        }
        server.join().unwrap();
        let (mut fourth, writes) = capacity_fixture(d.path(), &uid);
        fourth.config = Config::default();
        fourth.transcript = paths[3].to_string_lossy().into_owned();
        fourth.model = Some("gpt-6.1-terra".into()); fourth.starting_model = Some("gpt-6.1-sol".into());
        failure_at(&mut fourth, base + offsets[3]);
        step_at(fourth, base + offsets[3]).unwrap();
        let pending = load(&d.path().join("receipt.json")).unwrap().unwrap();
        assert_eq!(pending.phase, "forked");
        assert_eq!(pending.attempts, 3);
        assert_eq!(pending.current_model.as_deref(), Some("gpt-6.1-terra"),
            "the budget must not be spent entirely on overloaded Sol");
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn unit_lease_node_failure_timeline_downgrades_before_spending_the_budget() {
        // Failures at 17:53, 18:12, 18:19, 18:31; admission waits 20/180/600 s.
        capacity_budget_timeline([0.0,1140.0,1560.0,2280.0], 2);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn last_attempt_downgrades_even_when_episode_failures_aged_out_of_the_window() {
        capacity_budget_timeline([0.0,2000.0,4000.0,6000.0], 0);
    }

    #[test]
    fn cancelled_last_attempt_retains_its_episode_downgrade_decision() {
        for legacy_proof in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let (mut retry, _) = capacity_fixture(d.path(), &format!("cancel-last-downgrade-{legacy_proof}"));
            retry.model = Some("gpt-6.1-sol".into()); retry.starting_model = retry.model.clone();
            let mut receipt = capacity_receipt("cancelled_input_or_state_changed", 2, crate::agent_state::unix_now() - 1.0);
            receipt.version = 6; receipt.cancel_count = 1;
            receipt.failure_at = retry.agent.last_turn.ended_at;
            receipt.turn_seq = retry.agent.turn_seq; receipt.relay_turn_seq = retry.relay_turn_seq;
            receipt.current_model = retry.model.clone(); receipt.capacity_final_attempt_downgrade = !legacy_proof;
            if legacy_proof {
                receipt.capacity_failures.push(CapacityFailure {
                    failure_at:receipt.failure_at.unwrap() - 2000.0, source_transcript:"earlier".into(),
                    same_model_fork_verified:true, target_transcript:Some(retry.transcript.clone()),
                });
            }
            save(&retry.receipt, &receipt).unwrap();
            step(retry).unwrap();
            let receipt = submitted(d.path());
            assert_eq!(receipt.attempts, 3);
            assert!(receipt.capacity_final_attempt_downgrade);
            assert!(receipt.capacity_window_counted_failures.is_empty());
            assert_eq!(receipt.requested_model.as_deref(), Some("gpt-6.1-terra"));
        }
    }

    #[test]
    fn restart_preserves_verified_window_and_measures_age_from_failure_not_retry_time() {
        let d=tempfile::tempdir().unwrap();
        let (mut target,_)=capacity_fixture(d.path(),"window-restart");
        target.model=Some("gpt-6.3-astra".into()); target.starting_model=target.model.clone();
        let failure=target.agent.last_turn.ended_at.unwrap();
        seed_capacity_window(d.path(),failure,&[1799.0,1798.0]);
        let persisted=load(&d.path().join("receipt.json")).unwrap().unwrap();
        assert_eq!(persisted.capacity_failures.len(),2);
        assert!(persisted.capacity_failures.iter().all(|entry|entry.same_model_fork_verified));
        step_at(target,failure+CAPACITY_FAILURE_WINDOW_SECS+100.0).unwrap();
        let receipt=submitted(d.path());
        assert_eq!(receipt.requested_model.as_deref(),Some("gpt-6.1-sol"));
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
            ("gpt-6.1-sol","gpt-6.3-astra",false,"unchanged_floor"),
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
        for (attempts, failure, delay) in [(0,100.0,20.0), (1,250.0,180.0), (2,500.0,600.0)] {
            agent.last_turn.ended_at = Some(failure);
            assert!(!attempt_due(&agent, &config, attempts, failure+delay-0.01));
            assert!(attempt_due(&agent, &config, attempts, failure+delay));
        }
        assert!(!attempt_due(&agent, &config, 3, 1099.99));
        assert!(attempt_due(&agent, &config, 3, 1100.0));
        assert_eq!(retry_delay(&Config { backoff_secs:[1, 2, 3], ..config.clone() }, 4), 600.0);
        agent.last_turn.ended_at = None;
        assert!(!attempt_due(&agent, &config, 0, 100000.0));

        let d = tempfile::tempdir().unwrap();
        let now = crate::agent_state::unix_now();
        let (mut target, writes) = capacity_fixture(d.path(), "capacity-backoff");
        target.config = config.clone(); failure_at(&mut target, now);
        step_at(target, now+19.99).unwrap();
        assert!(writes.lock().unwrap().is_empty());
        assert!(!d.path().join("receipt.json").exists());
        let (mut target, writes) = capacity_fixture(d.path(), "capacity-backoff");
        target.config = config; failure_at(&mut target, now);
        step_at(target, now+20.0).unwrap();
        assert_eq!(submitted(d.path()).attempts, 1);
        assert_eq!(writes.lock().unwrap().len(), 2);
    }

    fn settled(dir: &Path) -> Receipt {
        let until = Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let receipt = load(&dir.join("receipt.json")).unwrap().unwrap();
            if receipt.phase != "claimed" { return receipt; }
            assert!(Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn persistent_fixture(dir: &Path, uid: &str, attempts: u32, failure: f64) -> Target {
        let (mut target, _) = capacity_fixture(dir, uid);
        target.config = Config::default();
        target.model = Some("gpt-6.1-terra".into());
        target.starting_model = Some("gpt-6.1-sol".into());
        failure_at(&mut target, failure);
        let mut receipt = capacity_receipt("resume_queued", attempts, failure - 10.0);
        receipt.version = 7;
        receipt.current_model = target.model.clone();
        receipt.starting_model = target.starting_model.clone();
        receipt.target_transcript = Some(target.transcript.clone());
        save(&target.receipt, &receipt).unwrap();
        target
    }

    #[test]
    fn capacity_attempt_three_schedules_four_on_terra() {
        let d = tempfile::tempdir().unwrap();
        let failure = crate::agent_state::unix_now();
        let target = persistent_fixture(d.path(), "persistent-four", 3, failure);
        let cell = target.input.test_agent_state();
        step_at(target, failure).unwrap();
        let wire = serde_json::to_value(cell.lock().unwrap().recompute(failure)).unwrap();
        assert_eq!(wire["detail"]["recovery_pending_until"], json!(failure + 600.0));
        assert_eq!(wire["detail"]["recovery_attempt"], 4);
        assert!(wire["detail"].get("recovery_max_attempts").is_none());
        assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().phase, "resume_queued");

        let (mut retry, writes) = capacity_fixture(d.path(), "persistent-four");
        retry.config = Config::default();
        retry.model = Some("gpt-6.1-terra".into());
        retry.starting_model = Some("gpt-6.1-sol".into());
        failure_at(&mut retry, failure);
        step_at(retry, failure + 600.0).unwrap();
        let receipt = submitted(d.path());
        assert_eq!(receipt.attempts, 4);
        assert_eq!(receipt.current_model.as_deref(), Some("gpt-6.1-terra"));
        assert!(receipt.requested_model.is_none());
        assert_eq!(writes.lock().unwrap().len(), 2);
    }

    #[test]
    fn non_capacity_failure_after_three_still_stops() {
        let d = tempfile::tempdir().unwrap();
        let failure = crate::agent_state::unix_now();
        let mut target = persistent_fixture(d.path(), "persistent-noncapacity", 3, failure);
        target.agent.detail.error_kind = Some("authentication".into());
        step_at(target, failure).unwrap();
        let receipt = load(&d.path().join("receipt.json")).unwrap().unwrap();
        assert_eq!(receipt.phase, "stopped");
        assert_eq!(receipt.attempts, 3);
    }

    #[test]
    fn input_supersedes_persistent_retry() {
        let d = tempfile::tempdir().unwrap();
        let failure = crate::agent_state::unix_now();
        let target = persistent_fixture(d.path(), "persistent-input", 4, failure);
        let cell = target.input.test_agent_state();
        let input = target.input.clone();
        step_at(target, failure).unwrap();
        assert_eq!(cell.lock().unwrap().recompute(failure).detail.recovery_attempt, Some(5));
        cell.lock().unwrap().note_input(failure + 1.0);
        assert!(cell.lock().unwrap().recompute(failure + 1.0).detail.recovery_pending_until.is_none());
        assert_eq!(input.write_codex_recovery_fork(Instant::now(), 2, Some(failure),
            Some("serverOverloaded"), b"\r", || true, || Ok(true)).unwrap(),
            ForkWriteOutcome::Cancelled(CancelCause::AgentStateChanged));
    }

    #[test]
    fn restart_restores_persistent_retry_from_receipt() {
        let d = tempfile::tempdir().unwrap();
        let failure = crate::agent_state::unix_now();
        let target = persistent_fixture(d.path(), "persistent-restart", 4, failure);
        step_at(target, failure).unwrap();
        // A fresh input/state cell stands in for daemon restart; only the receipt survives.
        let (mut restored, _) = capacity_fixture(d.path(), "persistent-restart");
        restored.config = Config::default();
        restored.model = Some("gpt-6.1-terra".into());
        // Force a cache miss as well as a fresh state cell, like a new daemon.
        restored.fanout.push(b"\x1b[?25h");
        failure_at(&mut restored, failure);
        let cell = restored.input.test_agent_state();
        step_at(restored, failure + 30.0).unwrap();
        let state = cell.lock().unwrap().recompute(failure + 30.0);
        assert_eq!(state.detail.recovery_pending_until, Some(failure + 600.0));
        assert_eq!(state.detail.recovery_attempt, Some(5));
        assert_eq!(state.detail.recovery_max_attempts, None);
    }

    #[test]
    fn persistent_receipt_remains_readable_by_the_previous_brain() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("receipt.json");
        for attempts in [1, 3, 4, 7] {
            let mut receipt = capacity_receipt("resume_queued", attempts, 100.0);
            receipt.version = 7;
            save(&path, &receipt).unwrap();
            let wire: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            // The previous loader accepts versions 1..=6 and attempts <= 3,
            // and serde ignores the extension fields it does not recognize.
            assert_eq!(wire["version"], 6);
            assert_eq!(wire["attempts"], attempts.min(3));
            if attempts > 3 { assert_eq!(wire["persistent_attempts"], attempts); }
            else { assert!(wire.get("persistent_attempts").is_none()); }
            assert_eq!(load(&path).unwrap().unwrap().attempts, attempts);
        }
        // Receipts already emitted by the earlier implementation still load
        // and are rewritten into the backward-compatible representation.
        let mut old_v7 = capacity_receipt("resume_queued", 5, 100.0);
        old_v7.version = 7;
        std::fs::write(&path, serde_json::to_vec(&old_v7).unwrap()).unwrap();
        let loaded = load(&path).unwrap().unwrap();
        assert_eq!(loaded.attempts, 5);
        save(&path, &loaded).unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(wire["version"], 6);
        assert_eq!(wire["attempts"], 3);
        assert_eq!(wire["persistent_attempts"], 5);

        // A ticker observing an old v7 receipt migrates it even while the
        // next retry is still in backoff, before any new attempt is written.
        let failure = crate::agent_state::unix_now();
        old_v7.claimed_at = failure - 10.0;
        std::fs::write(&path, serde_json::to_vec(&old_v7).unwrap()).unwrap();
        let (mut pending, _) = capacity_fixture(d.path(), "migrate-v7-pending");
        pending.config = Config::default();
        failure_at(&mut pending, failure);
        step_at(pending, failure).unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(wire["version"], 6);
        assert_eq!(wire["attempts"], 3);
        assert_eq!(wire["persistent_attempts"], 5);
    }

    #[test]
    fn persistent_capacity_alerts_once_at_six_across_retries_ack_and_restart() {
        let d = tempfile::tempdir().unwrap();
        let uid = "persistent-alert-once";
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(d.path().join("daemon-sessions.json"));
        daemon.messaging_root = d.path().into();
        let state = Arc::new(Mutex::new(daemon));
        let failure = crate::agent_state::unix_now();
        let mut fifth = persistent_fixture(d.path(), uid, 5, failure);
        fifth.state = Arc::downgrade(&state);
        step_at(fifth, failure).unwrap();
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());

        // Admit attempt six, then observe its submitted receipt on the next tick.
        let (mut sixth, _) = capacity_fixture(d.path(), uid);
        sixth.config = Config::default();
        failure_at(&mut sixth, failure);
        step_at(sixth, failure + 600.0).unwrap();
        assert_eq!(submitted(d.path()).attempts, 6);
        let (mut observe, _) = capacity_fixture(d.path(), uid);
        observe.state = Arc::downgrade(&state);
        step_at(observe, failure + 601.0).unwrap();
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        assert_eq!(alerts.len(), 1);
        let alert_id = alerts[uid].id.clone();
        assert!(alerts[uid].message.contains("6 capacity recovery attempts"));
        assert!(alerts[uid].message.contains("continues"));
        assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().persistent_alert_id.as_deref(), Some(alert_id.as_str()));
        crate::owner_attention::clear_system(&state.lock().unwrap(), uid, &alert_id).unwrap();

        for attempt in [7, 8] {
            let mut previous = load(&d.path().join("receipt.json")).unwrap().unwrap();
            previous.phase = "resume_queued".into();
            save(&d.path().join("receipt.json"), &previous).unwrap();
            let next_failure = previous.claimed_at + 10.0;
            let (mut retry, _) = capacity_fixture(d.path(), uid);
            retry.config = Config::default();
            failure_at(&mut retry, next_failure);
            step_at(retry, next_failure + 600.0).unwrap();
            let receipt = submitted(d.path());
            assert_eq!(receipt.attempts, attempt);
            assert_eq!(receipt.persistent_alert_id.as_deref(), Some(alert_id.as_str()));
            // Fresh input/state cell simulates restart after acknowledgement.
            let (mut restart, _) = capacity_fixture(d.path(), uid);
            restart.state = Arc::downgrade(&state);
            step_at(restart, next_failure + 601.0).unwrap();
            assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        }
        let last = load(&d.path().join("receipt.json")).unwrap().unwrap();
        let (mut success, _) = capacity_fixture(d.path(), uid);
        success.state = Arc::downgrade(&state);
        success.agent.state = State::Idle;
        success.agent.last_turn.status = Some(TurnStatus::Completed);
        success.agent.last_turn.ended_at = Some(last.claimed_at + 1.0);
        step_at(success, last.claimed_at + 1.0).unwrap();
        assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().phase, "rearmed");
        let mut next_episode = persistent_fixture(d.path(), uid, 6, last.claimed_at + 5.0);
        next_episode.state = Arc::downgrade(&state);
        step_at(next_episode, last.claimed_at + 5.0).unwrap();
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        assert_eq!(alerts.len(), 1);
        assert_ne!(alerts[uid].id, alert_id);
    }

    fn cancel_after_capture(target: &mut Target) {
        let now = Instant::now();
        target.captured = now - std::time::Duration::from_secs(4);
        target.input.stamp_operator_input_at(now - std::time::Duration::from_secs(3));
    }

    #[test]
    fn pending_capacity_recovery_is_serialized_with_twenty_second_default_and_attempt_number() {
        assert_eq!(Config::default().backoff_secs, [20, 180, 600]);
        let d = tempfile::tempdir().unwrap();
        let uid = "pending-capacity";
        let failure = crate::agent_state::unix_now();
        let (mut target, writes) = capacity_fixture(d.path(), uid);
        failure_at(&mut target, failure); target.config = Config::default();
        let cell = target.input.test_agent_state();
        let input = target.input.clone();
        // The second observation uses the unchanged-screen cache. It must keep
        // the countdown visible rather than clear it on every other tick.
        let mut initial = Some(target);
        for offset in [0.0, 5.0] {
            if offset == 0.0 { step_at(initial.take().unwrap(), failure + offset).unwrap(); }
            else {
                let (mut cached, _) = capacity_fixture(d.path(), uid);
                cached.input = input.clone();
                failure_at(&mut cached, failure); cached.config = Config::default();
                step_at(cached, failure + offset).unwrap();
            }
            let wire = serde_json::to_value(cell.lock().unwrap().recompute(failure + offset)).unwrap();
            assert_eq!(wire["detail"]["recovery_pending_until"], json!(failure + 20.0));
            assert_eq!(wire["detail"]["recovery_attempt"], 1);
            assert!(wire["detail"].get("recovery_max_attempts").is_none());
        }
        assert!(writes.lock().unwrap().is_empty());
        assert!(!d.path().join("receipt.json").exists());
        let saved = serde_json::to_string(&*cell.lock().unwrap()).unwrap();
        let mut restored: crate::agent_state::StateCell = serde_json::from_str(&saved).unwrap();
        assert!(restored.recompute(failure + 5.0).detail.recovery_pending_until.is_none(),
            "a sidecar cannot restore stale recovery intent");
        let wire = serde_json::to_value(cell.lock().unwrap().recompute(failure + 20.0)).unwrap();
        assert!(wire["detail"].get("recovery_pending_until").is_none(), "the countdown expires at admission time");

        // A later attempt has its own delay and one-based budget position.
        save(&d.path().join("receipt.json"), &capacity_receipt("resume_queued", 1, failure - 10.0)).unwrap();
        let (mut second, _) = capacity_fixture(d.path(), "pending-second-attempt");
        failure_at(&mut second, failure); second.config = Config::default();
        let second_cell = second.input.test_agent_state();
        step_at(second, failure + 100.0).unwrap();
        let wire = serde_json::to_value(second_cell.lock().unwrap().recompute(failure)).unwrap();
        assert_eq!(wire["detail"]["recovery_pending_until"], json!(failure + 180.0));
        assert_eq!(wire["detail"]["recovery_attempt"], 2);
        assert!(wire["detail"].get("recovery_max_attempts").is_none());
    }

    #[test]
    fn manual_input_clears_pending_recovery_and_preempts_the_due_write() {
        let d = tempfile::tempdir().unwrap();
        let failure = crate::agent_state::unix_now();
        let (mut target, writes) = capacity_fixture(d.path(), "pending-manual-input");
        target.config = Config::default(); failure_at(&mut target, failure);
        let cell = target.input.test_agent_state();
        let input = target.input.clone();
        step_at(target, failure).unwrap();
        assert!(cell.lock().unwrap().recompute(failure).detail.recovery_pending_until.is_some());
        cell.lock().unwrap().note_input(failure + 10.0);
        assert!(cell.lock().unwrap().recompute(failure + 10.0).detail.recovery_pending_until.is_none());
        let result = input.write_codex_recovery_fork(Instant::now(), 2, Some(failure),
            Some("serverOverloaded"), b"\r", || true, || Ok(true)).unwrap();
        assert_eq!(result, ForkWriteOutcome::Cancelled(CancelCause::AgentStateChanged));
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn pending_capacity_status_reaches_manifest_and_preview_and_manual_fork_clears_it() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), "pending-wire");
        let failure = crate::agent_state::unix_now();
        target.config = Config::default(); failure_at(&mut target, failure);
        let mut params = crate::session::SpawnParams::new("pending-wire", "pending-wire", "/bin/sleep");
        params.args = vec!["120".into()];
        let mut session = crate::session::DaemonSession::spawn(params).unwrap();
        session.agent_state = target.input.test_agent_state();
        session.transcript_path = Some(target.transcript.clone());
        step_at(target, failure).unwrap();
        let mut daemon = DaemonState::new();
        daemon.sessions.insert(session.uid.clone(), session);
        let wire = serde_json::to_value(crate::agent_state::snapshot(&daemon)).unwrap();
        assert_eq!(wire["pending-wire"]["detail"]["recovery_pending_until"], json!(failure + 20.0));
        assert_eq!(wire["pending-wire"]["detail"]["recovery_attempt"], 1);
        let session = daemon.sessions.get_mut("pending-wire").unwrap();
        assert!(crate::agent_state::read_only(session).detail.recovery_pending_until.is_some());
        // The binding changes before the relay/next ticker catches up.
        session.transcript_path = Some("manual-fork.jsonl".into());
        assert!(crate::agent_state::read_only(session).detail.recovery_pending_until.is_none());
        assert!(crate::agent_state::current(session).detail.recovery_pending_until.is_none());
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn cancelled_attempt_retries_when_next_backoff_is_due_on_the_same_failure_and_forks() {
        let d = tempfile::tempdir().unwrap();
        let uid = "cancel-then-fork";
        let failure = crate::agent_state::unix_now();
        let source = d.path().join("source.jsonl");
        let fork = d.path().join("fork.jsonl");
        std::fs::write(&source, json!({"type":"session_meta","payload":{"id":"source"}}).to_string()).unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), uid);
        target.transcript = source.to_string_lossy().into_owned();
        target.config = Config::default(); failure_at(&mut target, failure);
        cancel_after_capture(&mut target);
        step_at(target, failure + 20.0).unwrap();
        let cancelled = settled(d.path());
        assert_eq!(cancelled.phase, "cancelled_input_or_state_changed");
        assert_eq!(cancelled.attempts, 0);
        assert_eq!(cancelled.cancel_count, 1);
        assert_eq!(cancelled.cancel_cause, Some(CancelCause::OperatorTypedAfterCapture));
        assert!(writes.lock().unwrap().is_empty());
        for offset in [20.01, 179.99, 180.0] {
            let (mut retry, writes) = capacity_fixture(d.path(), uid);
            retry.transcript = source.to_string_lossy().into_owned();
            retry.config = Config::default(); failure_at(&mut retry, failure);
            step_at(retry, failure + offset).unwrap();
            if offset < 180.0 {
                assert!(writes.lock().unwrap().is_empty());
                assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().claimed_at, failure + 20.0);
            } else {
                let receipt = submitted(d.path());
                assert_eq!(receipt.attempts, 1);
                assert_eq!(receipt.cancel_count, 1);
                assert_eq!(receipt.failure_at, Some(failure));
                assert_eq!(receipt.capacity_failures.len(), 1, "the same refusal is not counted twice");
                assert_eq!(writes.lock().unwrap().len(), 2);
            }
        }
        std::fs::write(&fork, json!({"type":"session_meta","payload":{"id":"fork","forked_from_id":"source"}}).to_string()).unwrap();
        let (mut bound, writes) = capacity_fixture(d.path(), uid);
        bound.transcript = fork.to_string_lossy().into_owned(); bound.agent.state = State::Idle;
        step_at(bound, failure + 182.0).unwrap();
        let receipt = load(&d.path().join("receipt.json")).unwrap().unwrap();
        assert_eq!(receipt.phase, "resume_queued");
        assert_eq!(receipt.target_transcript.as_deref(), fork.to_str());
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn a_cancel_does_not_spend_any_of_the_three_attempt_slots() {
        for prior_attempts in 0..3 {
            let d = tempfile::tempdir().unwrap();
            let uid = format!("cancel-budget-{prior_attempts}");
            let failure = crate::agent_state::unix_now();
            if prior_attempts > 0 {
                save(&d.path().join("receipt.json"),
                    &capacity_receipt("resume_queued", prior_attempts, failure - 10.0)).unwrap();
            }
            let (mut target, writes) = capacity_fixture(d.path(), &uid);
            failure_at(&mut target, failure); cancel_after_capture(&mut target);
            step_at(target, failure).unwrap();
            let receipt = settled(d.path());
            assert_eq!(receipt.phase, "cancelled_input_or_state_changed");
            assert_eq!(receipt.attempts, prior_attempts);
            assert!(writes.lock().unwrap().is_empty());
            let (mut retry, writes) = capacity_fixture(d.path(), &uid);
            failure_at(&mut retry, failure);
            step_at(retry, failure + 1.0).unwrap();
            assert_eq!(submitted(d.path()).attempts, prior_attempts + 1);
            assert_eq!(writes.lock().unwrap().len(), 2);
        }
    }

    fn in_flight_notification(dir: &Path, uid: &str) -> PathBuf {
        crate::notifications::publish(dir, uid, "notice", "chat", "[notice]", "[notice]").unwrap();
        let registry = crate::notifications::directory(dir, uid);
        let path = std::fs::read_dir(registry).unwrap().flatten().map(|e| e.path())
            .find(|p| p.extension().is_some_and(|s| s == "json")).unwrap();
        let mut event: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        event["status"] = json!("submitting");
        std::fs::write(&path, event.to_string()).unwrap();
        path
    }

    #[test]
    fn three_native_notification_cancels_stop_and_alert_once_with_the_cause() {
        let d = tempfile::tempdir().unwrap();
        let uid = "cancel-cap";
        let failure = crate::agent_state::unix_now();
        in_flight_notification(d.path(), uid);
        for count in 1..=MAX_CANCELS_PER_FAILURE {
            let (mut target, writes) = capacity_fixture(d.path(), uid);
            target.config = Config::default(); failure_at(&mut target, failure);
            let offset = [20.0, 180.0, 600.0][count as usize - 1];
            step_at(target, failure + offset).unwrap();
            let receipt = settled(d.path());
            assert_eq!(receipt.attempts, 0);
            assert_eq!(receipt.cancel_count, count);
            assert_eq!(receipt.cancel_cause, Some(CancelCause::NativeNotificationInFlight));
            assert_eq!(receipt.phase, if count == MAX_CANCELS_PER_FAILURE { "stopped" } else { "cancelled_input_or_state_changed" });
            assert!(writes.lock().unwrap().is_empty());
        }
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(d.path().join("daemon-sessions.json"));
        daemon.messaging_root = d.path().into();
        let state = Arc::new(Mutex::new(daemon));
        for _ in 0..2 {
            let (mut target, writes) = capacity_fixture(d.path(), uid);
            target.state = Arc::downgrade(&state);
            step_at(target, failure + 1000.0).unwrap();
            assert!(writes.lock().unwrap().is_empty());
            let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
            assert_eq!(alerts.len(), 1);
            assert!(alerts[uid].message.contains("cancelled 3 times on the same failure"));
            assert!(alerts[uid].message.contains("native notification in flight (recovery_input_guard)"));
            assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().alert_id.as_deref(), Some(alerts[uid].id.as_str()));
        }
    }

    #[test]
    fn an_unready_composer_on_due_cancelled_retries_reaches_the_cancel_cap() {
        let d = tempfile::tempdir().unwrap();
        let uid = "cancel-screen-cap";
        let failure = crate::agent_state::unix_now();
        let (mut first, writes) = capacity_fixture(d.path(), uid);
        first.config = Config::default(); failure_at(&mut first, failure);
        cancel_after_capture(&mut first);
        step_at(first, failure + 20.0).unwrap();
        assert_eq!(settled(d.path()).cancel_count, 1);
        assert!(writes.lock().unwrap().is_empty());
        for (offset, count) in [(180.0,2), (600.0,3)] {
            let (mut retry, writes) = capacity_fixture(d.path(), uid);
            retry.config = Config::default(); failure_at(&mut retry, failure);
            retry.fanout.push("\x1b[2J\x1b[H■ Selected model is at capacity.\r\n› unsent draft\x1b[2;15H".as_bytes());
            step_at(retry, failure + offset).unwrap();
            let receipt = load(&d.path().join("receipt.json")).unwrap().unwrap();
            assert_eq!(receipt.attempts, 0);
            assert_eq!(receipt.cancel_count, count);
            assert_eq!(receipt.cancel_cause, Some(CancelCause::ScreenChanged));
            assert!(writes.lock().unwrap().is_empty());
        }
        let receipt = load(&d.path().join("receipt.json")).unwrap().unwrap();
        assert_eq!(receipt.phase, "stopped");
        assert!(receipt.alert_reason.unwrap().contains("screen changed"));
    }

    #[test]
    fn old_cancelled_receipt_is_retryable_without_charging_the_cancel_twice() {
        let d = tempfile::tempdir().unwrap();
        let uid = "old-cancel";
        let failure = crate::agent_state::unix_now();
        let (mut target, _) = capacity_fixture(d.path(), uid);
        failure_at(&mut target, failure); target.config = Config::default();
        let mut value = serde_json::to_value(capacity_receipt("cancelled_input_or_state_changed", 1, failure + 60.0)).unwrap();
        value["version"] = json!(5);
        value["failure_at"] = json!(failure);
        value["turn_seq"] = json!(target.agent.turn_seq);
        value["relay_turn_seq"] = json!(target.relay_turn_seq);
        value.as_object_mut().unwrap().remove("cancel_count");
        value.as_object_mut().unwrap().remove("cancel_cause");
        std::fs::write(&target.receipt, value.to_string()).unwrap();
        step_at(target, failure + 179.99).unwrap();
        for _ in 0..2 {
            let receipt = load(&d.path().join("receipt.json")).unwrap().unwrap();
            assert_eq!(receipt.attempts, 0);
            assert_eq!(receipt.cancel_count, 1);
            assert_eq!(receipt.cancel_cause, Some(CancelCause::LegacyUnknown));
        }
        let (mut retry, writes) = capacity_fixture(d.path(), uid);
        failure_at(&mut retry, failure); retry.config = Config::default();
        step_at(retry, failure + 180.0).unwrap();
        let receipt = submitted(d.path());
        assert_eq!(receipt.version, 6);
        assert_eq!(receipt.attempts, 1);
        assert_eq!(receipt.cancel_count, 1);
        assert_eq!(writes.lock().unwrap().len(), 2);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn cancelled_armed_override_is_retired_before_retrying_the_fork() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let d = tempfile::tempdir().unwrap();
        let uid = "cancel-armed";
        let failure = crate::agent_state::unix_now();
        let (mut retry, writes) = capacity_fixture(d.path(), uid);
        failure_at(&mut retry, failure);
        retry.pid = std::process::id() as libc::pid_t;
        retry.model = Some("gpt-6.1-sol".into()); retry.starting_model = retry.model.clone();
        seed_capacity_window(d.path(), failure, &[100.0,200.0]);
        let mut receipt = load(&retry.receipt).unwrap().unwrap();
        receipt.version = 6;
        receipt.phase = "cancelled_input_or_state_changed".into();
        receipt.attempts = 0; receipt.cancel_count = 1;
        receipt.cancel_cause = Some(CancelCause::ScreenChanged);
        receipt.turn_seq = retry.agent.turn_seq; receipt.relay_turn_seq = retry.relay_turn_seq;
        receipt.failure_at = Some(failure);
        receipt.model_phase = "armed".into();
        receipt.requested_model = Some("gpt-6.1-terra".into());
        receipt.model_request_id = Some("cancelled-arm".into());
        save(&retry.receipt, &receipt).unwrap();
        let registry = crate::notifications::directory(d.path(), uid);
        std::fs::create_dir_all(&registry).unwrap();
        let socket = d.path().join("relay.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::write(registry.join("interrupt-control"),
            json!({"socket":socket,"capacity_fork_override":2}).to_string()).unwrap();
        let server = std::thread::spawn(move || {
            for action in ["cancel", "arm"] {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new(); reader.read_line(&mut line).unwrap();
                let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["action"], action);
                if action == "cancel" { assert_eq!(request["request_id"], "cancelled-arm"); }
                else { assert_ne!(request["request_id"], "cancelled-arm"); }
                writeln!(reader.get_mut(), "{}", json!({"status":if action == "cancel" { "cancelled" } else { "armed" }})).unwrap();
            }
        });
        step_at(retry, failure + 180.0).unwrap();
        let receipt = submitted(d.path());
        assert_eq!(receipt.attempts, 1);
        assert_eq!(receipt.model_phase, "armed");
        assert_eq!(writes.lock().unwrap().len(), 2);
        server.join().unwrap();
    }

    #[test]
    fn old_operator_submission_without_a_cm_input_stamp_does_not_block_recovery() {
        let d = tempfile::tempdir().unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), "old-operator-submit");
        // send_key Enter submits the Owner's message but stamps only operator
        // activity. Previously typed > last_input cancelled this forever.
        target.input.write_key(b"\r").unwrap();
        writes.lock().unwrap().clear();
        target.input.stamp_operator_input_at(Instant::now() - std::time::Duration::from_secs(3));
        target.captured = Instant::now();
        step(target).unwrap();
        assert_eq!(submitted(d.path()).attempts, 1);
        assert_eq!(writes.lock().unwrap().len(), 2);

        let draft_dir = tempfile::tempdir().unwrap();
        let (target, writes) = capacity_fixture(draft_dir.path(), "old-operator-draft");
        target.input.stamp_operator_input_at(Instant::now() - std::time::Duration::from_secs(30));
        target.fanout.push("\x1b[2J\x1b[H■ Selected model is at capacity.\r\n› unfinished draft\x1b[2;19H".as_bytes());
        step(target).unwrap();
        assert!(writes.lock().unwrap().is_empty(), "even an old unsent draft must be preserved");
        assert!(!draft_dir.path().join("receipt.json").exists());
    }

    #[test]
    fn guards_report_recent_typing_input_and_before_write_refusals_without_typing() {
        for expected in [CancelCause::TypedAfterLastInput, CancelCause::InputAfterCapture,
            CancelCause::BeforeWriteRefused] {
            let d = tempfile::tempdir().unwrap();
            let (mut target, writes) = fixture(d.path());
            if expected == CancelCause::TypedAfterLastInput {
                target.input.stamp_operator_input_at(Instant::now());
                target.captured = Instant::now();
            } else if expected == CancelCause::InputAfterCapture {
                target.input.write_and_stamp(b"input").unwrap();
                writes.lock().unwrap().clear();
            }
            let result = target.input.write_codex_recovery_fork(target.captured, target.agent.turn_seq,
                target.agent.last_turn.ended_at, Some("other"), b"\r", || true,
                || Ok(expected != CancelCause::BeforeWriteRefused)).unwrap();
            assert_eq!(result, ForkWriteOutcome::Cancelled(expected));
            assert!(writes.lock().unwrap().is_empty());
        }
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
    fn three_verified_forks_then_capacity_failure_remains_pending_without_alert() {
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
        failure.state = Arc::downgrade(&state); failure.config = Config::default();
        let failed_at = crate::agent_state::unix_now();
        failure_at(&mut failure, failed_at);
        let cell = failure.input.test_agent_state();
        step(failure).unwrap();
        assert!(writes.lock().unwrap().is_empty());
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        assert_eq!(cell.lock().unwrap().recompute(failed_at).detail.recovery_attempt, Some(4));
        // Fresh targets only use disk state: equivalent to another brain/tick.
        for _ in 0..2 {
            let (mut restart, writes) = capacity_fixture(d.path(), uid);
            restart.state = Arc::downgrade(&state);
            restart.transcript = transcript.to_string_lossy().into_owned();
            restart.config = Config::default();
            failure_at(&mut restart, failed_at);
            step(restart).unwrap();
            assert!(writes.lock().unwrap().is_empty());
            assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        }
    }

    #[test]
    fn legacy_stopped_episode_does_not_block_a_later_failed_turn() {
        let d = tempfile::tempdir().unwrap();
        let now = crate::agent_state::unix_now();
        let path = d.path().join("receipt.json");
        let mut old = capacity_receipt("stopped", 3, now - 3600.0);
        old.version = 5;
        old.turn_seq = 7;
        old.relay_turn_seq = Some(7);
        old.alert_reason = Some("attempt budget exhausted; the session errored again".into());
        save(&path, &old).unwrap();
        // The old brain stopped on a subsequent failure, then turns 8–14
        // completed before this brain observed turn 16's new capacity error.
        std::fs::File::options().write(true).open(&path).unwrap().set_times(
            std::fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH
                + std::time::Duration::from_secs_f64(now - 3500.0)),
        ).unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), "legacy-stopped-new-failure");
        {
            let cell = target.input.test_agent_state();
            let mut cell = cell.lock().unwrap();
            cell.inputs.turn_seq = 16;
            cell.inputs.relay.as_mut().unwrap().turn_seq = 16;
            target.agent = cell.recompute(now);
            target.relay_turn_seq = Some(16);
        }
        step(target).unwrap();
        let receipt = settled(d.path());
        assert_eq!(receipt.phase, "submitted", "a later failure must start a fresh episode");
        assert_eq!(receipt.attempts, 1);
        assert_eq!(receipt.turn_seq, 16);
        assert_eq!(writes.lock().unwrap().len(), 2);
    }

    #[test]
    fn stopped_episode_stays_terminal_on_the_failure_that_exhausted_it() {
        let d = tempfile::tempdir().unwrap();
        let uid = "stopped-same-failure";
        let now = crate::agent_state::unix_now();
        let failure = now - 2.0;
        // The last attempt was on a previous turn; stopping must fence the
        // subsequent failure too, rather than resetting on every later tick.
        save(&d.path().join("receipt.json"), &capacity_receipt("resume_queued", 3, now - 60.0)).unwrap();
        let (mut target, writes) = capacity_fixture(d.path(), uid);
        failure_at(&mut target, failure);
        let mut receipt = load(&d.path().join("receipt.json")).unwrap().unwrap();
        stop_and_alert(&target, &mut receipt, "uncertain fork write").unwrap();
        assert!(writes.lock().unwrap().is_empty());
        let stopped = load(&d.path().join("receipt.json")).unwrap().unwrap();
        assert_eq!(stopped.phase, "stopped");
        assert!(stopped.stopped_at.unwrap() >= failure);
        for (offset, ended_at) in [(1.0, failure), (3600.0, failure),
            (3601.0, stopped.stopped_at.unwrap() + 1.0)] {
            let (mut target, writes) = capacity_fixture(d.path(), uid);
            failure_at(&mut target, ended_at);
            step_at(target, now + offset).unwrap();
            assert!(writes.lock().unwrap().is_empty());
            let receipt = load(&d.path().join("receipt.json")).unwrap().unwrap();
            assert_eq!(receipt.phase, "stopped");
            assert_eq!(receipt.attempts, 3);
            assert_eq!(receipt.stopped_at, stopped.stopped_at);
        }
    }

    #[test]
    fn new_failure_after_stop_gets_fresh_backoff_and_budget_and_clears_its_alert() {
        let d = tempfile::tempdir().unwrap();
        let uid = "stopped-later-failure";
        let now = crate::agent_state::unix_now();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(d.path().join("daemon-sessions.json"));
        daemon.messaging_root = d.path().into();
        let state = Arc::new(Mutex::new(daemon));
        let mut old = capacity_receipt("resume_queued", 3, now - 3600.0);
        let (mut target, _) = capacity_fixture(d.path(), uid);
        target.state = Arc::downgrade(&state);
        stop_and_alert(&target, &mut old, "attempt budget exhausted").unwrap();
        let stopped_at = old.stopped_at.unwrap();
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 1);
        old.cancel_count = MAX_CANCELS_PER_FAILURE;
        old.model_changes.push(ModelChange {
            from:"gpt-6.1-sol".into(), to:"gpt-6.1-terra".into(), starting_model:"gpt-6.1-sol".into(),
            prior_source:Some("explicit".into()), at:now - 100.0, attempt:2,
            source_transcript:"source".into(), target_transcript:"fork".into(),
        });
        save(&target.receipt, &old).unwrap();
        let failure = stopped_at + 10.0;
        for offset in [0.0, 19.99, 20.0] {
            let (mut target, writes) = capacity_fixture(d.path(), uid);
            {
                let cell = target.input.test_agent_state();
                let mut cell = cell.lock().unwrap();
                cell.inputs.turn_seq = target.agent.turn_seq + 1;
                target.agent = cell.recompute(now);
            }
            target.state = Arc::downgrade(&state);
            target.config = Config::default();
            failure_at(&mut target, failure);
            let input = target.input.clone();
            step_at(target, failure + offset).unwrap();
            assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
            if offset < 20.0 {
                assert!(writes.lock().unwrap().is_empty());
                assert_eq!(load(&d.path().join("receipt.json")).unwrap().unwrap().phase, "rearmed");
                let pending = input.test_agent_state().lock().unwrap().codex_recovery_pending.clone().unwrap();
                assert_eq!(pending.until, failure + 20.0);
                assert_eq!(pending.attempt, 1);
            } else {
                let receipt = submitted(d.path());
                assert_eq!(receipt.attempts, 1);
                assert_eq!(receipt.cancel_count, 0);
                assert_eq!(receipt.model_changes.len(), 1, "rearming preserves confirmed downgrade history");
                assert!(receipt.stopped_at.is_none());
                assert_eq!(receipt.failure_at, Some(failure));
                assert_eq!(writes.lock().unwrap().len(), 2);
            }
        }
    }

    #[test]
    fn legacy_stopped_receipt_keeps_the_original_stop_failure_terminal() {
        let d = tempfile::tempdir().unwrap();
        let uid = "legacy-stopped-same-failure";
        let now = crate::agent_state::unix_now();
        let path = d.path().join("receipt.json");
        let mut old = capacity_receipt("stopped", 3, now - 60.0);
        old.alert_reason = Some("attempt budget exhausted".into());
        let mut value = serde_json::to_value(&old).unwrap();
        value.as_object_mut().unwrap().remove("stopped_at");
        std::fs::write(&path, value.to_string()).unwrap();
        let boundary = load(&path).unwrap().unwrap().stopped_at.unwrap();
        for _ in 0..2 {
            let (mut target, writes) = capacity_fixture(d.path(), uid);
            failure_at(&mut target, boundary - 1.0);
            step_at(target, boundary + 3600.0).unwrap();
            assert!(writes.lock().unwrap().is_empty());
            assert_eq!(load(&path).unwrap().unwrap().phase, "stopped");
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
        save(&d.path().join("receipt.json"), &capacity_receipt("submitted", 3, now-40.0)).unwrap();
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
            let expected = [CancelCause::OperatorTypedAfterCapture, CancelCause::ScreenChanged,
                CancelCause::AgentStateChanged][condition];
            assert_eq!(target.input.write_codex_recovery_fork(target.captured, target.agent.turn_seq,
                target.agent.last_turn.ended_at, Some("other"), b"\r", || condition != 1, || Ok(true)).unwrap(),
                ForkWriteOutcome::Cancelled(expected));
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
