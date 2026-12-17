//! Engine activity and its compatibility projection. See doc/SESSION_STATE.md.
//! Lock order: DaemonState -> activity cells -> AgentStateCell. No PTY writes or
//! engine/file probing while holding the state cell. Holder wire types stay fixed.
use crate::manifest::ManifestDiff;
use crate::session::DaemonSession;
use crate::state::DaemonState;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    Working,
    WorkingBackground,
    WaitingOnHuman,
    Errored,
    Idle,
    Starting,
    Exited,
    Unknown,
}
impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::WorkingBackground => "working-background",
            Self::WaitingOnHuman => "waiting-on-human",
            Self::Errored => "errored",
            Self::Idle => "idle",
            Self::Starting => "starting",
            Self::Exited => "exited",
            Self::Unknown => "unknown",
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Presence,
    Hooks,
    Relay,
    Transcript,
    Pty,
    Screen,
}
impl Source {
    pub fn engine_reported(self) -> bool {
        matches!(self, Self::Presence | Self::Hooks | Self::Relay)
    }
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Detail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_pending: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_turn_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    // Unknown must not become idle from PTY quiet while a real hook turn is open.
    pub confirmed_turn_open: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_start_observed: Option<bool>,
    /// Why automatic Codex wake delivery is parked at this failed boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumes_at: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrying: Option<bool>,
    /// Scheduled CM capacity recovery, in Unix seconds; no PTY notification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_pending_until: Option<f64>,
    /// One-based native fork attempt and the configured, clamped ceiling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_max_attempts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_tool: Option<String>,
    /// Positive engine evidence of a visible dialog; absent means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialog_visible: Option<bool>,
    /// CM's handling of Claude's usage-limit menu at the current turn
    /// boundary (`claude_limit_menu`): `escape_sent`, `cleared` or
    /// `needs_human`. Absent once a new turn starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_menu: Option<String>,
    /// Unix seconds of that outcome: the Escape that was sent or cleared
    /// the menu, or when CM gave up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_menu_at: Option<f64>,
}
/// What CM did about Claude's usage-limit menu at one turn boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitMenuOutcome {
    /// Escape written; the menu's disappearance is not yet confirmed.
    EscapeSent,
    /// The menu closed after CM's Escape.
    Cleared,
    /// Bounded Escapes did not close it; a human has to.
    NeedsHuman,
}
impl LimitMenuOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EscapeSent => "escape_sent",
            Self::Cleared => "cleared",
            Self::NeedsHuman => "needs_human",
        }
    }
}
/// Kept in the state cell (and the restart sidecar) so the bounded attempt
/// count and the give-up verdict survive a brain restart. Bound to the turn
/// counter at the boundary: any later turn makes it stale.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LimitMenuRecord {
    pub outcome: LimitMenuOutcome,
    pub at: f64,
    pub attempts: u32,
    pub turn_seq: u64,
}
/// A currently observed limit menu following an account switch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LimitAccountSwitch {
    pub at: f64,
    pub observed_at: f64,
    pub turn_seq: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnStatus {
    Completed,
    Interrupted,
    Failed,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LastTurn {
    pub ended_at: Option<f64>,
    pub status: Option<TurnStatus>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    Shell,
    Subagent,
    Monitor,
    Workflow,
    Terminal,
    Thread,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub kind: JobKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<f64>,
    pub first_seen_at: f64,
    pub wakes_agent: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Cron {
    pub id: String,
    pub schedule: String,
    pub recurring: bool,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EndedJob {
    pub id: String,
    pub label: String,
    pub ended_at: f64,
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Background {
    pub complete: bool,
    pub observed_at: Option<f64>,
    pub jobs: Vec<Job>,
    pub crons: Vec<Cron>,
    pub ended: Vec<EndedJob>,
}
impl Background {
    fn update(&mut self, mut next: Self, now: f64) {
        // A missing job proves an ending only when both enumerations are complete.
        if self.complete && next.complete {
            for old in &self.jobs {
                if !next.jobs.iter().any(|job| job.id == old.id)
                    && !next.ended.iter().any(|end| end.id == old.id && end.ended_at >= old.first_seen_at)
                {
                    self.ended.push(EndedJob {
                        id: old.id.clone(),
                        label: old.label.clone(),
                        ended_at: now,
                    });
                }
            }
        }
        for ended in next.ended.drain(..) {
            if !self.ended.contains(&ended) {
                self.ended.push(ended);
            }
        }
        self.ended.sort_by(|a, b| a.ended_at.total_cmp(&b.ended_at));
        let drop_count = self.ended.len().saturating_sub(10);
        self.ended.drain(..drop_count);
        next.ended = std::mem::take(&mut self.ended);
        // Claude Stop has stable IDs but no start timestamp. Adapters stamp
        // observations; retain the daemon's first sighting across reports.
        for job in &mut next.jobs {
            if let Some(old) = self.jobs.iter().find(|old| old.id == job.id && old.kind == job.kind) {
                job.first_seen_at = old.first_seen_at.min(job.first_seen_at);
            }
        }
        next.jobs.sort_by(|a, b| a.id.cmp(&b.id));
        next.crons.sort_by(|a, b| a.id.cmp(&b.id));
        next.observed_at = Some(now);
        *self = next;
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentState {
    pub state: State,
    pub since: f64,
    pub detail: Detail,
    pub source: Source,
    pub observed_at: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
    pub turn_seq: u64,
    /// Latest accepted input or engine start; idle alone cannot complete it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_start_at: Option<f64>,
    /// Last positively observed engine turn start, distinct from queued input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_turn_started_at: Option<f64>,
    pub last_turn: LastTurn,
    pub background: Background,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_since: Option<f64>,
}
impl AgentState {
    pub fn compatibility_idle(&self, pty_idle: bool, presence_enabled: bool) -> bool {
        if self.detail.confirmed_turn_open == Some(true) { return false; }
        if self.state == State::Unknown || (self.source == Source::Presence && !presence_enabled) {
            return pty_idle;
        }
        if self.source.engine_reported() {
            !matches!(self.state, State::Working | State::Starting)
        } else {
            pty_idle
        }
    }
    fn publication_eq(&self, other: &Self) -> bool {
        let mut a = self.clone();
        let mut b = other.clone();
        // Heartbeats update freshness on reads, without repainting every viewer.
        a.observed_at = 0.0;
        b.observed_at = 0.0;
        a.background.observed_at = None;
        b.background.observed_at = None;
        a == b
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PresenceStatus {
    Busy,
    Idle,
    Waiting,
    Shell,
    Unknown,
}
/// S2 supplies validated PID/procStart observations. Once seen, invalid presence
/// remains Some(valid=false), so a lost file cannot silently fall back to idle.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PresenceObs {
    pub valid: bool,
    pub status: PresenceStatus,
    pub observed_at: f64,
    /// Only an engine timestamp is a status edge; polling is not one.
    pub status_updated_at: Option<f64>,
    #[serde(default)]
    pub native_session_id: Option<String>,
    pub engine_version: Option<String>,
    pub waiting_for: Option<String>,
    pub main_turn_open: Option<bool>,
    pub transcript_error: Option<String>,
    #[serde(default)]
    pub transcript_end: Option<LastTurn>,
    #[serde(default)]
    pub transcript_evidence_path: Option<PathBuf>,
    #[serde(default)]
    pub wait_resolution: Option<crate::claude_wait::Resolution>,
}
impl PresenceObs {
    pub(crate) fn matches_transcript(&self, transcript: Option<&std::path::Path>) -> bool {
        if self.transcript_evidence_path.as_deref().is_some_and(|path| Some(path) != transcript) {
            return false;
        }
        match (self.native_session_id.as_deref(), transcript) {
            (Some(id), Some(path)) => path.file_stem().and_then(|s| s.to_str()) == Some(id),
            _ => true, // Older engines or a not-yet-bound transcript.
        }
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HookEdges {
    pub prompt_at: Option<f64>,
    pub stop_at: Option<f64>,
    pub failure_at: Option<f64>,
    pub waiting_at: Option<f64>,
    pub waiting_tool_id: Option<String>,
    pub waiting_for: Option<String>,
    pub error_kind: Option<String>,
    pub resumes_at: Option<f64>,
    pub open_tool: Option<String>,
}
impl HookEdges {
    fn observed_at(&self) -> Option<f64> {
        [
            self.prompt_at,
            self.stop_at,
            self.failure_at,
            self.waiting_at,
        ]
        .into_iter()
        .flatten()
        .max_by(f64::total_cmp)
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RelayStatus {
    #[default]
    Idle,
    Active,
    SystemError,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    Approval,
    UserInput,
    Elicitation,
    ToolCall,
    AuthRefresh,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingRequest {
    pub kind: RequestKind,
    pub since: f64,
}
/// Normalized latest-value snapshot. The relay counts foreground starts even
/// when its single-flight publisher coalesces started/completed notifications.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RelaySnapshot {
    pub backend_connected: bool,
    pub foreground: RelayStatus,
    #[serde(default)]
    pub observed_at: f64,
    pub engine_version: Option<String>,
    #[serde(default)]
    pub transcript_path: Option<String>,
    pub turn_seq: u64,
    pub turn_started_at: Option<f64>,
    pub last_turn: LastTurn,
    #[serde(default)]
    pub active_flags: Vec<String>,
    #[serde(default)]
    pub pending_requests: Vec<PendingRequest>,
    #[serde(default)]
    pub child_active: bool,
    #[serde(default)]
    pub retrying: bool,
    pub error_kind: Option<String>,
    #[serde(default)]
    pub turn_start_observed: Option<bool>,
    #[serde(default)]
    pub parked_reason: Option<String>,
    #[serde(default)]
    pub resumes_at: Option<f64>,
    #[serde(default)]
    pub background: Background,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LegacyObs {
    pub has_transcript: bool,
    pub pty_idle: bool,
    pub semantic_idle: Option<bool>,
    pub activity_at: Option<f64>,
    pub input_at: Option<f64>,
    pub turn_ended_at: Option<f64>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InputDelivery {
    pub requested_at: f64,
    pub submitted_at: Option<f64>,
    pub local_command: bool,
    pub engine_started: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Inputs {
    pub spawned_at: f64,
    pub exited: bool,
    pub legacy: LegacyObs,
    pub presence: Option<PresenceObs>,
    pub hooks: HookEdges,
    pub relay: Option<RelaySnapshot>,
    pub turn_seq: u64,
    pub latest_start: Option<f64>,
    #[serde(default)]
    pub delivery: Option<InputDelivery>,
    pub background: Background,
    pub last_progress_at: Option<f64>,
    pub previous: Option<AgentState>,
    #[serde(default)]
    pub limit_menu: Option<LimitMenuRecord>,
    // A restart must re-observe the screen. The switch time is stored
    // separately; if an older brain dropped it, observation starts it anew.
    #[serde(skip)]
    pub limit_account_switch: Option<LimitAccountSwitch>,
    #[serde(default)]
    pub agy_osc: Option<crate::antigravity_osc::Event>,
    #[serde(default)]
    pub agy_interrupted_at: Option<f64>,
    #[serde(default)]
    pub agy_osc_opened: bool,
    #[serde(default)]
    pub agy_osc_overflow: bool,
}
fn newer(edge: Option<f64>, than: Option<f64>) -> bool {
    edge.is_some_and(|at| than.is_none_or(|other| at > other))
}
fn max_time(a: Option<f64>, b: Option<f64>) -> Option<f64> {
    a.into_iter().chain(b).max_by(f64::total_cmp)
}

pub(crate) fn wait_floor(input: &Inputs) -> f64 {
    [Some(input.spawned_at), input.latest_start, input.hooks.prompt_at,
        input.hooks.stop_at, input.hooks.failure_at, input.legacy.turn_ended_at]
        .into_iter().flatten().max_by(f64::total_cmp).unwrap_or(input.spawned_at)
}

/// Pure precedence/freshness function. `previous` preserves entered-at times and
/// supplies the working-to-idle debounce; source observations retain true times.
/// How long Claude's status file must stay non-waiting after an id-less
/// permission hook before the wait counts as settled.
const PRESENCE_SETTLE_SECS: f64 = 10.0;
/// The screen observer polls every two seconds; stale observations cannot
/// prove that the menu is still on screen if that worker stops or stalls.
const LIMIT_SCREEN_FRESH_SECS: f64 = 10.0;

pub fn derive(input: &Inputs, now: f64) -> AgentState {
    let hooks = &input.hooks;
    let presence = input.presence.as_ref();
    let relay = input.relay.as_ref();
    let (mut source, mut observed_at, version) = if let Some(r) = relay {
        (Source::Relay, r.observed_at, r.engine_version.clone())
    } else if let Some(p) = presence {
        (Source::Presence, p.observed_at, p.engine_version.clone())
    } else if let Some(at) = hooks.observed_at() {
        (Source::Hooks, at, None)
    } else {
        (
            Source::Pty,
            max_time(input.legacy.activity_at, input.legacy.turn_ended_at)
                .unwrap_or(input.spawned_at),
            None,
        )
    };
    let start = if source.engine_reported() && source != Source::Presence {
        input.latest_start
    } else {
        max_time(input.latest_start, input.legacy.input_at)
    };
    let mut last_turn = if let Some(r) = relay {
        r.last_turn.clone()
    } else if newer(hooks.failure_at, hooks.stop_at) {
        LastTurn {
            ended_at: hooks.failure_at,
            status: Some(TurnStatus::Failed),
        }
    } else if hooks.stop_at.is_some() {
        LastTurn {
            ended_at: hooks.stop_at,
            status: Some(TurnStatus::Completed),
        }
    } else {
        LastTurn {
            ended_at: input.legacy.turn_ended_at,
            status: input.legacy.turn_ended_at.map(|_| TurnStatus::Completed),
        }
    };
    if last_turn.ended_at.is_some() && last_turn.ended_at == input.agy_interrupted_at {
        last_turn.status = Some(TurnStatus::Interrupted);
    }
    if source == Source::Presence {
        if let Some(end) = presence.filter(|p| p.valid).and_then(|p| p.transcript_end.as_ref()) {
            if newer(end.ended_at, last_turn.ended_at) {
                last_turn = end.clone();
            }
        }
    }
    let wait_resolution = presence.filter(|p| p.valid).and_then(|p| p.wait_resolution.as_ref())
        .filter(|r| r.verified && r.at <= now && r.at > wait_floor(input)
            && presence.and_then(|p| p.transcript_evidence_path.as_ref()) == Some(&r.path));
    let hook_resolved = wait_resolution.is_some_and(|r| r.key.hook_at.is_some()
        && r.key.hook_at == hooks.waiting_at && newer(Some(r.at), hooks.waiting_at));
    let presence_resolved = wait_resolution.is_some_and(|r| r.key.presence_at.is_some()
        && r.key.presence_at == presence.and_then(|p| p.status_updated_at));
    let resumed_at = wait_resolution.filter(|_| hook_resolved || presence_resolved).map(|r| r.at);
    let mut detail = Detail::default();
    let mut entered = observed_at;
    // A cached presence file predates a submitted prompt even when we just
    // reread it. Hold the delivery gap until the engine changes status, with a
    // bounded escape if the prompt was dropped. Poll timestamps are not edges.
    let presence_input_pending = presence.is_some_and(|p| {
        p.valid
            && p.status != PresenceStatus::Unknown
            && newer(start, p.status_updated_at)
            && newer(input.latest_start.or(start), max_time(hooks.prompt_at, last_turn.ended_at))
            && start.is_some_and(|at| now - at < 10.0)
    });
    // Accepted PTY input (latest_start) can expire without starting a turn.
    // An actual unmatched hook prompt cannot: an old idle/wait status stays
    // older regardless of how often its file is reread or rewritten. A newer
    // engine status edge still handles interruption without a Stop hook.
    let presence_behind_hook = relay.is_none()
        && newer(hooks.prompt_at, last_turn.ended_at)
        && presence.is_some_and(|p| newer(hooks.prompt_at, p.status_updated_at));
    let confirmed_hook_open = relay.is_none() && newer(hooks.prompt_at, last_turn.ended_at);
    let unverified_error = confirmed_hook_open && presence.is_some_and(|p|
        p.status == PresenceStatus::Idle && p.transcript_error.is_some() && p.transcript_end.is_none());
    // A relay heartbeat is a receipt time, not evidence that queued PTY input
    // reached the engine. Hold until a real turn edge, with a bounded escape
    // for empty Enter, menu input, or a swallowed prompt.
    let relay_input_pending = relay.is_some_and(|r| {
        newer(start, max_time(r.turn_started_at, r.last_turn.ended_at))
            && start.is_some_and(|at| now - at < 15.0)
    });
    let delivery_pending = input.delivery.as_ref().is_some_and(|d| !d.engine_started
        && !last_turn.ended_at.is_some_and(|end| end >= d.requested_at)
        && now - d.submitted_at.unwrap_or(d.requested_at) < 15.0);
    let no_turn_candidate = input.legacy.pty_idle && input.delivery.as_ref().is_some_and(|d|
        !d.engine_started && d.submitted_at.is_some_and(|at| now - at >= 15.0));
    let state = if input.exited {
        entered = now;
        State::Exited
    } else if !source.engine_reported()
        && !input.legacy.has_transcript
        && now - input.spawned_at < 120.0
    {
        entered = input.spawned_at;
        State::Starting
    } else if presence.is_some_and(|p| !p.valid || p.status == PresenceStatus::Unknown)
        || relay.is_some_and(|r| !r.backend_connected || now - r.observed_at > 90.0)
    {
        entered = relay
            .filter(|r| r.backend_connected)
            .map_or(observed_at, |r| r.observed_at + 90.0);
        State::Unknown
    } else if presence_input_pending || relay_input_pending || (source.engine_reported() && delivery_pending) {
        entered = start.unwrap_or(observed_at);
        State::Working
    } else if source.engine_reported() {
        let pending = relay.and_then(|r| {
            r.pending_requests.iter().find(|p| {
                matches!(
                    p.kind,
                    RequestKind::Approval | RequestKind::UserInput | RequestKind::Elicitation
                )
            })
        });
        let flag = relay.and_then(|r| {
            r.active_flags
                .iter()
                .find(|f| matches!(f.as_str(), "waitingOnApproval" | "waitingOnUserInput"))
        });
        // Claude 2.1.318 permission hooks can arrive without `tool_use_id`, and a
        // long turn hides the boundary the transcript proof needs. The engine's
        // own status file is the dialog's other witness: a real prompt shows as
        // waiting there. A status written after the hook that has stayed
        // non-waiting for PRESENCE_SETTLE_SECS ends the id-less wait.
        let presence_settled = hooks.waiting_tool_id.is_none()
            && crate::claude_wait::is_permission(hooks.waiting_for.as_deref())
            && presence.is_some_and(|p| {
                p.valid
                    && matches!(p.status, PresenceStatus::Busy | PresenceStatus::Idle)
                    && newer(p.status_updated_at, hooks.waiting_at)
                    && p.status_updated_at
                        .is_some_and(|at| p.observed_at - at >= PRESENCE_SETTLE_SECS)
            });
        let hook_wait = !hook_resolved && !presence_settled
            && hooks.waiting_for.as_deref() != Some("idle_prompt") && newer(
            hooks.waiting_at,
            max_time(start, last_turn.ended_at),
        );
        if pending.is_some()
            || flag.is_some()
            || hook_wait
            || presence.is_some_and(|p| p.status == PresenceStatus::Waiting && !presence_resolved
                && !newer(max_time(hooks.prompt_at, last_turn.ended_at), p.status_updated_at))
        {
            detail.waiting_for = pending
                .map(|p| format!("{:?}", p.kind))
                .or_else(|| flag.cloned())
                .or_else(|| {
                    if hook_wait {
                        hooks.waiting_for.clone()
                    } else {
                        presence.and_then(|p| p.waiting_for.clone())
                    }
                });
            detail.open_tool = if hook_wait {
                hooks.open_tool.clone()
            } else {
                None
            };
            entered = pending
                .map(|p| p.since)
                .or(if hook_wait { hooks.waiting_at } else { None })
                .or_else(|| presence.and_then(|p| p.status_updated_at))
                .unwrap_or(observed_at);
            State::WaitingOnHuman
        } else if (last_turn.status == Some(TurnStatus::Failed)
            && !newer(start, last_turn.ended_at))
            || relay.is_some_and(|r| {
                r.foreground == RelayStatus::SystemError && !newer(start, Some(r.observed_at))
            })
            || presence.is_some_and(|p| {
                p.status == PresenceStatus::Idle
                    && p.transcript_error.is_some()
                    // Legacy engines without any temporal lifecycle evidence
                    // retain their error hint. Once edges exist, only the
                    // merged, timestamped LastTurn can date a failure.
                    && start.is_none() && last_turn.ended_at.is_none()
            })
        {
            if let Some(relay) = relay {
                detail.error_kind = relay.error_kind.clone();
                detail.turn_start_observed = relay.turn_start_observed;
                detail.resumes_at = relay.resumes_at;
            } else if hooks.failure_at.is_some() && hooks.failure_at == last_turn.ended_at {
                detail.error_kind = hooks.error_kind.clone();
                detail.resumes_at = hooks.resumes_at;
            } else {
                detail.error_kind = presence.and_then(|p| p.transcript_error.clone());
            }
            if detail.turn_start_observed == Some(true) && matches!(detail.error_kind.as_deref(), Some("usageLimitExceeded" | "usage_limit_exceeded" | "accounts_unavailable" | "owner_account_unavailable")) {
                detail.parked_reason = detail.error_kind.clone();
            }
            entered = last_turn.ended_at.unwrap_or(observed_at);
            State::Errored
        } else if unverified_error {
            detail.error_kind = Some("unverified_transcript_error".into());
            State::Unknown
        } else {
            let open = if hooks.prompt_at.is_some() {
                newer(start, last_turn.ended_at)
            } else {
                presence
                    .and_then(|p| p.main_turn_open)
                    .unwrap_or(input.legacy.semantic_idle != Some(true))
            };
            let pending_input = relay.is_none() && !no_turn_candidate && newer(start, Some(observed_at));
            if pending_input
                || (newer(resumed_at, last_turn.ended_at) && presence.is_some_and(|p|
                    matches!(p.status, PresenceStatus::Waiting | PresenceStatus::Idle)
                        && newer(resumed_at, p.status_updated_at)))
                || (presence_behind_hook && presence.is_some_and(|p|
                    matches!(p.status, PresenceStatus::Idle | PresenceStatus::Waiting | PresenceStatus::Shell)))
                || relay.is_some_and(|r| r.foreground == RelayStatus::Active)
                || presence.is_some_and(|p| p.status == PresenceStatus::Busy && open)
                || (source == Source::Hooks && !no_turn_candidate && newer(start, last_turn.ended_at))
            {
                if relay.is_some_and(|r| r.retrying) {
                    detail.retrying = Some(true);
                }
                entered = max_time(start, resumed_at).unwrap_or(observed_at);
                State::Working
            } else if presence
                .is_some_and(|p| matches!(p.status, PresenceStatus::Busy | PresenceStatus::Shell))
                || relay.is_some_and(|r| r.child_active || !input.background.jobs.is_empty())
                || (source == Source::Hooks && !input.background.jobs.is_empty())
            {
                State::WorkingBackground
            } else {
                entered = presence
                    .and_then(|p| p.status_updated_at)
                    .or(last_turn.ended_at)
                    .unwrap_or(observed_at);
                State::Idle
            }
        }
    } else if input.legacy.semantic_idle.unwrap_or(input.legacy.pty_idle) {
        entered = input
            .legacy
            .turn_ended_at
            .or_else(|| input.legacy.activity_at.map(|at| at + 2.0))
            .unwrap_or(input.spawned_at);
        State::Idle
    } else {
        entered = start
            .or(input.legacy.activity_at)
            .unwrap_or(input.spawned_at);
        State::Working
    };
    let mut state = state;
    if !input.exited && !input.agy_osc_overflow {
        if let Some(osc) = input.agy_osc.as_ref() {
            let hook_end = max_time(input.hooks.stop_at, input.hooks.failure_at);
            if osc.state == "idle" && input.agy_interrupted_at == Some(osc.at)
                && !newer(input.latest_start, Some(osc.at)) && !newer(hook_end, Some(osc.at)) {
                state = State::Idle;
                entered = osc.at;
            } else if osc.state == "blocked" && !newer(input.latest_start, Some(osc.at)) {
                state = State::WaitingOnHuman;
                entered = osc.at;
            } else if osc.state == "error" && !newer(input.latest_start, Some(osc.at)) {
                state = State::Errored;
                entered = osc.at;
            }
        }
    }
    if !input.exited && !input.agy_osc_overflow {
        if let Some(osc) = input.agy_osc.as_ref().filter(|o| !newer(input.hooks.stop_at, Some(o.at)) && !newer(input.hooks.failure_at, Some(o.at))) {
            if osc.state == "blocked" && osc.kind.as_deref() == Some("auth") && now - osc.at >= 15.0 {
                state = State::Errored;
                entered = osc.at + 15.0;
                detail.error_kind = Some("auth".into());
            }
        }
    }
    if let Some(old) = &input.previous {
        if state == State::Idle && old.state == State::Working && now - entered < 1.5
            && input.agy_interrupted_at != Some(entered) {
            state = State::Working;
            entered = old.since;
        } else if old.state == state && old.source == source {
            entered = old.since;
        }
    }
    if let Some(switch) = input.limit_account_switch.as_ref().filter(|switch|
        !input.exited && input.turn_seq == switch.turn_seq && now - switch.at >= 1800.0
            && switch.observed_at <= now && now - switch.observed_at <= LIMIT_SCREEN_FRESH_SECS)
    {
        state = State::WaitingOnHuman;
        entered = switch.at + 1800.0;
        detail.waiting_for = Some("rate_limit_after_account_switch".into());
        source = Source::Screen;
        observed_at = switch.observed_at;
    }
    let progress = max_time(input.last_progress_at, start).unwrap_or(input.spawned_at);
    let stalled_since =
        if matches!(state, State::Working | State::WorkingBackground) && now - progress >= 900.0 {
            Some(progress + 900.0)
        } else {
            None
        };
    if source.engine_reported() {
        if let Some(delivery) = input.delivery.as_ref().filter(|d| !d.engine_started) {
            let completed = last_turn.ended_at.is_some_and(|end| end >= delivery.requested_at);
            if !completed {
                let no_turn = delivery.submitted_at.filter(|at| now - at >= 15.0)
                    .filter(|_| input.legacy.pty_idle && state == State::Idle);
                if let Some(at) = no_turn { detail.no_turn_at = Some(at + 15.0); }
                else { detail.input_pending = Some(true); }
            }
        }
    }
    if state == State::Unknown && confirmed_hook_open {
        detail.confirmed_turn_open = Some(true);
    }
    if state == State::WaitingOnHuman && source == Source::Presence
        && detail.waiting_for.as_deref() == Some("dialog open") {
        detail.dialog_visible = Some(true);
    }
    if let Some(menu) = input.limit_menu.as_ref()
        .filter(|m| state != State::Exited && m.turn_seq == input.turn_seq)
    {
        detail.limit_menu = Some(menu.outcome.as_str().into());
        detail.limit_menu_at = Some(menu.at);
    }
    let engine_turn_started_at = if source == Source::Relay {
        relay.and_then(|r| r.turn_started_at)
    } else if matches!(source, Source::Hooks | Source::Presence) {
        hooks.prompt_at
    } else {
        None
    };
    if !input.exited {
        if let Some(reason @ ("usageLimitExceeded" | "usage_limit_exceeded" | "accounts_unavailable" | "owner_account_unavailable"))
            = relay.and_then(|r| r.parked_reason.as_deref()) {
            detail.parked_reason = Some(reason.into());
            detail.resumes_at = relay.and_then(|r| r.resumes_at);
        }
    }
    AgentState {
        state,
        since: entered.min(now),
        detail,
        source,
        observed_at,
        engine_version: version,
        turn_seq: input.turn_seq,
        // Publish stable event time, not the wall-clock conversion of a legacy
        // Instant on each read (which would churn diffs and evidence hashes).
        latest_start_at: max_time(input.latest_start, relay.and_then(|r| r.turn_started_at)),
        engine_turn_started_at,
        last_turn,
        background: input.background.clone(),
        stalled_since,
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum HookEvent {
    UserPromptSubmit,
    Stop,
    StopFailure,
    PermissionRequest,
    Notification,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct HookPayload {
    pub observed_at: Option<f64>,
    pub prompt_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub tool_use_id: Option<String>,
    // Accepted adapter metadata; not published as session state.
    pub source: Option<String>,
    pub stop_hook_active: Option<bool>,
    pub last_assistant_message: Option<String>,
    pub error_details: Option<String>,
    pub continuing: bool,
    pub transcript_path: Option<String>,
    pub waiting_for: Option<String>,
    pub error_kind: Option<String>,
    pub resumes_at: Option<f64>,
    pub tool_name: Option<String>,
    pub notification_type: Option<String>,
    pub background: Option<Background>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Report {
    Hook {
        event: HookEvent,
        #[serde(default)]
        payload: HookPayload,
    },
    Snapshot {
        epoch: String,
        seq: u64,
        snapshot: RelaySnapshot,
    },
}
#[derive(Default, Debug)]
pub struct Applied {
    pub accepted: bool,
    pub started: bool,
    pub ended: bool,
    pub refresh_rollout: bool,
    pub transcript_path: Option<String>,
}
pub type AgentStateCell = Arc<Mutex<StateCell>>;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StateCell {
    /// Non-passive input from the viewer attach stream. Unlike the recovery
    /// timestamp this excludes keys sent by agents. Retain it across adoption.
    #[serde(default)]
    pub(crate) owner_typed: bool,
    /// Rebuilt from recovery policy/receipts each tick, never restored as intent.
    #[serde(skip)]
    pub(crate) codex_recovery_pending: Option<crate::codex_recovery::PendingRecovery>,
    #[serde(default)]
    pub antigravity_order: Option<crate::antigravity_provenance::Order>,
    #[serde(default)]
    pub antigravity_executable: Option<crate::antigravity_provenance::Executable>,
    pub child_start_time: Option<u64>,
    pub inputs: Inputs,
    epoch: Option<String>,
    seq: u64,
    retired_epochs: BTreeSet<String>,
    prompt_ids: VecDeque<String>,
    pending_starts: u64,
    #[serde(skip)]
    published: Option<AgentState>,
}
impl StateCell {
    pub fn new(now: f64, child_start_time: Option<u64>) -> Self {
        Self {
            owner_typed: false,
            codex_recovery_pending: None,
            child_start_time,
            antigravity_order: None,
            antigravity_executable: None,
            inputs: Inputs {
                spawned_at: now,
                exited: false,
                legacy: LegacyObs::default(),
                presence: None,
                hooks: HookEdges::default(),
                relay: None,
                turn_seq: 0,
                latest_start: None,
                delivery: None,
                background: Background::default(),
                last_progress_at: None,
                previous: None,
                limit_menu: None,
                limit_account_switch: None,
                agy_osc: None, agy_interrupted_at: None, agy_osc_opened: false, agy_osc_overflow: false,
            },
            epoch: None,
            seq: 0,
            retired_epochs: BTreeSet::new(),
            prompt_ids: VecDeque::new(),
            pending_starts: 0,
            published: None,
        }
    }
    pub fn for_process(pid: libc::pid_t) -> AgentStateCell {
        Arc::new(Mutex::new(Self::new(
            unix_now(),
            crate::adopt::proc_starttime(pid).ok(),
        )))
    }
    pub fn note_input(&mut self, now: f64) {
        self.inputs.turn_seq = self.inputs.turn_seq.saturating_add(1);
        self.pending_starts = self.pending_starts.saturating_add(1);
        self.inputs.latest_start = Some(now);
        self.inputs.delivery = Some(InputDelivery { requested_at: now, submitted_at: None,
            local_command: false, engine_started: false });
    }
    pub fn note_command(&mut self, now: f64) {
        self.inputs.delivery = Some(InputDelivery { requested_at: now, submitted_at: None,
            local_command: true, engine_started: false });
    }
    pub fn note_submitted(&mut self, token: f64, now: f64) {
        if let Some(delivery) = self.inputs.delivery.as_mut().filter(|d| d.requested_at == token) {
            delivery.submitted_at = Some(now);
        }
    }
    fn engine_starts(&mut self, count: u64, at: f64) {
        if let Some(delivery) = self.inputs.delivery.as_mut().filter(|d| at >= d.requested_at) {
            delivery.engine_started = true;
        }
        let covered = self.pending_starts.min(count);
        self.pending_starts -= covered;
        self.inputs.turn_seq = self.inputs.turn_seq.saturating_add(count - covered);
        self.inputs.latest_start = max_time(self.inputs.latest_start, Some(at));
    }
    /// OSC is observed only on this session's PTY; it never binds identity.
    /// Hook reports remain authoritative for identity and can supersede it.
    pub fn apply_agy_osc(&mut self, overflow: bool, events: Vec<crate::antigravity_osc::Event>) {
        if overflow {
            // The retained suffix has a gap in its history. Discard it and
            // fall back to authenticated hooks/transcript until a fresh edge.
            self.inputs.agy_osc_overflow = true;
            self.inputs.agy_osc = None;
            self.inputs.agy_interrupted_at = None;
            self.inputs.agy_osc_opened = false;
            return;
        }
        for event in events {
            let at = event.at;
            if at < self.inputs.spawned_at || self.inputs.agy_osc.as_ref().is_some_and(|old| old.at >= at) { continue; }
            self.inputs.agy_osc_overflow = false;
            let ended = max_time(self.inputs.hooks.stop_at, self.inputs.hooks.failure_at);
            let open = newer(self.inputs.hooks.prompt_at, ended);
            let report = match event.state.as_str() {
                "working" => {
                    self.inputs.hooks.waiting_at = None;
                    if !open {
                        self.inputs.agy_osc_opened = true;
                        Some((HookEvent::UserPromptSubmit, HookPayload::default()))
                    } else { None }
                }
                "done" | "idle" if open => {
                    self.inputs.hooks.waiting_at = None;
                    if event.state == "idle" { self.inputs.agy_interrupted_at = Some(at); }
                    self.inputs.agy_osc_opened = false;
                    Some((HookEvent::Stop, HookPayload::default()))
                }
                "idle" | "done" => { self.inputs.hooks.waiting_at = None; None },
                "blocked" => Some((HookEvent::Notification, HookPayload {
                    notification_type: Some("permission_prompt".into()),
                    waiting_for: event.kind.clone().or_else(|| Some("permission".into())),
                    ..Default::default()
                })),
                "error" => {
                    self.inputs.hooks.waiting_at = None;
                    self.inputs.agy_osc_opened = false;
                    let message = event.message.clone().unwrap_or_else(|| "antigravity_error".into());
                    Some((HookEvent::StopFailure, HookPayload { error_kind: Some(if message.contains("429") { "rate_limit".into() } else { message }), ..Default::default() }))
                }
                _ => None,
            };
            if let Some((event, payload)) = report { let _ = self.apply(Report::Hook { event, payload }, at); }
            self.inputs.agy_osc = Some(event);
        }
    }
    pub fn apply_agy_prompt(&mut self, now: f64) -> Result<Applied, String> {
        self.clear_agy_osc_overflow();
        let open = newer(self.inputs.hooks.prompt_at, max_time(self.inputs.hooks.stop_at, self.inputs.hooks.failure_at));
        if self.inputs.agy_osc_opened && open {
            self.inputs.agy_osc_opened = false;
            self.inputs.hooks.prompt_at = Some(now);
            self.inputs.latest_start = Some(now);
            return Ok(Applied { accepted: true, ..Default::default() });
        }
        self.apply(Report::Hook { event: HookEvent::UserPromptSubmit, payload: HookPayload::default() }, now)
    }
    /// Called only after an authenticated AGY prompt or Stop hook.
    pub fn clear_agy_osc_overflow(&mut self) {
        self.inputs.agy_osc_overflow = false;
    }
    pub fn recompute(&mut self, now: f64) -> AgentState {
        let mut state = derive(&self.inputs, now);
        if let Some(pending) = &self.codex_recovery_pending { pending.annotate(&mut state, now); }
        self.inputs.previous = Some(state.clone());
        state
    }
    /// Keep the daemon's accepted-input counter separate from the relay's
    /// engine-start counter, captured under the same state-cell lock.
    pub(crate) fn recovery_snapshot(&mut self, now: f64, transcript: Option<&str>) -> (AgentState, Option<u64>) {
        let agent = self.recompute(now);
        let relay_turn_seq = self.inputs.relay.as_ref().filter(|relay|
            agent.source == Source::Relay && transcript.is_some()
                && relay.transcript_path.as_deref() == transcript
                && relay.last_turn == agent.last_turn
                && relay.error_kind == agent.detail.error_kind
        ).map(|relay| relay.turn_seq);
        (agent, relay_turn_seq)
    }
    pub fn apply(&mut self, report: Report, now: f64) -> Result<Applied, String> {
        validate_report_bounds(&report)?;
        let mut applied = Applied::default();
        match report {
            Report::Snapshot {
                epoch,
                seq,
                mut snapshot,
            } => {
                let epoch = uuid::Uuid::parse_str(&epoch)
                    .map_err(|_| "epoch must be a UUID".to_string())?
                    .to_string();
                if self.retired_epochs.contains(&epoch)
                    || (self.epoch.as_ref() == Some(&epoch) && seq <= self.seq)
                {
                    return Ok(applied);
                }
                let same_epoch = self.epoch.as_ref() == Some(&epoch);
                if !same_epoch
                    && self.epoch.is_some()
                    && self.retired_epochs.len() >= MAX_RETIRED_EPOCHS
                {
                    return Err("relay epoch history is full; restart the session before another relay epoch".into());
                }
                let prior = self.inputs.relay.as_ref();
                let prior_turns = if same_epoch {
                    prior.map_or(0, |r| r.turn_seq)
                } else {
                    0
                };
                if snapshot.turn_seq < prior_turns {
                    return Err("turn_seq regressed within relay epoch".into());
                }
                validate_time(snapshot.turn_started_at, now)?;
                validate_time(snapshot.last_turn.ended_at, now)?;
                for pending in &snapshot.pending_requests {
                    validate_time(Some(pending.since), now)?;
                }
                validate_background(&snapshot.background, now)?;
                let starts = snapshot.turn_seq - prior_turns;
                applied.started = starts > 0;
                applied.ended = snapshot.last_turn.ended_at.is_some()
                    && !newer(snapshot.turn_started_at, snapshot.last_turn.ended_at)
                    && (!same_epoch || prior.is_none_or(|r| r.last_turn != snapshot.last_turn));
                applied.refresh_rollout = applied.started || applied.ended
                    || prior.is_none_or(|r| r.transcript_path != snapshot.transcript_path);
                let at = snapshot.turn_started_at.unwrap_or_else(|| {
                    if snapshot.foreground == RelayStatus::Active {
                        now
                    } else {
                        snapshot.last_turn.ended_at.unwrap_or(now)
                    }
                });
                if starts > 0 {
                    // Relay event time is often whole seconds. A newly observed
                    // start covers an accepted input in that second; an unchanged
                    // old completion must never receive this rounding allowance.
                    if self.pending_starts > 0 && starts >= self.pending_starts
                        && self.inputs.latest_start.is_some_and(|input| input > at && input.floor() == at.floor()) {
                        self.inputs.latest_start = Some(at);
                    }
                    if let Some(delivery) = self.inputs.delivery.as_mut()
                        .filter(|d| at.floor() >= d.requested_at.floor()) {
                        delivery.engine_started = true;
                    }
                    self.engine_starts(starts, at);
                }
                if !same_epoch {
                    if let Some(old) = self.epoch.replace(epoch) {
                        self.retired_epochs.insert(old);
                    }
                }
                self.seq = seq;
                snapshot.observed_at = now;
                for job in &mut snapshot.background.jobs {
                    if job.kind == JobKind::Terminal {
                        job.wakes_agent = false;
                    }
                }
                self.inputs
                    .background
                    .update(snapshot.background.clone(), now);
                self.inputs.relay = Some(snapshot);
            }
            Report::Hook { event, payload } => {
                let at = payload.observed_at.unwrap_or(now);
                validate_time(Some(at), now)?;
                // Detached hook children may outlive the process incarnation.
                if at < self.inputs.spawned_at || payload.agent_id.is_some() {
                    return Ok(applied);
                }
                validate_time(payload.resumes_at, f64::MAX)?;
                if let Some(bg) = &payload.background {
                    validate_background(bg, now)?;
                }
                match event {
                    HookEvent::UserPromptSubmit => {
                        if !newer(Some(at), self.inputs.hooks.prompt_at)
                            || payload
                                .prompt_id
                                .as_ref()
                                .is_some_and(|id| self.prompt_ids.contains(id))
                        {
                            return Ok(applied);
                        }
                        if let Some(id) = payload.prompt_id {
                            if self.prompt_ids.len() == MAX_PROMPT_IDS {
                                self.prompt_ids.pop_front();
                            }
                            self.prompt_ids.push_back(id);
                        }
                        self.inputs.hooks.prompt_at = Some(at);
                        self.engine_starts(1, at);
                        applied.started = !newer(
                            max_time(self.inputs.hooks.stop_at, self.inputs.hooks.failure_at),
                            Some(at),
                        );
                    }
                    HookEvent::Stop | HookEvent::StopFailure => {
                        let ended =
                            max_time(self.inputs.hooks.stop_at, self.inputs.hooks.failure_at);
                        if !newer(Some(at), ended) {
                            return Ok(applied);
                        }
                        if matches!(event, HookEvent::StopFailure) {
                            self.inputs.hooks.failure_at = Some(at);
                            self.inputs.hooks.error_kind = payload.error_kind;
                            self.inputs.hooks.resumes_at = payload.resumes_at;
                        } else {
                            self.inputs.hooks.stop_at = Some(at);
                        }
                        applied.ended = !newer(self.inputs.latest_start, Some(at));
                        if payload.continuing && applied.ended {
                            self.engine_starts(1, at + 0.000001);
                            self.inputs.hooks.prompt_at = Some(at + 0.000001);
                            self.inputs.latest_start = self.inputs.hooks.prompt_at;
                            applied.started = true;
                            applied.ended = false;
                        }
                    }
                    HookEvent::PermissionRequest | HookEvent::Notification => {
                        if matches!(event, HookEvent::Notification)
                            && !matches!(
                                payload.notification_type.as_deref(),
                                Some("permission_prompt" | "elicitation_dialog")
                            )
                        {
                            return Ok(applied);
                        }
                        if !newer(Some(at), self.inputs.hooks.waiting_at) {
                            return Ok(applied);
                        }
                        self.inputs.hooks.waiting_at = Some(at);
                        self.inputs.hooks.waiting_tool_id = payload.tool_use_id;
                        self.inputs.hooks.waiting_for = payload
                            .waiting_for
                            .or(payload.notification_type)
                            .or_else(|| Some("permission".into()));
                        self.inputs.hooks.open_tool = payload.tool_name;
                    }
                }
                if let Some(bg) = payload.background {
                    if !newer(self.inputs.background.observed_at, Some(at)) {
                        self.inputs.background.update(bg, at);
                    }
                }
                if !matches!(event, HookEvent::PermissionRequest | HookEvent::Notification)
                    && !newer(self.inputs.latest_start, Some(at)) {
                    applied.transcript_path = payload.transcript_path;
                }
            }
        }
        applied.accepted = true;
        Ok(applied)
    }
}
const MAX_PROMPT_IDS: usize = 256;
const MAX_RETIRED_EPOCHS: usize = 64;
const MAX_TEXT_BYTES: usize = 4096;
const MAX_ID_BYTES: usize = 256;
const MAX_BACKGROUND_ENTRIES: usize = 256;

fn bounded(text: Option<&str>, cap: usize, field: &str) -> Result<(), String> {
    if text.is_some_and(|text| text.len() > cap) {
        Err(format!("{field} exceeds {cap} UTF-8 bytes"))
    } else {
        Ok(())
    }
}
fn background_bounds(bg: &Background) -> Result<(), String> {
    if bg.jobs.len() > MAX_BACKGROUND_ENTRIES
        || bg.crons.len() > MAX_BACKGROUND_ENTRIES
        || bg.ended.len() > 10
    {
        return Err("background exceeds 256 jobs/crons or 10 ended jobs".into());
    }
    for job in &bg.jobs {
        bounded(Some(&job.id), MAX_ID_BYTES, "job id")?;
        bounded(Some(&job.label), MAX_TEXT_BYTES, "job label")?;
    }
    for cron in &bg.crons {
        bounded(Some(&cron.id), MAX_ID_BYTES, "cron id")?;
        bounded(Some(&cron.schedule), MAX_TEXT_BYTES, "cron schedule")?;
    }
    for job in &bg.ended {
        bounded(Some(&job.id), MAX_ID_BYTES, "ended job id")?;
        bounded(Some(&job.label), MAX_TEXT_BYTES, "ended job label")?;
    }
    Ok(())
}
fn validate_report_bounds(report: &Report) -> Result<(), String> {
    match report {
        Report::Hook { payload, .. } => {
            bounded(payload.prompt_id.as_deref(), MAX_ID_BYTES, "prompt_id")?;
            bounded(payload.source.as_deref(), MAX_ID_BYTES, "source")?;
            bounded(payload.session_id.as_deref(), MAX_ID_BYTES, "session_id")?;
            bounded(payload.agent_id.as_deref(), MAX_ID_BYTES, "agent_id")?;
            bounded(payload.tool_use_id.as_deref(), MAX_ID_BYTES, "tool_use_id")?;
            for (field, text) in [
                ("transcript_path", &payload.transcript_path),
                ("waiting_for", &payload.waiting_for),
                ("error_kind", &payload.error_kind),
                ("tool_name", &payload.tool_name),
                ("notification_type", &payload.notification_type),
                ("last_assistant_message", &payload.last_assistant_message),
                ("error_details", &payload.error_details),
            ] {
                bounded(text.as_deref(), MAX_TEXT_BYTES, field)?;
            }
            if let Some(bg) = &payload.background {
                background_bounds(bg)?;
            }
        }
        Report::Snapshot {
            epoch, snapshot, ..
        } => {
            bounded(Some(epoch), 36, "epoch")?;
            bounded(
                snapshot.engine_version.as_deref(),
                MAX_ID_BYTES,
                "engine_version",
            )?;
            bounded(snapshot.error_kind.as_deref(), MAX_TEXT_BYTES, "error_kind")?;
            bounded(snapshot.parked_reason.as_deref(), MAX_TEXT_BYTES, "parked_reason")?;
            if snapshot.resumes_at.is_some_and(|at| !at.is_finite() || at <= 0.0) {
                return Err("invalid relay resumes_at".into());
            }
            bounded(snapshot.transcript_path.as_deref(), MAX_TEXT_BYTES, "transcript_path")?;
            if snapshot.active_flags.len() > 16 || snapshot.pending_requests.len() > 256 {
                return Err("snapshot exceeds 16 active flags or 256 pending requests".into());
            }
            for flag in &snapshot.active_flags {
                bounded(Some(flag), MAX_ID_BYTES, "active flag")?;
            }
            background_bounds(&snapshot.background)?;
        }
    }
    Ok(())
}

fn validate_time(at: Option<f64>, now: f64) -> Result<(), String> {
    if at.is_some_and(|at| !at.is_finite() || at < 0.0 || at > now + 5.0) {
        Err("timestamps must be finite Unix seconds, no more than 5 seconds in the future".into())
    } else {
        Ok(())
    }
}
fn validate_background(bg: &Background, now: f64) -> Result<(), String> {
    for job in &bg.jobs {
        validate_time(Some(job.first_seen_at), now)?;
        if job.cpu.is_some_and(|cpu| !cpu.is_finite() || cpu < 0.0) {
            return Err("cpu must be a nonnegative percentage".into());
        }
    }
    for job in &bg.ended {
        validate_time(Some(job.ended_at), now)?;
    }
    Ok(())
}

pub fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
fn instant_unix(at: Instant) -> f64 {
    static ANCHOR: OnceLock<(Instant, f64)> = OnceLock::new();
    let (mono, wall) = *ANCHOR.get_or_init(|| (Instant::now(), unix_now()));
    if at >= mono {
        wall + at.duration_since(mono).as_secs_f64()
    } else {
        wall - mono.duration_since(at).as_secs_f64()
    }
}
fn legacy(session: &DaemonSession) -> LegacyObs {
    let activity = *session
        .last_activity_at
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let input = *session
        .last_input_at
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let end = *session
        .last_turn_end_at
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    LegacyObs {
        has_transcript: session.transcript_path.is_some(),
        pty_idle: activity.is_none_or(|at| at.elapsed() >= Duration::from_secs(2)),
        semantic_idle: end.map(|end| input.is_none_or(|input| end >= input)),
        activity_at: activity.map(instant_unix),
        input_at: input.map(instant_unix),
        turn_ended_at: end.map(instant_unix),
    }
}
pub fn current(session: &DaemonSession) -> AgentState {
    let legacy = legacy(session);
    let mut cell = session
        .agent_state
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if session.session_type == "antigravity" {
        let (overflow, events) = session.fanout.take_agy_osc();
        cell.apply_agy_osc(overflow, events);
    }
    cell.inputs.legacy = legacy;
    cell.inputs.exited = session.last_exit.kernel_set();
    if cell.codex_recovery_pending.as_ref().is_some_and(|p| !p.matches_transcript(session.transcript_path.as_deref())) {
        cell.codex_recovery_pending = None;
    }
    check_presence_binding(&mut cell.inputs, session.transcript_path.as_deref());
    cell.recompute(unix_now())
}
pub(crate) fn current_recovery_snapshot(session: &DaemonSession) -> (AgentState, Option<u64>) {
    let legacy = legacy(session);
    let mut cell = session.agent_state.lock().unwrap_or_else(|p| p.into_inner());
    if session.session_type == "antigravity" {
        let (overflow, events) = session.fanout.take_agy_osc();
        cell.apply_agy_osc(overflow, events);
    }
    cell.inputs.legacy = legacy;
    cell.inputs.exited = session.last_exit.kernel_set();
    check_presence_binding(&mut cell.inputs, session.transcript_path.as_deref());
    cell.recovery_snapshot(unix_now(), session.transcript_path.as_deref())
}
pub(crate) fn check_presence_binding(inputs: &mut Inputs, transcript: Option<&str>) {
    if let Some(presence) = &mut inputs.presence {
        if presence.valid && !presence.matches_transcript(transcript.map(std::path::Path::new)) {
            presence.valid = false;
            presence.observed_at = unix_now();
        }
    }
}
/// Read-only observation for operator previews: do not update debounce state,
/// the publisher, or the persisted agent-state cache.
pub fn read_only(session: &DaemonSession) -> AgentState {
    let (mut inputs, pending) = {
        let mut cell = session.agent_state.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if session.session_type == "antigravity" {
            let mut tracker = session.fanout.agy_osc_snapshot();
            let (overflow, events) = tracker.take();
            cell.apply_agy_osc(overflow, events);
        }
        (cell.inputs, cell.codex_recovery_pending
            .filter(|p| p.matches_transcript(session.transcript_path.as_deref())))
    };
    inputs.legacy = legacy(session);
    inputs.exited = session.last_exit.kernel_set();
    check_presence_binding(&mut inputs, session.transcript_path.as_deref());
    let now = unix_now();
    let mut state = derive(&inputs, now);
    if let Some(pending) = pending { pending.annotate(&mut state, now); }
    state
}
/// The tick is the only publisher. Reports coalesce a latest value per session;
/// the bounded drain leaves room for unrelated lifecycle diffs in the watcher.
const MAX_STATE_DIFFS_PER_TICK: usize = crate::manifest::MANIFEST_WATCH_BUFFER / 4;
const PERSIST_INTERVAL: Duration = Duration::from_secs(5);
/// A sidecar whose only change is source-poll freshness (`observed_at` on
/// presence, relay and background) is rewritten at most this often (#109).
/// Presence polls bump it every few seconds for every session, which made
/// every 5 s tick a full ~400 KB fsynced rewrite (~6.6 GB/day on cm-sessions
/// with 79 sessions). Any other change still persists on the next tick, and
/// a checked restart flush always writes current values. 30 s keeps a crash
/// restore inside the relay's 90 s staleness window.
const HEARTBEAT_PERSIST_INTERVAL: Duration = Duration::from_secs(30);
#[derive(Default)]
struct Publisher {
    started: bool,
    pending: BTreeMap<String, (AgentStateCell, AgentState)>,
    order: VecDeque<String>,
}
#[derive(Default)]
struct Persistence {
    last_attempt: Option<Instant>,
    saved: Option<String>,
    /// `saved` with poll freshness blanked; see `HEARTBEAT_PERSIST_INTERVAL`.
    saved_facts: Option<String>,
    last_write: Option<Instant>,
}
#[derive(Default)]
pub struct Runtime {
    publisher: Mutex<Publisher>,
    presence: Mutex<crate::claude_presence::Reader>,
    // Lock order is persistence gate -> DaemonState. Disk writes keep only the
    // gate; a checked restart waits outside DaemonState and always lands last.
    persistence: Mutex<Persistence>,
}

/// Caller holds DaemonState. The first observation is a baseline, not a diff:
/// manifest subscribers already receive current state in their initial snapshot.
pub fn recompute_and_publish(state: &DaemonState, uid: &str) {
    let Some(session) = state.sessions.get(uid) else {
        return;
    };
    let next = current(session);
    let mut cell = session
        .agent_state
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let mut publisher = state
        .agent_state_runtime
        .publisher
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if cell.published.is_none() && !publisher.started {
        cell.published = Some(next);
        return;
    }
    if cell
        .published
        .as_ref()
        .is_some_and(|published| published.publication_eq(&next))
    {
        if publisher.pending.remove(uid).is_some() {
            publisher.order.retain(|queued| queued != uid);
        }
    } else {
        if !publisher.pending.contains_key(uid) {
            publisher.order.push_back(uid.to_string());
        }
        publisher
            .pending
            .insert(uid.to_string(), (Arc::clone(&session.agent_state), next));
    }
}
fn flush_publishes(state: &DaemonState) {
    let mut publisher = state
        .agent_state_runtime
        .publisher
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    publisher.started = true;
    // Dead/replaced sessions never publish after their exit/revive lifecycle diff.
    publisher.pending.retain(|uid, (cell, _)| {
        state
            .sessions
            .get(uid)
            .is_some_and(|s| Arc::ptr_eq(&s.agent_state, cell))
    });
    let live: BTreeSet<_> = publisher.pending.keys().cloned().collect();
    publisher.order.retain(|uid| live.contains(uid));
    let mut sent = 0;
    while sent < MAX_STATE_DIFFS_PER_TICK {
        let Some(uid) = publisher.order.pop_front() else {
            break;
        };
        let Some((cell, next)) = publisher.pending.remove(&uid) else {
            continue;
        };
        state.manifest_watcher.broadcast(ManifestDiff::Updated {
            uid,
            entry: serde_json::json!({"agent_state": next}),
        });
        cell.lock().unwrap_or_else(|p| p.into_inner()).published = Some(next);
        sent += 1;
    }
}
pub fn snapshot(state: &DaemonState) -> BTreeMap<String, AgentState> {
    state
        .sessions
        .iter()
        .map(|(uid, session)| {
            let next = current(session);
            let mut cell = session
                .agent_state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if cell.published.is_none() {
                cell.published = Some(next.clone());
            }
            (uid.clone(), next)
        })
        .collect()
}

/// Restart facts only: no PTY clocks, transient progress samples, duplicate
/// derived state or publication caches. Source observations retain freshness.
#[derive(Serialize, Deserialize)]
struct RestartRecord {
    #[serde(default)]
    owner_typed: bool,
    #[serde(default)]
    antigravity_order: Option<crate::antigravity_provenance::Order>,
    #[serde(default)]
    antigravity_executable: Option<crate::antigravity_provenance::Executable>,
    child_start_time: Option<u64>,
    spawned_at: f64,
    state: State,
    source: Source,
    since: f64,
    stalled_since: Option<f64>,
    turn_seq: u64,
    latest_start: Option<f64>,
    #[serde(default)]
    delivery: Option<InputDelivery>,
    hooks: HookEdges,
    background: Background,
    presence: Option<PresenceObs>,
    relay: Option<RelaySnapshot>,
    epoch: Option<String>,
    seq: u64,
    retired_epochs: BTreeSet<String>,
    prompt_ids: VecDeque<String>,
    pending_starts: u64,
    #[serde(default)]
    limit_menu: Option<LimitMenuRecord>,
    #[serde(default)] agy_osc: Option<crate::antigravity_osc::Event>,
    #[serde(default)] agy_interrupted_at: Option<f64>,
    #[serde(default)] agy_osc_opened: bool,
}
impl RestartRecord {
    fn capture(session: &DaemonSession) -> Self {
        let mut state = current(session);
        let c = session
            .agent_state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if state.source == Source::Screen {
            // Screen observations are ephemeral. Persist only the underlying
            // state so an older brain can read the sidecar and a later new
            // brain must re-observe the menu before using the persisted switch time.
            let mut inputs = c.inputs.clone();
            inputs.limit_account_switch = None;
            inputs.previous = None;
            state = derive(&inputs, unix_now());
        }
        let mut relay = c.inputs.relay.clone();
        // The normalized background lives once, in inputs.background.
        if let Some(r) = &mut relay {
            r.background = Background::default();
        }
        Self {
            owner_typed: c.owner_typed,
            antigravity_order: c.antigravity_order.clone(),
            antigravity_executable: c.antigravity_executable.clone(),
            child_start_time: c.child_start_time,
            spawned_at: c.inputs.spawned_at,
            state: state.state,
            source: state.source,
            since: state.since,
            stalled_since: state.stalled_since,
            turn_seq: c.inputs.turn_seq,
            latest_start: c.inputs.latest_start,
            delivery: c.inputs.delivery.clone(),
            hooks: c.inputs.hooks.clone(),
            background: c.inputs.background.clone(),
            presence: c.inputs.presence.clone(),
            relay,
            epoch: c.epoch.clone(),
            seq: c.seq,
            retired_epochs: c.retired_epochs.clone(),
            prompt_ids: c.prompt_ids.clone(),
            pending_starts: c.pending_starts,
            limit_menu: c.inputs.limit_menu.clone(),
            agy_osc: c.inputs.agy_osc.clone(), agy_interrupted_at: c.inputs.agy_interrupted_at,
            agy_osc_opened: c.inputs.agy_osc_opened,
        }
    }
    fn restore(self, cell: &mut StateCell, legacy: LegacyObs, now: f64) {
        cell.owner_typed |= self.owner_typed;
        cell.antigravity_order = self.antigravity_order;
        cell.antigravity_executable = self.antigravity_executable;
        cell.inputs = Inputs {
            spawned_at: self.spawned_at,
            exited: false,
            legacy,
            presence: self.presence,
            hooks: self.hooks,
            relay: self.relay,
            turn_seq: self.turn_seq,
            latest_start: self.latest_start,
            delivery: self.delivery,
            background: self.background,
            last_progress_at: Some(self.stalled_since.map_or(now, |at| at - 900.0)),
            previous: None,
            limit_menu: self.limit_menu,
            limit_account_switch: None,
            agy_osc: self.agy_osc, agy_interrupted_at: self.agy_interrupted_at,
            agy_osc_opened: self.agy_osc_opened, agy_osc_overflow: false,
        };
        let mut state = derive(&cell.inputs, now);
        if state.state == self.state && state.source == self.source {
            state.since = self.since;
        }
        cell.inputs.previous = Some(state);
        cell.epoch = self.epoch;
        cell.seq = self.seq;
        cell.retired_epochs = self.retired_epochs;
        cell.prompt_ids = self.prompt_ids;
        cell.pending_starts = self.pending_starts;
        cell.published = None;
    }
}
#[derive(Serialize, Deserialize)]
struct Sidecar {
    version: u32,
    boot_id: String,
    sessions: BTreeMap<String, RestartRecord>,
}
fn boot_id() -> std::io::Result<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id").map(|id| id.trim().to_string())
}
fn path(state: &DaemonState) -> Option<PathBuf> {
    state
        .daemon_sessions_path
        .as_ref()
        .map(|p| p.with_file_name("daemon-agent-state.json"))
}
fn capture(state: &DaemonState) -> BTreeMap<String, RestartRecord> {
    state
        .sessions
        .iter()
        .map(|(uid, s)| (uid.clone(), RestartRecord::capture(s)))
        .collect()
}
fn persist_with(
    state: &Arc<Mutex<DaemonState>>,
    force: bool,
    now: Instant,
    write: impl FnOnce(&std::path::Path, &str) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let runtime = Arc::clone(
        &state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .agent_state_runtime,
    );
    let mut persistence = runtime
        .persistence
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    if !force
        && persistence
            .last_attempt
            .is_some_and(|at| now.saturating_duration_since(at) < PERSIST_INTERVAL)
    {
        return Ok(());
    }
    let (path, sessions) = {
        let state = state.lock().unwrap_or_else(|p| p.into_inner());
        if !force && state.restarting {
            return Ok(());
        }
        let Some(path) = path(&state) else {
            return Ok(());
        };
        (path, capture(&state))
    };
    persistence.last_attempt = Some(now);
    let facts = without_poll_freshness(&sessions)?;
    let encoded = serde_json::to_string(&Sidecar {
        version: 2,
        boot_id: boot_id()?,
        sessions,
    })
    .map_err(std::io::Error::other)?;
    let facts_changed = persistence.saved_facts.as_ref() != Some(&facts);
    let freshness_due = persistence.saved.as_ref() != Some(&encoded)
        && persistence
            .last_write
            .is_none_or(|at| now.saturating_duration_since(at) >= HEARTBEAT_PERSIST_INTERVAL);
    if force || facts_changed || freshness_due {
        write(&path, &encoded)?;
        persistence.saved = Some(encoded);
        persistence.saved_facts = Some(facts);
        persistence.last_write = Some(now);
    }
    Ok(())
}
/// The sidecar's sessions with source-poll clocks blanked: what changed
/// beyond freshness (same rule as `AgentState::publication_eq`).
fn without_poll_freshness(sessions: &BTreeMap<String, RestartRecord>) -> std::io::Result<String> {
    let mut value = serde_json::to_value(sessions).map_err(std::io::Error::other)?;
    if let Some(map) = value.as_object_mut() {
        for record in map.values_mut() {
            for source in ["presence", "relay", "background"] {
                if let Some(obj) = record.get_mut(source).and_then(|v| v.as_object_mut()) {
                    obj.remove("observed_at");
                }
            }
        }
    }
    serde_json::to_string(&value).map_err(std::io::Error::other)
}
/// Call outside DaemonState while the restart writer/reader barriers are held.
/// The gate waits for any older tick write, then this fresh checked flush wins.
pub fn save_checked(state: &Arc<Mutex<DaemonState>>) -> std::io::Result<()> {
    persist_with(state, true, Instant::now(), |path, json| {
        crate::state::write_json_atomic(path, json, true)
    })
}
pub fn restore(state: &DaemonState) -> std::io::Result<usize> {
    let Some(path) = path(state) else {
        return Ok(0);
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let sidecar: Sidecar = serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
    if sidecar.version != 2 || sidecar.boot_id != boot_id()? {
        return Ok(0);
    }
    let mut restored = 0;
    for (uid, saved) in sidecar.sessions {
        if let Some(session) = state.sessions.get(&uid) {
            let legacy = legacy(session);
            let mut cell = session
                .agent_state
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if saved.child_start_time.is_some() && saved.child_start_time == cell.child_start_time {
                if saved.prompt_ids.len() > MAX_PROMPT_IDS
                    || saved.retired_epochs.len() > MAX_RETIRED_EPOCHS
                {
                    return Err(std::io::Error::other(
                        "agent state sidecar exceeds history limits",
                    ));
                }
                saved.restore(&mut cell, legacy, unix_now());
                restored += 1;
            }
        }
    }
    Ok(restored)
}
/// Stat transcript/subagent growth outside the daemon mutex; verify cell identity
/// again before applying, since a UID may have been revived while stat ran.
pub fn tick(state: &Arc<Mutex<DaemonState>>) -> std::io::Result<()> {
    let (runtime, targets, probes) = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if st.restarting {
            return Ok(());
        }
        let targets: Vec<_> = st
            .sessions
            .iter()
            .filter_map(|(uid, s)| {
                if s.session_type != "claude-code" || s.last_exit.kernel_set() {
                    return None;
                }
                let cell = s.agent_state.lock().unwrap_or_else(|p| p.into_inner());
                Some(crate::claude_presence::Target {
                    uid: uid.clone(),
                    pid: s.pid as u32,
                    child_start_time: cell.child_start_time,
                    transcript: s.transcript_path.as_ref().map(PathBuf::from),
                    had_presence: cell.inputs.presence.is_some(),
                    needs_turn_probe: cell.inputs.hooks.prompt_at.is_none(),
                    wait_hooks: cell.inputs.hooks.clone(),
                    wait_floor: wait_floor(&cell.inputs),
                    prior_wait: cell.inputs.presence.as_ref().and_then(|p| p.wait_resolution.clone()),
                })
            })
            .collect();
        let probes: Vec<_> = st
            .sessions
            .iter()
            .map(|(uid, s)| {
                (
                    uid.clone(),
                    Arc::clone(&s.agent_state),
                    s.transcript_path.clone(),
                )
            })
            .collect();
        (Arc::clone(&st.agent_state_runtime), targets, probes)
    };
    let observations = runtime
        .presence
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .observe(&targets, unix_now());
    let mut observations: BTreeMap<_, _> = targets
        .into_iter()
        .zip(observations)
        .map(|(target, observation)| (target.uid, (target.transcript, observation)))
        .collect();
    let progress: Vec<_> = probes
        .into_iter()
        .map(|(uid, cell, path)| {
            let at = path.and_then(|p| {
                let p = PathBuf::from(p);
                let subagents = p.with_extension("").join("subagents");
                [p, subagents]
                    .iter()
                    .filter_map(|p| {
                        std::fs::metadata(p)
                            .ok()?
                            .modified()
                            .ok()?
                            .duration_since(UNIX_EPOCH)
                            .ok()
                            .map(|d| d.as_secs_f64())
                    })
                    .max_by(f64::total_cmp)
            });
            (uid, cell, at)
        })
        .collect();
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    if st.restarting {
        return Ok(());
    }
    for (uid, cell, progress_at) in progress {
        if st
            .sessions
            .get(&uid)
            .is_some_and(|s| Arc::ptr_eq(&s.agent_state, &cell))
        {
            {
                let mut cell = cell.lock().unwrap_or_else(|p| p.into_inner());
                cell.inputs.last_progress_at = max_time(cell.inputs.last_progress_at, progress_at);
                if let Some((transcript, Some(observation))) = observations.remove(&uid) {
                    // A transcript may rotate during the unlocked read. Keep the
                    // source, but never carry a verdict from the old transcript.
                    let mut observation = observation;
                    if st.sessions[&uid]
                        .transcript_path
                        .as_ref()
                        .map(PathBuf::from)
                        != transcript
                    {
                        observation.valid = false;
                        observation.main_turn_open = None;
                        observation.transcript_error = None;
                        observation.transcript_end = None;
                        observation.wait_resolution = None;
                    }
                    cell.inputs.presence = Some(observation);
                }
            }
            recompute_and_publish(&st, &uid);
        }
    }
    flush_publishes(&st);
    drop(st);
    crate::codex_recovery::tick(state);
    persist_with(state, false, Instant::now(), |path, json| {
        crate::state::write_json_atomic(path, json, true)
    })
}

pub fn start(state: &Arc<Mutex<DaemonState>>) -> std::io::Result<()> {
    if let Err(e) = crate::claude_account_recovery::start(state) {
        eprintln!("cm-daemon: Claude account recovery unavailable at startup: {e}");
    }
    if let Err(e) = crate::claude_limit_menu::start(state) {
        eprintln!("cm-daemon: Claude usage-limit menu clearing unavailable at startup: {e}");
    }
    let weak = Arc::downgrade(state);
    std::thread::Builder::new()
        .name("cm-agent-state".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let Some(state) = weak.upgrade() else {
                break;
            };
            if let Err(e) = tick(&state) {
                eprintln!("cm-daemon: agent state tick: {e}");
            }
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn osc(state: &str, kind: Option<&str>, message: Option<&str>, at: f64) -> crate::antigravity_osc::Event {
        crate::antigravity_osc::Event { state: state.into(), kind: kind.map(str::to_owned), message: message.map(str::to_owned), at }
    }
    fn split_idle_restart(prompt_hook: bool) {
        let mut cell = StateCell::new(0.0, Some(42));
        cell.inputs.legacy.has_transcript = true;
        if prompt_hook { cell.apply_agy_prompt(11.0).unwrap(); }
        cell.apply_agy_osc(false, vec![osc("working", None, None, 12.0)]);
        assert_eq!(cell.recompute(13.0).state, State::Working);
        let mut tracker = crate::antigravity_osc::Tracker::default();
        tracker.feed(b"\x1b]7501;state=id");
        tracker.reset_restart_overflow();
        let snapshot = serde_json::to_vec(&tracker).unwrap();
        let mut adopted: crate::antigravity_osc::Tracker = serde_json::from_slice(&snapshot).unwrap();
        let mut adopted_cell = cell.clone();
        adopted.feed(b"le:app=antigravity\x07");
        let (overflow, events) = adopted.take();
        assert!(!overflow);
        adopted_cell.apply_agy_osc(overflow, events);
        let state = adopted_cell.recompute(unix_now() + 2.0);
        assert_eq!(state.state, State::Idle);
        assert_eq!(state.last_turn.status, Some(TurnStatus::Interrupted));
        assert_eq!(state.turn_seq, 1);
    }
    #[test]
    fn split_idle_osc_after_restart_closes_turn() { split_idle_restart(false); }
    #[test]
    fn split_idle_osc_after_restart_closes_interrupted_prompt_without_stop_hook() { split_idle_restart(true); }
    #[test]
    fn agy_osc_interrupt_closes_hook_turn_without_duplicate_start() {
        let mut cell = StateCell::new(0.0, Some(42));
        cell.inputs.legacy.has_transcript = true;
        cell.note_input(10.0);
        cell.apply_agy_prompt(11.0).unwrap();
        cell.apply_agy_osc(false, vec![osc("working", None, None, 12.0)]);
        assert_eq!(cell.inputs.turn_seq, 1);
        assert_eq!(cell.recompute(13.0).state, State::Working);
        cell.apply_agy_osc(false, vec![osc("idle", None, None, 14.0)]);
        let a = cell.recompute(16.0);
        assert_eq!(a.state, State::Idle);
        assert_eq!(a.last_turn.status, Some(TurnStatus::Interrupted));
        assert_eq!(a.last_turn.ended_at, Some(14.0));
        assert_eq!(a.turn_seq, 1);
        // Replayed pre-restart OSC must not manufacture another turn.
        cell.apply_agy_osc(false, vec![osc("working", None, None, 12.0), osc("idle", None, None, 14.0)]);
        assert_eq!(cell.inputs.turn_seq, 1);
    }
    #[test]
    fn agy_osc_early_working_and_later_hook_are_one_turn() {
        let mut cell = StateCell::new(0.0, Some(42));
        cell.note_input(1.0);
        cell.apply_agy_osc(false, vec![osc("working", None, None, 2.0)]);
        cell.apply_agy_prompt(3.0).unwrap();
        assert_eq!(cell.inputs.turn_seq, 1);
        cell.apply_agy_osc(false, vec![osc("done", None, None, 4.0), osc("idle", None, None, 5.0)]);
        let a = cell.recompute(8.0);
        assert_eq!(a.state, State::Idle);
        assert_eq!(a.last_turn.status, Some(TurnStatus::Completed));
    }
    #[test]
    fn agy_osc_blocked_auth_grace_error_and_overflow_recovers() {
        let mut cell = StateCell::new(0.0, Some(42));
        cell.apply_agy_osc(false, vec![osc("working", None, None, 1.0), osc("blocked", Some("permission"), None, 2.0)]);
        assert_eq!(cell.recompute(3.0).state, State::WaitingOnHuman);
        cell.apply_agy_osc(false, vec![osc("working", None, None, 4.0), osc("error", None, Some("HTTP 429"), 5.0)]);
        let a = cell.recompute(7.0);
        assert_eq!(a.state, State::Errored);
        assert_eq!(a.detail.error_kind.as_deref(), Some("rate_limit"));
        let mut startup = StateCell::new(0.0, Some(42));
        startup.apply_agy_osc(false, vec![osc("blocked", Some("auth"), None, 1.0)]);
        assert_eq!(startup.recompute(2.0).state, State::WaitingOnHuman);
        assert_eq!(startup.recompute(17.0).state, State::Errored);
        startup.apply_agy_osc(true, vec![]);
        assert_ne!(startup.recompute(18.0).state, State::Unknown);
        assert!(startup.inputs.agy_osc_overflow);
        startup.apply_agy_osc(false, vec![osc("idle", None, None, 19.0)]);
        assert!(!startup.inputs.agy_osc_overflow);
    }
    #[test]
    fn review144_osc_overflow_recovers_on_authenticated_turn() {
        let mut cell = StateCell::new(0.0, Some(42));
        cell.inputs.legacy.has_transcript = true;
        let mut tracker = crate::antigravity_osc::Tracker::default();
        for _ in 0..129 { tracker.feed(b"\x1b]7501;state=working:app=antigravity\x07"); }
        let (overflow, events) = tracker.take();
        assert!(overflow);
        cell.apply_agy_osc(overflow, events);
        let at = unix_now() + 1.0;
        cell.apply_agy_prompt(at).unwrap();
        cell.apply(Report::Hook { event: HookEvent::Stop, payload: HookPayload::default() }, at + 1.0).unwrap();
        let state = cell.recompute(at + 4.0);
        assert_eq!(state.state, State::Idle, "fresh authenticated turn must restore monitor state");
    }
    fn inputs() -> Inputs {
        let mut i = StateCell::new(0.0, Some(42)).inputs;
        i.legacy.has_transcript = true;
        i.legacy.activity_at = Some(990.0);
        i.last_progress_at = Some(990.0);
        i
    }
    fn presence(status: PresenceStatus) -> Inputs {
        let mut i = inputs();
        i.presence = Some(PresenceObs {
            valid: true,
            status,
            observed_at: 995.0,
            status_updated_at: Some(990.0), native_session_id: None,
            engine_version: Some("2.1.291".into()),
            waiting_for: None,
            main_turn_open: Some(true),
            transcript_error: None, transcript_end: None, transcript_evidence_path: None, wait_resolution: None,
        });
        i
    }
    fn relay(status: RelayStatus) -> Inputs {
        let mut i = inputs();
        i.relay = Some(RelaySnapshot {
            backend_connected: true,
            foreground: status,
            observed_at: 995.0,
            ..Default::default()
        });
        i
    }
    fn job(id: &str) -> Job {
        Job {
            id: id.into(),
            kind: JobKind::Terminal,
            label: "sleep 30".into(),
            pid: Some(321),
            cpu: Some(0.0),
            first_seen_at: 980.0,
            wakes_agent: true,
        }
    }
    fn report(epoch: &str, seq: u64, snapshot: RelaySnapshot) -> Report {
        Report::Snapshot {
            epoch: epoch.into(),
            seq,
            snapshot,
        }
    }

    #[test]
    fn recovery_snapshot_separates_accepted_inputs_from_relay_starts() {
        let mut cell = StateCell::new(100.0, None);
        cell.note_input(110.0);
        cell.note_input(111.0);
        let snapshot = RelaySnapshot {
            backend_connected:true, foreground:RelayStatus::Idle, turn_seq:1,
            transcript_path:Some("source.jsonl".into()), turn_started_at:Some(120.0),
            last_turn:LastTurn { ended_at:Some(130.0), status:Some(TurnStatus::Failed) },
            error_kind:Some("serverOverloaded".into()),
            background:Background { complete:true, ..Default::default() },
            ..Default::default()
        };
        cell.apply(report(&uuid::Uuid::new_v4().to_string(), 1, snapshot), 131.0).unwrap();
        let (agent, relay_turn_seq) = cell.recovery_snapshot(132.0, Some("source.jsonl"));
        assert_eq!(agent.state, State::Errored);
        assert_eq!(agent.turn_seq, 2, "both accepted inputs remain in the daemon counter");
        assert_eq!(relay_turn_seq, Some(1), "only one engine start reached the relay");
        assert_eq!(cell.recovery_snapshot(132.0, Some("other.jsonl")).1, None,
            "a raw counter cannot drift to another transcript");
        cell.inputs.hooks.failure_at = Some(131.5);
        // A source other than this relay cannot supply its recovery identity.
        cell.inputs.relay = None;
        assert_eq!(cell.recovery_snapshot(132.0, Some("source.jsonl")).1, None);
    }

    #[test]
    fn recorded_codex_relay_snapshots_apply_to_the_wire_contract() {
        for (wire, expected) in [
            (include_str!("../tests/fixtures/codex-0.160.1/snapshot-background.json"), State::WorkingBackground),
            (include_str!("../tests/fixtures/codex-0.160.1/snapshot-waiting.json"), State::WaitingOnHuman),
        ] {
            let snapshot: RelaySnapshot = serde_json::from_str(wire).unwrap();
            let now = snapshot.turn_started_at.unwrap().max(snapshot.last_turn.ended_at.unwrap_or(0.0)) + 30.0;
            let mut cell = StateCell::new(now - 120.0, None);
            cell.apply(report(&uuid::Uuid::new_v4().to_string(), 1, snapshot), now).unwrap();
            assert_eq!(cell.recompute(now).state, expected);
        }
    }

    #[test]
    fn relay_terminal_end_is_not_duplicated_at_daemon_receipt_time() {
        let snapshot: RelaySnapshot = serde_json::from_str(include_str!(
            "../tests/fixtures/codex-0.160.1/snapshot-background.json"
        )).unwrap();
        let mut background = snapshot.background;
        let job = &background.jobs[0];
        let ended_at = job.first_seen_at + 10.0;
        let next = Background {
            complete: true, observed_at: Some(ended_at),
            ended: vec![EndedJob { id: job.id.clone(), label: job.label.clone(), ended_at }],
            ..Default::default()
        };
        background.update(next.clone(), ended_at + 2.0);
        background.update(next, ended_at + 3.0);
        assert_eq!(background.ended.len(), 1);
        assert_eq!(background.ended[0].ended_at, ended_at);
    }

    #[test]
    fn relay_heartbeats_do_not_request_rollout_scans() {
        let mut cell = StateCell::new(100.0, None);
        let epoch = uuid::Uuid::new_v4().to_string();
        let mut snapshot = RelaySnapshot { backend_connected: true,
            transcript_path: Some("/fixture/first.jsonl".into()), ..Default::default() };
        assert!(cell.apply(report(&epoch, 1, snapshot.clone()), 101.0).unwrap().refresh_rollout);
        assert!(!cell.apply(report(&epoch, 2, snapshot.clone()), 102.0).unwrap().refresh_rollout);
        snapshot.transcript_path = Some("/fixture/second.jsonl".into());
        assert!(cell.apply(report(&epoch, 3, snapshot.clone()), 103.0).unwrap().refresh_rollout);
        assert!(!cell.apply(report(&epoch, 3, snapshot.clone()), 104.0).unwrap().refresh_rollout);
        snapshot.turn_seq = 1;
        snapshot.turn_started_at = Some(105.0);
        assert!(cell.apply(report(&epoch, 4, snapshot.clone()), 105.0).unwrap().refresh_rollout);
        snapshot.last_turn = LastTurn { ended_at: Some(106.0), status: Some(TurnStatus::Completed) };
        assert!(cell.apply(report(&epoch, 5, snapshot.clone()), 106.0).unwrap().refresh_rollout);
        assert!(!cell.apply(report(&epoch, 6, snapshot), 107.0).unwrap().refresh_rollout);
    }
    fn hook(event: HookEvent, at: f64) -> Report {
        Report::Hook {
            event,
            payload: HookPayload {
                observed_at: Some(at),
                ..Default::default()
            },
        }
    }

    #[test]
    fn derive_claude_research_hard_cases() {
        let mut cases = Vec::new();
        for name in [
            "normal turn",
            "foreground subagent",
            "compact",
            "retry backoff",
            "queued input",
            "channel wake",
        ] {
            cases.push((name, presence(PresenceStatus::Busy), State::Working));
        }
        for name in [
            "normal ended",
            "interrupted Esc without Stop",
            "unsubmitted draft",
            "resume or clear",
        ] {
            let mut i = presence(PresenceStatus::Idle);
            i.latest_start = Some(900.0);
            i.hooks.prompt_at = Some(900.0);
            cases.push((name, i, State::Idle));
        }
        let mut background = presence(PresenceStatus::Busy);
        background.presence.as_mut().unwrap().main_turn_open = Some(false);
        cases.push((
            "background agents after Stop",
            background,
            State::WorkingBackground,
        ));
        cases.push((
            "background bash",
            presence(PresenceStatus::Shell),
            State::WorkingBackground,
        ));
        for reason in [
            "permission prompt",
            "input needed",
            "dialog open",
            "worker request",
        ] {
            let mut i = presence(PresenceStatus::Waiting);
            i.presence.as_mut().unwrap().waiting_for = Some(reason.into());
            assert_eq!(
                derive(&i, 1000.0).detail.waiting_for.as_deref(),
                Some(reason)
            );
            cases.push((reason, i, State::WaitingOnHuman));
        }
        for kind in ["authentication_failed", "rate_limited", "api_error"] {
            let mut i = presence(PresenceStatus::Idle);
            i.presence.as_mut().unwrap().transcript_error = Some(kind.into());
            assert_eq!(derive(&i, 1000.0).detail.error_kind.as_deref(), Some(kind));
            cases.push((kind, i, State::Errored));
        }
        let mut failed = inputs();
        failed.hooks.failure_at = Some(995.0);
        failed.hooks.error_kind = Some("rate_limited".into());
        failed.hooks.resumes_at = Some(1200.0);
        assert_eq!(derive(&failed, 1000.0).detail.resumes_at, Some(1200.0));
        cases.push(("StopFailure without presence", failed, State::Errored));
        let mut missing = presence(PresenceStatus::Idle);
        missing.presence.as_mut().unwrap().valid = false;
        cases.push((
            "missing/truncated/procStart mismatch",
            missing.clone(),
            State::Unknown,
        ));
        missing.exited = true;
        cases.push(("crashed wins over stale presence", missing, State::Exited));
        let mut hung = presence(PresenceStatus::Busy);
        hung.last_progress_at = Some(10.0);
        assert_eq!(derive(&hung, 1000.0).stalled_since, Some(910.0));
        cases.push(("hung process", hung, State::Working));
        let fresh = StateCell::new(990.0, Some(42)).inputs;
        cases.push(("startup without transcript", fresh, State::Starting));
        for (name, i, expected) in cases {
            let actual = derive(&i, 1000.0);
            assert_eq!(actual.state, expected, "{name}");
            if actual.state == State::Idle {
                assert_eq!(actual.since, 990.0, "{name}");
            }
        }
    }

    #[test]
    fn derive_codex_research_hard_cases() {
        let mut cases = Vec::new();
        for name in [
            "long foreground exec",
            "quiet thinking",
            "compaction",
            "detached viewer",
            "resumed active",
        ] {
            cases.push((name, relay(RelayStatus::Active), State::Working));
        }
        let mut retry = relay(RelayStatus::Active);
        retry.relay.as_mut().unwrap().retrying = true;
        assert_eq!(derive(&retry, 1000.0).detail.retrying, Some(true));
        cases.push(("retrying error", retry, State::Working));
        let mut bg = relay(RelayStatus::Idle);
        bg.background.jobs.push(job("bg"));
        cases.push(("background terminal", bg, State::WorkingBackground));
        let mut child = relay(RelayStatus::Idle);
        child.relay.as_mut().unwrap().child_active = true;
        cases.push((
            "child active after parent ends",
            child,
            State::WorkingBackground,
        ));
        for kind in [
            RequestKind::Approval,
            RequestKind::UserInput,
            RequestKind::Elicitation,
        ] {
            let mut i = relay(RelayStatus::Active);
            i.relay
                .as_mut()
                .unwrap()
                .pending_requests
                .push(PendingRequest { kind, since: 980.0 });
            cases.push(("pending request in thread tree", i, State::WaitingOnHuman));
        }
        for flag in ["waitingOnApproval", "waitingOnUserInput"] {
            let mut i = relay(RelayStatus::Active);
            i.relay.as_mut().unwrap().active_flags.push(flag.into());
            cases.push((flag, i, State::WaitingOnHuman));
        }
        for kind in [RequestKind::ToolCall, RequestKind::AuthRefresh] {
            let mut i = relay(RelayStatus::Active);
            i.relay
                .as_mut()
                .unwrap()
                .pending_requests
                .push(PendingRequest { kind, since: 980.0 });
            cases.push(("tool/auth does not need a human", i, State::Working));
        }
        let mut failed = relay(RelayStatus::Idle);
        failed.relay.as_mut().unwrap().last_turn = LastTurn {
            ended_at: Some(980.0),
            status: Some(TurnStatus::Failed),
        };
        failed.relay.as_mut().unwrap().error_kind = Some("usageLimitExceeded".into());
        failed.relay.as_mut().unwrap().turn_start_observed = Some(true);
        assert_eq!(derive(&failed, 1000.0).detail.parked_reason.as_deref(), Some("usageLimitExceeded"));
        let mut unmatched = failed.clone();
        unmatched.relay.as_mut().unwrap().turn_start_observed = Some(false);
        let unmatched = derive(&unmatched, 1000.0);
        assert_eq!(unmatched.state, State::Errored);
        assert_eq!(unmatched.detail.error_kind.as_deref(), Some("usageLimitExceeded"));
        assert_eq!(unmatched.detail.parked_reason, None);
        assert_eq!(unmatched.detail.turn_start_observed, Some(false));
        let mut old_relay = failed.clone();
        old_relay.relay.as_mut().unwrap().turn_start_observed = None;
        assert_eq!(derive(&old_relay, 1000.0).detail.parked_reason, None);
        cases.push(("fatal usage/pool error", failed.clone(), State::Errored));
        let mut retained_park = failed.clone();
        retained_park.relay.as_mut().unwrap().last_turn.status = Some(TurnStatus::Completed);
        retained_park.relay.as_mut().unwrap().parked_reason = Some("usageLimitExceeded".into());
        assert_eq!(derive(&retained_park, 1000.0).detail.parked_reason.as_deref(), Some("usageLimitExceeded"));
        failed.latest_start = Some(999.0);
        cases.push(("new turn clears failed turn", failed, State::Working));
        cases.push((
            "system error",
            relay(RelayStatus::SystemError),
            State::Errored,
        ));
        let mut interrupted = relay(RelayStatus::Idle);
        interrupted.relay.as_mut().unwrap().last_turn = LastTurn {
            ended_at: Some(980.0),
            status: Some(TurnStatus::Interrupted),
        };
        assert_eq!(
            derive(&interrupted, 1000.0).last_turn.status,
            Some(TurnStatus::Interrupted)
        );
        cases.push(("interrupted", interrupted, State::Idle));
        cases.push((
            "parked composer without engine start",
            relay(RelayStatus::Idle),
            State::Idle,
        ));
        let mut queued = relay(RelayStatus::Idle);
        queued.latest_start = Some(999.0);
        cases.push(("CM submitted pending start", queued, State::Working));
        let mut lost = relay(RelayStatus::Active);
        lost.relay.as_mut().unwrap().backend_connected = false;
        cases.push(("backend disconnected", lost, State::Unknown));
        let mut stale = relay(RelayStatus::Active);
        stale.relay.as_mut().unwrap().observed_at = 900.0;
        cases.push(("relay heartbeat expired", stale.clone(), State::Unknown));
        stale.exited = true;
        cases.push(("launcher crashed", stale, State::Exited));
        for (name, i, expected) in cases {
            assert_eq!(derive(&i, 1000.0).state, expected, "{name}");
        }
    }

    #[test]
    fn fallback_debounce_preserves_true_idle_since_and_compatibility() {
        let mut i = inputs();
        i.legacy.semantic_idle = Some(false);
        i.previous = Some(derive(&i, 1000.0));
        i.legacy.semantic_idle = Some(true);
        i.legacy.turn_ended_at = Some(1001.0);
        assert_eq!(derive(&i, 1002.0).state, State::Working);
        let idle = derive(&i, 1003.0);
        assert_eq!(
            (idle.state, idle.since, idle.source),
            (State::Idle, 1001.0, Source::Pty)
        );
        assert!(
            !idle.compatibility_idle(false, true),
            "fallback keeps raw PTY compatibility"
        );
        let mut bg = relay(RelayStatus::Idle);
        bg.relay.as_mut().unwrap().child_active = true;
        let state = derive(&bg, 1000.0);
        assert_eq!(state.state, State::WorkingBackground);
        assert!(
            state.compatibility_idle(false, true),
            "legacy turn_end monitors may fire while background work continues"
        );
        let mut fresh = StateCell::new(990.0, None).inputs;
        fresh.presence = presence(PresenceStatus::Waiting).presence;
        assert_eq!(
            derive(&fresh, 1000.0).state,
            State::WaitingOnHuman,
            "trust dialog engine report beats starting"
        );
    }

    #[test]
    fn confirmed_hook_turn_outlives_stale_idle_presence_polls() {
        let mut c = StateCell::new(0.0, Some(42));
        c.inputs = presence(PresenceStatus::Idle);
        c.inputs.legacy.pty_idle = true;
        c.apply(hook(HookEvent::Stop, 900.0), 900.0).unwrap();
        c.note_input(1000.0);
        c.note_submitted(1000.0, 1000.0);
        c.apply(hook(HookEvent::UserPromptSubmit, 1001.0), 1001.0).unwrap();
        for now in [1016.0, 1040.0, 2000.0] {
            c.inputs.presence.as_mut().unwrap().observed_at = now;
            let state = c.recompute(now);
            assert_eq!(state.state, State::Working, "a poll cannot close the confirmed turn");
            assert_eq!(state.since, 1001.0);
            assert_eq!(state.latest_start_at, Some(1001.0));
            assert_eq!(state.last_turn.ended_at, Some(900.0));
            assert_eq!(state.turn_seq, 1);
            assert_eq!(state.detail.no_turn_at, None);
            assert!(!state.compatibility_idle(true, true));
        }
        c.apply(hook(HookEvent::Stop, 2001.0), 2001.0).unwrap();
        assert_eq!(c.recompute(2003.0).state, State::Idle);
    }

    #[test]
    fn engine_start_is_not_the_input_admission_timestamp() {
        let mut c = StateCell::new(0.0, None);
        c.inputs = presence(PresenceStatus::Idle);
        c.note_input(1000.0);
        assert_eq!(c.recompute(1001.0).latest_start_at, Some(1000.0));
        assert_eq!(c.recompute(1001.0).engine_turn_started_at, None);
        c.apply(hook(HookEvent::UserPromptSubmit, 1002.0), 1002.0).unwrap();
        assert_eq!(c.recompute(1003.0).engine_turn_started_at, Some(1002.0));

        let mut i = relay(RelayStatus::Idle);
        i.latest_start = Some(1000.0);
        i.relay.as_mut().unwrap().turn_started_at = Some(900.0);
        let state = derive(&i, 1001.0);
        assert_eq!(state.latest_start_at, Some(1000.0));
        assert_eq!(state.engine_turn_started_at, Some(900.0));
    }

    #[test]
    fn dialog_visibility_never_infers_absence_or_a_limit_cause() {
        let mut i = presence(PresenceStatus::Waiting);
        i.presence.as_mut().unwrap().waiting_for = Some("dialog open".into());
        let state = derive(&i, 1000.0);
        assert_eq!(state.state, State::WaitingOnHuman);
        assert_eq!(state.detail.dialog_visible, Some(true));
        assert!(state.detail.error_kind.is_none());
        i.presence.as_mut().unwrap().waiting_for = Some("permission prompt".into());
        assert_eq!(derive(&i, 1000.0).detail.dialog_visible, None);
        i.presence.as_mut().unwrap().valid = false;
        assert_eq!(derive(&i, 1000.0).detail.dialog_visible, None);
    }

    #[test]
    fn stale_presence_correction_preserves_synthetic_no_turn_escape() {
        for old_prompt in [None, Some(800.0), Some(950.0)] {
            let mut c = StateCell::new(0.0, Some(42));
            c.inputs = presence(PresenceStatus::Idle);
            c.inputs.legacy.pty_idle = true;
            c.inputs.hooks.prompt_at = old_prompt;
            c.inputs.hooks.stop_at = Some(900.0);
            c.note_input(1000.0);
            c.note_submitted(1000.0, 1000.0);
            c.inputs.presence.as_mut().unwrap().observed_at = 1016.0;
            let state = c.recompute(1016.0);
            assert_eq!(state.state, State::Idle, "accepted input alone is not an engine start");
            assert_eq!(state.detail.no_turn_at, Some(1015.0));
            assert_eq!(state.latest_start_at, Some(1000.0));
            // A later real hook revokes the escape even with the same idle file.
            c.apply(hook(HookEvent::UserPromptSubmit, 1017.0), 1017.0).unwrap();
            c.inputs.presence.as_mut().unwrap().observed_at = 1040.0;
            let state = c.recompute(1040.0);
            assert_eq!(state.state, State::Working);
            assert_eq!(state.detail.no_turn_at, None);
        }
    }

    #[test]
    fn stale_presence_correction_retains_newer_idle_wait_error_and_background() {
        let mut c = StateCell::new(0.0, Some(42));
        c.inputs = presence(PresenceStatus::Idle);
        c.apply(hook(HookEvent::Stop, 900.0), 900.0).unwrap();
        c.apply(hook(HookEvent::UserPromptSubmit, 1001.0), 1001.0).unwrap();
        c.inputs.presence.as_mut().unwrap().observed_at = 1040.0;
        let original = c.inputs.clone();
        for (status, expected) in [
            (PresenceStatus::Shell, State::Working),
            (PresenceStatus::Unknown, State::Unknown),
        ] {
            let mut input = original.clone();
            input.presence.as_mut().unwrap().status = status;
            assert_eq!(derive(&input, 1040.0).state, expected);
        }
        let mut interrupted = original.clone();
        interrupted.presence.as_mut().unwrap().status = PresenceStatus::Waiting;
        assert_eq!(derive(&interrupted, 1040.0).state, State::Working,
            "an old wait cannot hide a confirmed subsequent turn");
        interrupted.presence.as_mut().unwrap().status_updated_at = Some(1002.0);
        assert_eq!(derive(&interrupted, 1040.0).state, State::WaitingOnHuman);
        interrupted.presence.as_mut().unwrap().status = PresenceStatus::Shell;
        assert_eq!(derive(&interrupted, 1040.0).state, State::WorkingBackground);
        interrupted.presence.as_mut().unwrap().status = PresenceStatus::Idle;
        assert_eq!(derive(&interrupted, 1040.0).state, State::Idle,
            "a newer idle edge still handles interruption without Stop");
        interrupted.presence.as_mut().unwrap().transcript_error = Some("api_error".into());
        interrupted.presence.as_mut().unwrap().transcript_end = Some(LastTurn {
            ended_at: Some(1002.0), status: Some(TurnStatus::Failed),
        });
        assert_eq!(derive(&interrupted, 1040.0).state, State::Errored);
        let mut stale_error = original.clone();
        stale_error.presence.as_mut().unwrap().transcript_error = Some("api_error".into());
        stale_error.presence.as_mut().unwrap().transcript_end = Some(LastTurn {
            ended_at: Some(900.0), status: Some(TurnStatus::Failed),
        });
        assert_eq!(derive(&stale_error, 1040.0).state, State::Working,
            "an error attached to an older idle status cannot close a new turn");
        for (event, expected) in [
            (HookEvent::PermissionRequest, State::WaitingOnHuman),
            (HookEvent::Stop, State::Idle),
            (HookEvent::StopFailure, State::Errored),
        ] {
            let mut immediate = StateCell::new(0.0, None);
            immediate.inputs = original.clone();
            immediate.inputs.presence.as_mut().unwrap().status = PresenceStatus::Waiting;
            immediate.apply(hook(event, 1002.0), 1002.0).unwrap();
            assert_eq!(immediate.recompute(1003.0).state, expected,
                "a confirmed lifecycle event is not a synthetic delivery gap");
        }
        c.apply(hook(HookEvent::PermissionRequest, 1020.0), 1020.0).unwrap();
        assert_eq!(c.recompute(1040.0).state, State::WaitingOnHuman);
        c.apply(hook(HookEvent::StopFailure, 1041.0), 1041.0).unwrap();
        assert_eq!(c.recompute(1043.0).state, State::Errored);
        c.inputs = original;
        c.apply(hook(HookEvent::Stop, 1041.0), 1041.0).unwrap();
        c.inputs.presence.as_mut().unwrap().status = PresenceStatus::Busy;
        assert_eq!(c.recompute(1043.0).state, State::WorkingBackground);
    }

    #[test]
    fn error_evidence_order_matrix_keeps_each_event_own_time() {
        for actual in [false, true] {
            for error_at in [Some(900.0), Some(1010.0), None] {
                for event in ["none", "wait", "stop", "failure", "idle"] {
                    let mut i = presence(PresenceStatus::Idle);
                    i.latest_start = Some(1001.0);
                    i.legacy.pty_idle = true;
                    i.hooks.prompt_at = actual.then_some(1001.0);
                    i.hooks.stop_at = Some(800.0);
                    let p = i.presence.as_mut().unwrap();
                    p.observed_at = 1040.0;
                    p.transcript_error = Some("old_or_transcript_error".into());
                    p.transcript_end = error_at.map(|at| LastTurn {
                        ended_at: Some(at), status: Some(TurnStatus::Failed),
                    });
                    let expected = match event {
                        "wait" => {
                            i.hooks.waiting_at = Some(1012.0);
                            i.hooks.waiting_for = Some("permission".into());
                            State::WaitingOnHuman
                        }
                        "stop" => { i.hooks.stop_at = Some(1012.0); State::Idle }
                        "failure" => {
                            i.hooks.failure_at = Some(1012.0);
                            i.hooks.error_kind = Some("new_hook_failure".into());
                            State::Errored
                        }
                        _ => {
                            if event == "idle" { p.status_updated_at = Some(1012.0); }
                            if error_at == Some(1010.0) { State::Errored }
                            else if actual && error_at.is_none() { State::Unknown }
                            else if actual && event == "none" { State::Working }
                            else { State::Idle }
                        }
                    };
                    let result = derive(&i, 1040.0);
                    assert_eq!(result.state, expected, "actual={actual} error={error_at:?} event={event}");
                    if event == "failure" {
                        assert_eq!(result.detail.error_kind.as_deref(), Some("new_hook_failure"));
                    }
                    assert_eq!(result.detail.confirmed_turn_open, (expected == State::Unknown).then_some(true));
                    if expected == State::Unknown { assert!(!result.compatibility_idle(true, true)); }
                }
            }
        }
        let mut i = presence(PresenceStatus::Idle);
        i.latest_start = Some(1001.0);
        i.hooks.prompt_at = Some(1001.0);
        i.hooks.waiting_at = Some(1005.0);
        i.hooks.waiting_for = Some("elicitation".into());
        i.presence.as_mut().unwrap().transcript_end = Some(LastTurn {
            ended_at: Some(1010.0), status: Some(TurnStatus::Failed),
        });
        assert_eq!(derive(&i, 1040.0).state, State::Errored, "old wait cannot override current failure");
        i.hooks.waiting_at = Some(1012.0);
        assert_eq!(derive(&i, 1040.0).state, State::WaitingOnHuman);
        i.presence.as_mut().unwrap().valid = false;
        assert_eq!(derive(&i, 1040.0).state, State::Unknown, "invalid provenance stays fail closed");
        assert_eq!(derive(&i, 1040.0).detail.confirmed_turn_open, Some(true));
        i.presence.as_mut().unwrap().valid = true;
        i.presence.as_mut().unwrap().transcript_error = Some("old_error".into());
        i.hooks.failure_at = Some(1013.0);
        i.hooks.error_kind = None;
        assert_eq!(derive(&i, 1040.0).state, State::Errored);
        assert_eq!(derive(&i, 1040.0).detail.error_kind, None, "kind-less new failure cannot inherit an old error label");

    }

    #[test]
    fn idless_permission_wait_ends_when_claude_status_settles_non_waiting() {
        // F-Custody 2026-11-05: PermissionRequest at 15:17:07.290 with no
        // tool_use_id, status file `busy` at .388, mid-way through a long turn.
        let base = |status: PresenceStatus| {
            let mut i = presence(status);
            i.latest_start = Some(1001.0);
            i.hooks.prompt_at = Some(1001.0);
            i.hooks.waiting_at = Some(1012.0);
            i.hooks.waiting_for = Some("permission".into());
            i.hooks.open_tool = Some("Bash".into());
            let p = i.presence.as_mut().unwrap();
            p.status_updated_at = Some(1012.1);
            p.observed_at = 1022.2;
            i
        };
        assert_eq!(derive(&base(PresenceStatus::Busy), 1023.0).state, State::Working);
        assert_eq!(derive(&base(PresenceStatus::Idle), 1023.0).state, State::Idle);
        let mut early = base(PresenceStatus::Busy);
        early.presence.as_mut().unwrap().observed_at = 1015.0;
        assert_eq!(derive(&early, 1016.0).state, State::WaitingOnHuman, "not settled yet");
        let mut older = base(PresenceStatus::Busy);
        older.presence.as_mut().unwrap().status_updated_at = Some(1011.0);
        assert_eq!(derive(&older, 1023.0).state, State::WaitingOnHuman, "status predates the hook");
        assert_eq!(derive(&base(PresenceStatus::Waiting), 1023.0).state, State::WaitingOnHuman);
        let mut exact = base(PresenceStatus::Busy);
        exact.hooks.waiting_tool_id = Some("toolu_1".into());
        assert_eq!(derive(&exact, 1023.0).state, State::WaitingOnHuman, "exact ids keep transcript proof");
        let mut elicit = base(PresenceStatus::Busy);
        elicit.hooks.waiting_for = Some("elicitation".into());
        assert_eq!(derive(&elicit, 1023.0).state, State::WaitingOnHuman, "only permission waits");
        let mut invalid = base(PresenceStatus::Busy);
        invalid.presence.as_mut().unwrap().valid = false;
        assert_ne!(derive(&invalid, 1023.0).state, State::Working, "invalid provenance stays fail closed");
    }

    #[test]
    fn presence_pending_input_uses_status_edge_has_bound_and_preserves_waiting() {
        for status in [
            PresenceStatus::Idle,
            PresenceStatus::Waiting,
            PresenceStatus::Shell,
            PresenceStatus::Busy,
        ] {
            let mut i = presence(status);
            i.presence.as_mut().unwrap().main_turn_open = Some(false);
            i.latest_start = Some(1000.0);
            i.hooks.waiting_at = Some(980.0);
            for now in [1000.0, 1001.0, 1002.0, 1009.9] {
                // The tick observes the same status again; freshness is not
                // evidence that the queued body/Enter started the next turn.
                i.presence.as_mut().unwrap().observed_at = now;
                let state = derive(&i, now);
                assert_eq!(state.state, State::Working);
                assert!(!state.compatibility_idle(true, true));
                i.previous = Some(state);
            }
            let expected = match status {
                PresenceStatus::Waiting => State::WaitingOnHuman,
                PresenceStatus::Idle => State::Idle,
                _ => State::WorkingBackground,
            };
            assert_eq!(derive(&i, 1010.0).state, expected, "pending is bounded");
            i.presence.as_mut().unwrap().status = PresenceStatus::Idle;
            i.presence.as_mut().unwrap().status_updated_at = Some(1002.0);
            i.previous = None;
            assert_eq!(
                derive(&i, 1004.0).state,
                State::Idle,
                "new status closes delivery gap"
            );
        }
    }

    #[test]
    fn presence_rollback_and_unknown_compatibility_follow_pty() {
        let mut i = presence(PresenceStatus::Idle);
        let idle = derive(&i, 1000.0);
        assert!(idle.compatibility_idle(false, true));
        assert!(!idle.compatibility_idle(false, false));
        assert!(idle.compatibility_idle(true, false));
        i.presence.as_mut().unwrap().valid = false;
        let unknown = derive(&i, 1000.0);
        assert_eq!(unknown.state, State::Unknown);
        assert!(!unknown.compatibility_idle(false, true));
        assert!(unknown.compatibility_idle(true, true));
        let mut r = relay(RelayStatus::Idle);
        r.relay.as_mut().unwrap().backend_connected = false;
        assert!(!derive(&r, 1000.0).compatibility_idle(false, true));
    }

    #[test]
    fn relay_ordering_epochs_and_coalesced_turns() {
        let epoch = uuid::Uuid::new_v4().to_string();
        let next_epoch = uuid::Uuid::new_v4().to_string();
        let mut c = StateCell::new(0.0, Some(42));
        c.note_input(900.0);
        let mut r = RelaySnapshot {
            backend_connected: true,
            turn_seq: 1,
            turn_started_at: Some(901.0),
            foreground: RelayStatus::Idle,
            last_turn: LastTurn {
                ended_at: Some(980.0),
                status: Some(TurnStatus::Completed),
            },
            ..Default::default()
        };
        let applied = c.apply(report(&epoch, 2, r.clone()), 990.0).unwrap();
        assert!(applied.started && applied.ended);
        assert_eq!(
            c.inputs.turn_seq, 1,
            "send plus engine confirmation counts once"
        );
        assert_eq!(c.recompute(990.0).state, State::Idle);
        r.foreground = RelayStatus::Active;
        assert!(
            !c.apply(report(&epoch, 1, r.clone()), 991.0)
                .unwrap()
                .accepted
        );
        assert!(
            !c.apply(report(&epoch, 2, r.clone()), 991.0)
                .unwrap()
                .accepted
        );
        assert_eq!(
            c.recompute(991.0).state,
            State::Idle,
            "late start never replaces completed snapshot"
        );
        r.turn_seq = 3;
        r.turn_started_at = Some(995.0);
        c.apply(report(&epoch, 3, r.clone()), 996.0).unwrap();
        assert_eq!(
            c.inputs.turn_seq, 3,
            "coalesced starts retained by producer counter"
        );
        c.apply(
            report(
                &next_epoch,
                1,
                RelaySnapshot {
                    backend_connected: true,
                    ..Default::default()
                },
            ),
            998.0,
        )
        .unwrap();
        assert!(
            !c.apply(report(&epoch, 100, r), 999.0).unwrap().accepted,
            "retired epoch cannot return"
        );
        let after = c.inputs.turn_seq;
        c.apply(
            report(
                &next_epoch,
                2,
                RelaySnapshot {
                    backend_connected: true,
                    ..Default::default()
                },
            ),
            1000.0,
        )
        .unwrap();
        assert_eq!(c.inputs.turn_seq, after, "heartbeats are not new turns");
    }

    #[test]
    fn hooks_clear_wait_error_continue_and_ignore_late_edges() {
        let mut c = StateCell::new(0.0, Some(42));
        c.apply(hook(HookEvent::UserPromptSubmit, 900.0), 900.0)
            .unwrap();
        c.apply(hook(HookEvent::PermissionRequest, 910.0), 910.0)
            .unwrap();
        assert_eq!(c.recompute(915.0).state, State::WaitingOnHuman);
        c.apply(hook(HookEvent::StopFailure, 920.0), 920.0).unwrap();
        assert_eq!(c.recompute(925.0).state, State::Errored);
        c.apply(hook(HookEvent::UserPromptSubmit, 930.0), 930.0)
            .unwrap();
        assert_eq!(c.recompute(935.0).state, State::Working);
        let old = c.apply(hook(HookEvent::Stop, 925.0), 935.0).unwrap();
        assert!(
            !old.ended,
            "late Stop must not stamp semantic idle for a newer turn"
        );
        assert_eq!(c.recompute(935.0).state, State::Working);
        assert!(
            !c.apply(hook(HookEvent::UserPromptSubmit, 900.0), 940.0)
                .unwrap()
                .accepted
        );
        c.apply(
            Report::Hook {
                event: HookEvent::Stop,
                payload: HookPayload {
                    observed_at: Some(945.0),
                    continuing: true,
                    ..Default::default()
                },
            },
            945.0,
        )
        .unwrap();
        assert_eq!(c.recompute(948.0).state, State::Working);
        assert_eq!(c.inputs.turn_seq, 3);
    }

    #[test]
    fn no_turn_requires_submitted_quiet_input_and_never_covers_a_real_start() {
        let mut c = StateCell::new(0.0, None);
        c.inputs = relay(RelayStatus::Idle);
        c.inputs.legacy.pty_idle = true;
        c.inputs.relay.as_mut().unwrap().observed_at = 100.0;
        c.inputs.relay.as_mut().unwrap().last_turn.ended_at = Some(90.0);
        c.note_input(100.0);
        let pending = c.recompute(116.0);
        assert_eq!(pending.state, State::Idle);
        assert_eq!(pending.detail.input_pending, Some(true));
        assert_eq!(pending.detail.no_turn_at, None, "queued input has no delivery proof");
        c.note_submitted(100.0, 116.0);
        assert_eq!(c.recompute(130.0).detail.no_turn_at, None);
        c.inputs.legacy.pty_idle = false;
        assert_eq!(c.recompute(132.0).detail.no_turn_at, None, "busy terminal cannot escape");
        c.inputs.legacy.pty_idle = true;
        assert_eq!(c.recompute(132.0).detail.no_turn_at, Some(131.0));
        c.engine_starts(1, 133.0);
        assert_eq!(c.recompute(150.0).detail.no_turn_at, None, "a real start revokes no_turn");
        // Hooks-only old Claude sessions can also consume empty Enter without Stop.
        let mut hooks = StateCell::new(0.0, None);
        hooks.inputs.hooks.stop_at = Some(90.0);
        hooks.inputs.legacy.pty_idle = true;
        hooks.note_input(100.0);
        hooks.note_submitted(100.0, 100.0);
        assert_eq!(hooks.recompute(116.0).detail.no_turn_at, Some(115.0));
        // A stale delivery token cannot acknowledge newer queued input.
        c.note_input(160.0);
        c.note_submitted(100.0, 170.0);
        assert_eq!(c.inputs.delivery.as_ref().unwrap().submitted_at, None);
        let seq = c.inputs.turn_seq;
        let start = c.inputs.latest_start;
        c.note_command(180.0);
        c.note_submitted(180.0, 181.0);
        c.inputs.relay.as_mut().unwrap().observed_at = 196.0;
        assert_eq!(c.inputs.turn_seq, seq);
        assert_eq!(c.inputs.latest_start, start, "local commands don't manufacture a turn start");
        assert_eq!(c.recompute(197.0).detail.no_turn_at, Some(196.0));
    }

    #[test]
    fn same_second_relay_start_reconciles_fractional_input_without_reusing_old_end() {
        let mut c = StateCell::new(0.0, None);
        let epoch = uuid::Uuid::new_v4().to_string();
        let mut snapshot = RelaySnapshot {
            backend_connected: true, foreground: RelayStatus::Idle,
            turn_seq: 1, turn_started_at: Some(99.0),
            last_turn: LastTurn { ended_at: Some(100.0), status: Some(TurnStatus::Completed) },
            ..Default::default()
        };
        c.apply(report(&epoch, 1, snapshot.clone()), 100.1).unwrap();
        c.note_input(100.8);
        // Rounding alone would incorrectly reuse turn 1 here.
        c.apply(report(&epoch, 2, snapshot.clone()), 101.0).unwrap();
        assert_eq!(c.inputs.latest_start, Some(100.8));
        assert_eq!(crate::continuous::completion::codex_drain_relay_finished_after(&c, 100.8, 116.0), Some(false));
        snapshot.turn_seq = 2;
        snapshot.turn_started_at = Some(100.0);
        c.apply(report(&epoch, 3, snapshot), 102.0).unwrap();
        let state = c.recompute(103.0);
        assert_eq!(state.state, State::Idle);
        assert_eq!(state.latest_start_at, Some(100.0));
        assert_eq!(state.last_turn.ended_at, Some(100.0));
        assert_eq!(crate::continuous::completion::codex_drain_relay_finished_after(&c, 100.8, 103.0), Some(true));
    }

    #[test]
    fn relay_idle_heartbeats_cannot_complete_queued_input() {
        let mut c = StateCell::new(0.0, None);
        let epoch = uuid::Uuid::new_v4().to_string();
        let mut snapshot = RelaySnapshot {
            backend_connected: true, foreground: RelayStatus::Idle,
            turn_seq: 1, turn_started_at: Some(90.0),
            last_turn: LastTurn { ended_at: Some(95.0), status: Some(TurnStatus::Completed) },
            ..Default::default()
        };
        c.apply(report(&epoch, 1, snapshot.clone()), 99.0).unwrap();
        c.note_input(100.0);
        assert_eq!(derive(&c.inputs, 114.0).state, State::Working);
        assert_eq!(derive(&c.inputs, 116.0).state, State::Idle,
            "the hold expires even without another heartbeat");
        assert_eq!(derive(&c.inputs, 190.0).state, State::Unknown,
            "an expired delivery hold cannot turn stale relay data into idle");
        for (seq, at) in [(2, 101.0), (3, 104.0), (4, 114.0)] {
            c.apply(report(&epoch, seq, snapshot.clone()), at).unwrap();
            let state = c.recompute(at);
            assert_eq!(state.state, State::Working, "heartbeats cannot end a pending input");
            assert_eq!(state.turn_seq, 2);
        }
        let escaped = c.recompute(116.0);
        assert_eq!(escaped.state, State::Idle,
            "an empty submit or command that starts no turn must escape the hold");
        assert_eq!(escaped.latest_start_at, Some(100.0));
        assert!(escaped.last_turn.ended_at < escaped.latest_start_at,
            "idle must carry evidence that the newly accepted turn has not ended");
        snapshot.turn_seq = 2;
        snapshot.turn_started_at = Some(161.0);
        snapshot.last_turn = LastTurn { ended_at: Some(162.0), status: Some(TurnStatus::Completed) };
        c.apply(report(&epoch, 5, snapshot), 164.0).unwrap();
        let state = c.recompute(164.0);
        assert_eq!(state.state, State::Idle);
        assert_eq!(state.turn_seq, 2);
    }

    #[test]
    fn idle_prompt_is_not_a_human_wait_including_restored_edges() {
        let mut c = StateCell::new(0.0, None);
        c.apply(hook(HookEvent::UserPromptSubmit, 900.0), 900.0).unwrap();
        c.apply(hook(HookEvent::Stop, 910.0), 910.0).unwrap();
        let notice = |kind: &str, at: f64| Report::Hook {
            event: HookEvent::Notification,
            payload: HookPayload { observed_at: Some(at), notification_type: Some(kind.into()), ..Default::default() },
        };
        assert!(!c.apply(notice("idle_prompt", 970.0), 970.0).unwrap().accepted);
        assert_eq!(c.recompute(970.0).state, State::Idle);
        c.inputs.hooks.waiting_at = Some(970.0);
        c.inputs.hooks.waiting_for = Some("idle_prompt".into());
        assert_eq!(c.recompute(975.0).state, State::Idle, "old sidecar observations must not retain the false wait");
        c.apply(notice("permission_prompt", 980.0), 980.0).unwrap();
        assert_eq!(c.recompute(980.0).state, State::WaitingOnHuman);
    }

    #[test]
    fn normalized_claude_stop_preserves_background_age_and_completion_history() {
        // Shared with the Python adapter test: a normalized 2.1.291-schema Stop.
        let mut fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../mcp_server/tests/fixtures/claude-hooks/Stop.normalized.json"
        ))
        .unwrap();
        let mut c = StateCell::new(0.0, Some(42));
        c.apply(hook(HookEvent::UserPromptSubmit, 990.0), 990.0)
            .unwrap();
        let applied = c
            .apply(serde_json::from_value(fixture.clone()).unwrap(), 1000.0)
            .unwrap();
        assert!(applied.accepted && applied.ended && !applied.started);
        assert_eq!(
            applied.transcript_path.as_deref(),
            Some("/fixture/project/engine-session.jsonl")
        );
        let state = c.recompute(1000.0);
        assert_eq!(state.state, State::WorkingBackground);
        assert_eq!(state.last_turn.status, Some(TurnStatus::Completed));
        assert_eq!(state.background.jobs.len(), 4);
        assert_eq!(state.background.crons.len(), 1);
        assert!(state.background.jobs.iter().all(|j| j.wakes_agent));

        fixture["payload"]["observed_at"] = serde_json::json!(1010.0);
        for job in fixture["payload"]["background"]["jobs"]
            .as_array_mut()
            .unwrap()
        {
            job["first_seen_at"] = serde_json::json!(1010.0);
        }
        c.apply(serde_json::from_value(fixture.clone()).unwrap(), 1010.0)
            .unwrap();
        assert!(c
            .inputs
            .background
            .jobs
            .iter()
            .all(|job| job.first_seen_at == 1000.0));
        fixture["payload"]["observed_at"] = serde_json::json!(1020.0);
        fixture["payload"]["background"]["jobs"] = serde_json::json!([]);
        c.apply(serde_json::from_value(fixture).unwrap(), 1020.0)
            .unwrap();
        let state = c.recompute(1020.0);
        assert_eq!(
            state.state,
            State::Idle,
            "scheduled crons alone do not imply live work"
        );
        assert_eq!(state.background.ended.len(), 4);
        assert!(state
            .background
            .ended
            .iter()
            .all(|job| job.ended_at == 1020.0));
    }

    #[test]
    fn hook_adapter_metadata_is_bounded_and_not_published() {
        for (field, limit) in [
            ("source", 256),
            ("last_assistant_message", 4096),
            ("error_details", 4096),
        ] {
            let mut c = StateCell::new(0.0, Some(42));
            let mut value = serde_json::json!({"kind":"hook", "event":"StopFailure",
                "payload":{"observed_at":1000.0, "error_kind":"rate_limit", "stop_hook_active":false}});
            value["payload"][field] = serde_json::json!("x".repeat(limit));
            c.apply(serde_json::from_value(value.clone()).unwrap(), 1000.0)
                .unwrap();
            let state = serde_json::to_value(c.recompute(1000.0)).unwrap();
            assert_eq!(state["state"], "errored");
            assert_eq!(state["detail"]["error_kind"], "rate_limit");
            assert!(!state.to_string().contains(&"x".repeat(limit)));
            value["payload"][field] = serde_json::json!("x".repeat(limit + 1));
            assert!(
                c.apply(serde_json::from_value(value).unwrap(), 1001.0)
                    .is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn background_history_is_bounded_and_incomplete_does_not_prove_ending() {
        let mut bg = Background::default();
        for n in 0..12 {
            bg.update(
                Background {
                    complete: true,
                    jobs: vec![job(&n.to_string())],
                    ..Default::default()
                },
                1000.0 + n as f64,
            );
        }
        assert_eq!(bg.ended.len(), 10);
        assert_eq!(bg.ended.first().unwrap().id, "1");
        bg.update(Background::default(), 1020.0);
        assert_eq!(bg.ended.len(), 10);
        assert!(!bg.ended.iter().any(|j| j.id == "11"));
    }

    fn session_state() -> DaemonState {
        let mut params =
            crate::session::SpawnParams::new("ts-agent-state", "agent-state", "/bin/sleep");
        params.args = vec!["120".into()];
        let session = DaemonSession::spawn(params).unwrap();
        let mut state = DaemonState::new();
        state.sessions.insert(session.uid.clone(), session);
        state
    }

    #[test]
    fn split_idle_osc_survives_fanout_and_state_sidecar_adoption() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = session_state();
        let uid = "ts-agent-state";
        let session = state.sessions.get_mut(uid).unwrap();
        session.session_type = "antigravity".into();
        session.transcript_path = Some("/fixture/transcript.jsonl".into());
        let now = unix_now();
        {
            let mut cell = session.agent_state.lock().unwrap();
            cell.inputs.spawned_at = now - 60.0;
            cell.apply_agy_prompt(now - 4.0).unwrap();
            cell.apply_agy_osc(false, vec![osc("working", None, None, now - 3.0)]);
        }
        session.fanout.push(b"\x1b]7501;state=id");
        let record = RestartRecord::capture(session);
        assert_eq!(record.state, State::Working);
        crate::fanout_persist::save_rings(&state, dir.path()).unwrap();
        let mut adopted = StateCell::new(now, Some(42));
        record.restore(&mut adopted, legacy(&state.sessions[uid]), now);
        let fanout = crate::session::PtyByteFanout::new(1024);
        fanout.seed_agy_osc(crate::fanout_persist::take_agy_osc(dir.path(), uid).unwrap());
        fanout.push(b"le:app=antigravity\x07");
        let (overflow, events) = fanout.take_agy_osc();
        assert!(!overflow);
        assert_eq!(events.len(), 1, "the adopted tracker must complete the partial OSC");
        adopted.apply_agy_osc(overflow, events);
        let result = adopted.recompute(unix_now() + 2.0);
        assert_eq!(result.state, State::Idle, "{result:?}");
        assert_eq!(result.last_turn.status, Some(TurnStatus::Interrupted));
        assert_eq!(result.turn_seq, 1);
    }

    #[test]
    fn cached_native_identity_blocks_reads_before_presence_tick() {
        let mut state = session_state();
        let s = state.sessions.get_mut("ts-agent-state").unwrap();
        let original = "11111111-1111-4111-8111-111111111111";
        let replacement = "22222222-2222-4222-8222-222222222222";
        s.transcript_path = Some(format!("/fixture/{original}.jsonl"));
        let mut p = presence(PresenceStatus::Idle).presence.unwrap();
        p.native_session_id = Some(original.into());
        s.agent_state.lock().unwrap().inputs.presence = Some(p);
        assert_eq!(read_only(s).state, State::Idle);
        s.transcript_path = Some(format!("/fixture/{replacement}.jsonl"));
        assert_eq!(read_only(s).state, State::Unknown);
        assert!(s.agent_state.lock().unwrap().inputs.presence.as_ref().unwrap().valid,
            "dry-run does not mutate the cached presence");
        let unknown = current(s);
        assert_eq!(unknown.state, State::Unknown);
        assert!(unix_now() - unknown.since < 1.0, "binding loss starts a fresh source outage");
        let mut cell = s.agent_state.lock().unwrap();
        let p = cell.inputs.presence.as_mut().unwrap();
        p.native_session_id = Some(replacement.into());
        p.valid = true; // Next matching reader sample.
        drop(cell);
        assert_eq!(current(s).state, State::Idle);
        // Even old engines without a presence sessionId must not carry
        // timestamped transcript evidence across a rebind before the next tick.
        {
            let mut cell = s.agent_state.lock().unwrap();
            let p = cell.inputs.presence.as_mut().unwrap();
            p.native_session_id = None;
            p.transcript_evidence_path = s.transcript_path.as_ref().map(PathBuf::from);
            p.transcript_end = Some(LastTurn { ended_at: Some(1000.0), status: Some(TurnStatus::Completed) });
        }
        s.transcript_path = Some(format!("/fixture/{original}.jsonl"));
        assert_eq!(read_only(s).state, State::Unknown);
    }

    #[test]
    fn confirmed_hook_stale_idle_blocks_rotation_and_publishes_working() {
        let mut state = session_state();
        let uid = "ts-agent-state";
        state.sessions.get_mut(uid).unwrap().transcript_path = Some("/fixture/transcript.jsonl".into());
        let now = unix_now();
        {
            let mut c = state.sessions[uid].agent_state.lock().unwrap();
            c.inputs.spawned_at = now - 3601.0; // Lifecycle fixture predates these hooks.
            c.inputs.presence = Some(PresenceObs {
                valid: true, status: PresenceStatus::Idle,
                observed_at: now, status_updated_at: Some(now - 3600.0), native_session_id: None,
                engine_version: None, waiting_for: None,
                main_turn_open: None, transcript_error: None, transcript_end: None, transcript_evidence_path: None, wait_resolution: None,
            });
            c.apply(hook(HookEvent::Stop, now - 1800.0), now).unwrap();
            c.apply(hook(HookEvent::UserPromptSubmit, now - 60.0), now).unwrap();
        }
        let preview = read_only(&state.sessions[uid]);
        assert_eq!(preview.state, State::Working);
        assert_eq!(current(&state.sessions[uid]).state, preview.state);
        assert_eq!(crate::rotation::boundary(&state, uid, Duration::ZERO, Duration::ZERO),
            Err("not idle (working)".into()));
        let (rx, _guard) = state.manifest_watcher.subscribe();
        let snapshot = snapshot(&state);
        assert_eq!(snapshot[uid].state, State::Working);
        {
            let mut c = state.sessions[uid].agent_state.lock().unwrap();
            c.apply(hook(HookEvent::Stop, now), now).unwrap();
        }
        recompute_and_publish(&state, uid);
        flush_publishes(&state);
        let ManifestDiff::Updated { entry, .. } = rx.try_recv().unwrap() else {
            panic!("closed-turn state update");
        };
        assert_eq!(entry["agent_state"]["state"], "idle");
    }

    #[test]
    fn claude_presence_tick_publishes_status_and_source_loss_for_existing_session() {
        let dir = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(session_state()));
        let uid = "ts-agent-state";
        let (pid, identity, rx, _guard) = {
            let st = state.lock().unwrap();
            *st.agent_state_runtime.presence.lock().unwrap() = crate::claude_presence::Reader::new(
                dir.path().to_path_buf(),
                PathBuf::from("/proc"),
            );
            let s = &st.sessions[uid];
            let identity = s.agent_state.lock().unwrap().child_start_time.unwrap();
            let (rx, guard) = st.manifest_watcher.subscribe();
            snapshot(&st);
            (s.pid, identity, rx, guard)
        };
        let path = dir.path().join(format!("{pid}.json"));
        let since = unix_now().floor() - 10.0;
        let mut file = serde_json::json!({"pid":pid,"procStart":identity.to_string(),"kind":"interactive","version":"2.1.291","status":"waiting","waitingFor":"permission prompt","statusUpdatedAt":since * 1000.0});
        std::fs::write(&path, file.to_string()).unwrap();
        tick(&state).unwrap();
        let ManifestDiff::Updated { entry, .. } = rx.try_recv().unwrap() else {
            panic!("state update");
        };
        assert_eq!(entry["agent_state"]["state"], "waiting-on-human");
        assert_eq!(entry["agent_state"]["source"], "presence");
        assert_eq!(
            entry["agent_state"]["detail"]["waiting_for"],
            "permission prompt"
        );
        tick(&state).unwrap();
        assert!(
            rx.try_recv().is_err(),
            "unchanged status heartbeat does not publish"
        );
        file["status"] = "idle".into();
        std::fs::write(&path, file.to_string()).unwrap();
        tick(&state).unwrap();
        let next = current(&state.lock().unwrap().sessions[uid]);
        assert_eq!(next.state, State::Idle);
        assert_eq!(next.since, since);
        std::fs::remove_file(&path).unwrap();
        tick(&state).unwrap();
        assert_eq!(
            current(&state.lock().unwrap().sessions[uid]).state,
            State::Unknown
        );
    }

    #[test]
    fn publication_suppresses_heartbeats_but_keeps_turn_and_stall_edges() {
        let state = session_state();
        let uid = "ts-agent-state";
        let (rx, _guard) = state.manifest_watcher.subscribe();
        snapshot(&state);
        let cell = &state.sessions[uid].agent_state;
        let epoch = uuid::Uuid::new_v4().to_string();
        let now = unix_now();
        let r = RelaySnapshot {
            backend_connected: true,
            foreground: RelayStatus::Active,
            turn_seq: 1,
            turn_started_at: Some(now - 10.0),
            ..Default::default()
        };
        cell.lock()
            .unwrap()
            .apply(report(&epoch, 1, r.clone()), now)
            .unwrap();
        recompute_and_publish(&state, uid);
        flush_publishes(&state);
        assert!(matches!(
            rx.try_recv().unwrap(),
            ManifestDiff::Updated { .. }
        ));
        cell.lock()
            .unwrap()
            .apply(report(&epoch, 2, r.clone()), now + 0.1)
            .unwrap();
        recompute_and_publish(&state, uid);
        flush_publishes(&state);
        assert!(rx.try_recv().is_err(), "observation-only heartbeat");
        let mut next = r;
        next.turn_seq = 2;
        next.turn_started_at = Some(now - 1.0);
        cell.lock()
            .unwrap()
            .apply(report(&epoch, 3, next), now + 0.2)
            .unwrap();
        recompute_and_publish(&state, uid);
        flush_publishes(&state);
        assert!(
            rx.try_recv().is_ok(),
            "new turn while still working must publish"
        );
        {
            let mut c = cell.lock().unwrap();
            c.inputs.latest_start = Some(now - 1000.0);
            c.inputs.last_progress_at = Some(now - 1000.0);
        }
        recompute_and_publish(&state, uid);
        flush_publishes(&state);
        let ManifestDiff::Updated { entry, .. } = rx.try_recv().unwrap() else {
            panic!("updated");
        };
        assert!(entry["agent_state"]["stalled_since"].is_number());
    }

    #[test]
    fn sidecar_round_trip_preserves_state_and_rejects_replacement_or_other_boot() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = session_state();
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let uid = "ts-agent-state";
        // Whole seconds make the exact structural equality below independent
        // of sub-microsecond f64 rounding in JSON deserialization.
        let now = unix_now().floor();
        {
            let mut c = state.sessions[uid].agent_state.lock().unwrap();
            c.owner_typed = true;
            c.inputs.spawned_at = now - 60.0;
            c.apply(hook(HookEvent::UserPromptSubmit, now - 20.0), now)
                .unwrap();
            c.apply(hook(HookEvent::Stop, now - 10.0), now).unwrap();
            c.inputs.background.update(
                Background {
                    complete: true,
                    crons: vec![Cron {
                        id: "cron".into(),
                        schedule: "* * * * *".into(),
                        recurring: true,
                    }],
                    ..Default::default()
                },
                now - 10.0,
            );
        }
        let before = current(&state.sessions[uid]);
        assert_eq!((before.state, before.turn_seq), (State::Idle, 1));
        let state = Arc::new(Mutex::new(state));
        save_checked(&state).unwrap();
        let state = state.lock().unwrap();
        let identity = state.sessions[uid]
            .agent_state
            .lock()
            .unwrap()
            .child_start_time;
        *state.sessions[uid].agent_state.lock().unwrap() = StateCell::new(now, identity);
        assert_eq!(restore(&state).unwrap(), 1);
        assert!(state.sessions[uid].agent_state.lock().unwrap().owner_typed);
        let after = current(&state.sessions[uid]);
        assert_eq!(before, after);
        state.sessions[uid].agent_state.lock().unwrap().owner_typed = false;
        state.sessions[uid]
            .agent_state
            .lock()
            .unwrap()
            .child_start_time = Some(u64::MAX);
        assert_eq!(restore(&state).unwrap(), 0);
        assert!(!state.sessions[uid].agent_state.lock().unwrap().owner_typed);
        state.sessions[uid]
            .agent_state
            .lock()
            .unwrap()
            .child_start_time = identity;
        let path = path(&state).unwrap();
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        value["boot_id"] = "another boot".into();
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(restore(&state).unwrap(), 0);
    }

    #[test]
    fn agy_osc_overflow_is_not_restored_from_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = session_state();
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let uid = "ts-agent-state";
        let now = unix_now();
        state.sessions[uid].agent_state.lock().unwrap().inputs.agy_osc_overflow = true;
        let state = Arc::new(Mutex::new(state));
        save_checked(&state).unwrap();
        let state = state.lock().unwrap();
        let sidecar = path(&state).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        assert!(value["sessions"][uid].get("agy_osc_overflow").is_none());
        // Older snapshots may contain a latched bit: ignore it on restore.
        value["sessions"][uid]["agy_osc_overflow"] = true.into();
        std::fs::write(&sidecar, serde_json::to_vec(&value).unwrap()).unwrap();
        let identity = state.sessions[uid].agent_state.lock().unwrap().child_start_time;
        *state.sessions[uid].agent_state.lock().unwrap() = StateCell::new(now, identity);
        assert_eq!(restore(&state).unwrap(), 1);
        assert!(!state.sessions[uid].agent_state.lock().unwrap().inputs.agy_osc_overflow);
    }

    #[test]
    fn manifest_snapshot_and_health_expose_current_agent_state() {
        use crate::control::dispatch::{dispatch_request, DispatchOutcome};
        use crate::control::protocol::{Caller, Request};
        let state = Arc::new(Mutex::new(session_state()));
        let request = |method: &str| Request {
            id: "state-wire".into(),
            method: method.into(),
            caller: Caller::operator("op-default"),
            params: serde_json::json!({}),
        };
        let DispatchOutcome::ManifestWatchStream { handle, .. } =
            dispatch_request(&state, &request("manifest.watch"))
        else {
            panic!("manifest stream");
        };
        assert_eq!(
            handle.initial_snapshot["agent_states"]["ts-agent-state"]["state"],
            "starting"
        );
        assert_eq!(
            handle.initial_snapshot["agent_states"]["ts-agent-state"]["source"],
            "pty"
        );
        let DispatchOutcome::Done(response) = dispatch_request(&state, &request("daemon.health"))
        else {
            panic!("health reply");
        };
        let health = serde_json::to_value(response).unwrap();
        assert_eq!(health["result"]["sessions_by_state"]["starting"], 1);
        let now = unix_now();
        {
            let st = state.lock().unwrap();
            let mut c = st.sessions["ts-agent-state"].agent_state.lock().unwrap();
            c.inputs.spawned_at = now - 10.0;
            c.apply(hook(HookEvent::UserPromptSubmit, now - 3.0), now)
                .unwrap();
            c.apply(hook(HookEvent::Stop, now - 2.0), now).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        state.lock().unwrap().daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        tick(&state).unwrap();
        let ManifestDiff::Updated { entry, .. } = handle.diff_rx.try_recv().unwrap() else {
            panic!("state diff");
        };
        assert_eq!(entry["agent_state"]["state"], "idle");
        assert_eq!(entry["agent_state"]["turn_seq"], 1);
        let stored: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("daemon-agent-state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["sessions"]["ts-agent-state"]["turn_seq"], 1);
    }

    #[test]
    fn fifty_sessions_seed_silently_and_coalesce_to_bounded_ticks() {
        let mut state = DaemonState::new();
        for n in 0..50 {
            let uid = format!("ts-state-burst-{n}");
            let mut params = crate::session::SpawnParams::new(&uid, "burst", "/bin/sleep");
            params.args = vec!["120".into()];
            let session = DaemonSession::spawn(params).unwrap();
            state.sessions.insert(uid, session);
        }
        let now = unix_now(); // All children now exist before their hook events.
        let (rx, _guard) = state.manifest_watcher.subscribe();
        let state = Arc::new(Mutex::new(state));
        tick(&state).unwrap();
        assert!(
            rx.try_recv().is_err(),
            "first tick is a silent baseline for all 50 sessions"
        );
        assert_eq!(
            state
                .lock()
                .unwrap()
                .manifest_watcher
                .subscriber_slot_count(),
            1
        );
        {
            let st = state.lock().unwrap();
            for (uid, session) in &st.sessions {
                for round in 1..=3 {
                    session
                        .agent_state
                        .lock()
                        .unwrap()
                        .apply(
                            hook(HookEvent::UserPromptSubmit, now + round as f64 / 10.0),
                            now + 1.0,
                        )
                        .unwrap();
                    recompute_and_publish(&st, uid);
                }
            }
            assert!(
                rx.try_recv().is_err(),
                "RPC-shaped recomputations do not broadcast a burst"
            );
            let publisher = st.agent_state_runtime.publisher.lock().unwrap();
            assert_eq!(publisher.pending.len(), 50);
            assert_eq!(publisher.order.len(), 50, "one queue entry per UID");
        }
        let mut seen = BTreeSet::new();
        for _ in 0..7 {
            tick(&state).unwrap();
            let updates: Vec<_> = rx.try_iter().collect();
            assert!(updates.len() <= MAX_STATE_DIFFS_PER_TICK);
            for update in updates {
                let ManifestDiff::Updated { uid, entry } = update else {
                    panic!("state update");
                };
                assert_eq!(
                    entry["agent_state"]["turn_seq"], 3,
                    "only latest value is sent"
                );
                assert!(
                    seen.insert(uid),
                    "no duplicate emission without a state change"
                );
            }
            assert_eq!(
                state
                    .lock()
                    .unwrap()
                    .manifest_watcher
                    .subscriber_slot_count(),
                1
            );
        }
        assert_eq!(
            seen.len(),
            50,
            "bounded draining must also make progress for every session"
        );
    }

    #[test]
    fn sidecar_rewrites_poll_freshness_only_every_30s_but_real_changes_next_tick() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = session_state();
        st.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let uid = "ts-agent-state";
        let presence_at = |st: &DaemonState, at: f64, status: PresenceStatus| {
            let mut c = st.sessions[uid].agent_state.lock().unwrap();
            let mut p = presence(status).presence.unwrap();
            p.observed_at = at;
            c.inputs.presence = Some(p);
            let bg = &mut c.inputs.background;
            bg.observed_at = Some(at);
        };
        presence_at(&st, 1000.0, PresenceStatus::Idle);
        let state = Arc::new(Mutex::new(st));
        let writes = std::cell::RefCell::new(Vec::<String>::new());
        let write = |_: &std::path::Path, json: &str| {
            writes.borrow_mut().push(json.to_string());
            Ok(())
        };
        let start = Instant::now();
        persist_with(&state, false, start, write).unwrap();
        assert_eq!(writes.borrow().len(), 1, "first tick writes the baseline");
        // Polls refresh observed_at every 5 s: no rewrite inside 30 s.
        for n in 1..=5u64 {
            presence_at(&*state.lock().unwrap(), 1000.0 + 5.0 * n as f64, PresenceStatus::Idle);
            persist_with(&state, false, start + Duration::from_secs(5 * n), write).unwrap();
        }
        assert_eq!(writes.borrow().len(), 1, "poll freshness alone waits");
        // Past 30 s since the last write, freshness is written.
        presence_at(&*state.lock().unwrap(), 1030.0, PresenceStatus::Idle);
        persist_with(&state, false, start + Duration::from_secs(30), write).unwrap();
        assert_eq!(writes.borrow().len(), 2);
        let json: serde_json::Value = serde_json::from_str(writes.borrow().last().unwrap()).unwrap();
        assert_eq!(json["sessions"][uid]["presence"]["observed_at"], 1030.0, "the file keeps real freshness");
        // A real change (status) persists on the very next tick.
        presence_at(&*state.lock().unwrap(), 1035.0, PresenceStatus::Busy);
        persist_with(&state, false, start + Duration::from_secs(35), write).unwrap();
        assert_eq!(writes.borrow().len(), 3, "a status edge is not a heartbeat");
        // A checked restart flush always writes current values.
        presence_at(&*state.lock().unwrap(), 1036.0, PresenceStatus::Busy);
        persist_with(&state, true, start + Duration::from_secs(36), write).unwrap();
        assert_eq!(writes.borrow().len(), 4);
    }

    #[test]
    fn sidecar_skips_pty_clock_churn_debounces_and_writes_outside_state_lock() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = session_state();
        st.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let state = Arc::new(Mutex::new(st));
        let writes = std::cell::RefCell::new(Vec::new());
        let write = |_: &std::path::Path, json: &str| {
            assert!(
                state.try_lock().is_ok(),
                "fsync callback must not hold DaemonState"
            );
            writes.borrow_mut().push(json.to_string());
            Ok(())
        };
        let start = Instant::now();
        persist_with(&state, false, start, write).unwrap();
        for n in 1..=6 {
            *state.lock().unwrap().sessions["ts-agent-state"]
                .last_activity_at
                .lock()
                .unwrap() = Some(Instant::now());
            persist_with(&state, false, start + Duration::from_secs(n), write).unwrap();
        }
        assert_eq!(
            writes.borrow().len(),
            1,
            "PTY repaint clocks do not dirty restart facts"
        );
        let json: serde_json::Value = serde_json::from_str(&writes.borrow()[0]).unwrap();
        let record = &json["sessions"]["ts-agent-state"];
        for key in [
            "inputs",
            "previous",
            "legacy",
            "published",
            "last_progress_at",
        ] {
            assert!(
                record.get(key).is_none(),
                "transient {key} must not be persisted"
            );
        }
        state.lock().unwrap().sessions["ts-agent-state"]
            .input_handle()
            .stamp_activity();
        persist_with(&state, false, start + Duration::from_secs(7), write).unwrap();
        assert_eq!(
            writes.borrow().len(),
            1,
            "dirty record waits for 5-second debounce"
        );
        persist_with(&state, false, start + Duration::from_secs(10), write).unwrap();
        assert_eq!(writes.borrow().len(), 2);
        persist_with(&state, true, start + Duration::from_secs(11), write).unwrap();
        assert_eq!(
            writes.borrow().len(),
            3,
            "checked restart flush bypasses debounce"
        );
    }

    #[test]
    fn final_restart_write_follows_in_flight_periodic_write() {
        use std::sync::mpsc;
        let dir = tempfile::tempdir().unwrap();
        let mut st = session_state();
        st.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let state = Arc::new(Mutex::new(st));
        let (writing_tx, writing_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let s = Arc::clone(&state);
        let writer = std::thread::spawn(move || {
            persist_with(&s, false, Instant::now(), |path, json| {
                writing_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                crate::state::write_json_atomic(path, json, true)
            })
        });
        writing_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        {
            let mut st = state.lock().unwrap();
            st.sessions["ts-agent-state"]
                .input_handle()
                .stamp_activity();
            st.restarting = true;
        }
        let (start_tx, start_rx) = mpsc::channel();
        let s = Arc::clone(&state);
        let finalizer = std::thread::spawn(move || {
            start_tx.send(()).unwrap();
            save_checked(&s)
        });
        start_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while state.try_lock().is_err() {
            assert!(
                Instant::now() < deadline,
                "waiting final flush cannot monopolize DaemonState"
            );
            std::thread::yield_now();
        }
        release_tx.send(()).unwrap();
        writer.join().unwrap().unwrap();
        finalizer.join().unwrap().unwrap();
        let json: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("daemon-agent-state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            json["sessions"]["ts-agent-state"]["turn_seq"], 1,
            "older captured snapshot must not overwrite the checked final state"
        );
    }

    #[test]
    fn report_history_and_free_text_are_bounded_without_losing_epoch_rejection() {
        let mut c = StateCell::new(0.0, Some(42));
        for n in 0..MAX_PROMPT_IDS + 10 {
            c.apply(
                Report::Hook {
                    event: HookEvent::UserPromptSubmit,
                    payload: HookPayload {
                        prompt_id: Some(format!("p-{n}")),
                        observed_at: Some(n as f64 + 1.0),
                        ..Default::default()
                    },
                },
                1000.0,
            )
            .unwrap();
        }
        assert_eq!(c.prompt_ids.len(), MAX_PROMPT_IDS);
        assert_eq!(c.prompt_ids.front().unwrap(), "p-10");
        assert!(
            !c.apply(hook(HookEvent::UserPromptSubmit, 1.0), 1000.0)
                .unwrap()
                .accepted
        );
        let first = uuid::Uuid::new_v4().to_string();
        c.apply(report(&first, 1, RelaySnapshot::default()), 1000.0)
            .unwrap();
        for _ in 0..MAX_RETIRED_EPOCHS {
            c.apply(
                report(
                    &uuid::Uuid::new_v4().to_string(),
                    1,
                    RelaySnapshot::default(),
                ),
                1000.0,
            )
            .unwrap();
        }
        let before = serde_json::to_value(&c).unwrap();
        assert!(c
            .apply(
                report(
                    &uuid::Uuid::new_v4().to_string(),
                    1,
                    RelaySnapshot::default()
                ),
                1000.0
            )
            .is_err());
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            before,
            "overflow is atomic"
        );
        assert!(
            !c.apply(report(&first, u64::MAX, RelaySnapshot::default()), 1000.0)
                .unwrap()
                .accepted
        );
        for oversized in [
            Report::Hook {
                event: HookEvent::StopFailure,
                payload: HookPayload {
                    error_kind: Some("x".repeat(MAX_TEXT_BYTES + 1)),
                    ..Default::default()
                },
            },
            Report::Hook {
                event: HookEvent::UserPromptSubmit,
                payload: HookPayload {
                    prompt_id: Some("x".repeat(MAX_ID_BYTES + 1)),
                    ..Default::default()
                },
            },
        ] {
            assert!(c.apply(oversized, 1000.0).is_err());
            assert_eq!(serde_json::to_value(&c).unwrap(), before);
        }
    }

    #[test]
    fn invalid_report_is_atomic_and_missing_foreground_is_rejected() {
        let mut c = StateCell::new(0.0, Some(42));
        let epoch = uuid::Uuid::new_v4().to_string();
        let before = serde_json::to_value(&c).unwrap();
        let r = RelaySnapshot {
            turn_seq: 100,
            turn_started_at: Some(2000.0),
            ..Default::default()
        };
        assert!(c.apply(report(&epoch, 1, r), 1000.0).is_err());
        assert_eq!(serde_json::to_value(&c).unwrap(), before);
        assert!(serde_json::from_value::<Report>(serde_json::json!({
            "kind": "snapshot", "epoch": epoch, "seq": 1, "snapshot": {"backend_connected": true}
        }))
        .is_err());
    }
}
