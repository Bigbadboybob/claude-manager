//! Transcript rotation (#24): move an oversized Claude conversation to a
//! fresh transcript, at the same CM session.
//!
//! Claude Code (2.1.310) reads the whole transcript file on every resume and
//! keeps a long session's history in memory; compaction never shrinks the
//! file. Its own "Resume from summary" only runs `/compact` in place. What
//! does move a conversation is `claude --resume <id> --fork-session
//! --session-id <new>`: for a file over 5 MB the fork copies only the chain
//! after the last compact boundary (the latest summary plus what followed)
//! into a new file, written when the first message is recorded.
//!
//! A rotation therefore:
//! 1. checks the safe boundary ([`boundary`]) unless forced;
//! 2. stops the process (killed_by [`ROTATION_KILLER`], which monitors and
//!    viewers read as "coming back");
//! 3. respawns it at the SAME uid through the restore path with a fork
//!    launch, so chat identity, org seat, global perms, task and workspace
//!    carry over and the row rebinds to the pinned new transcript;
//! 4. delivers the after-notice as the first message (which writes the new
//!    file);
//! 5. verifies the new file exists and carries the conversation, else
//!    resumes the old transcript and reports the failure.
//!
//! The old file is never written (CM does not mutate Claude-owned
//! transcripts); the lineage is in the resume-identity archive, which keeps
//! every transcript id a uid has had.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::control::protocol::ErrorCode;
use crate::state::DaemonState;

/// `killed_by` of the stop a rotation does: the session comes straight
/// back at the same uid.
pub const ROTATION_KILLER: &str = "transcript-rotation";

type MethodResult = Result<Value, (ErrorCode, String)>;

/// Who asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Operator,
    Agent,
    Policy,
}

impl Origin {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Origin::Operator => "operator",
            Origin::Agent => "agent",
            Origin::Policy => "policy",
        }
    }
}

/// One rotation's record, kept for `status` / `list_sessions`.
#[derive(Clone, Debug)]
pub(crate) struct Rotation {
    phase: &'static str,
    origin: Origin,
    reason: String,
    started_at: f64,
    from_id: String,
    from_bytes: u64,
    to_id: Option<String>,
    to_bytes: Option<u64>,
    /// Reject stale re-stamps to an unwritten fork after restoring the source.
    protect_unwritten: bool,
    path: &'static str,
    outcome: Option<String>,
    finished_at: Option<f64>,
    /// The session that asked for this rotation of another session (#25
    /// follow-up), as "label (uid)".
    requested_by: Option<String>,
}

impl Rotation {
    fn to_json(&self) -> Value {
        json!({
            "phase": self.phase,
            "progress": if self.phase == "loading" { Some(format!("loading history ({})", mb(self.from_bytes))) } else { None },
            "origin": self.origin.as_str(),
            "reason": self.reason,
            "started_at": self.started_at,
            "from_transcript_id": self.from_id,
            "from_bytes": self.from_bytes,
            "to_transcript_id": self.to_id,
            "to_bytes": self.to_bytes,
            "path": self.path,
            "outcome": self.outcome,
            "finished_at": self.finished_at,
            "requested_by": self.requested_by,
        })
    }
}

fn registry() -> &'static Mutex<HashMap<String, Rotation>> {
    static ROTATIONS: std::sync::OnceLock<Mutex<HashMap<String, Rotation>>> = std::sync::OnceLock::new();
    ROTATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn update(uid: &str, f: impl FnOnce(&mut Rotation)) {
    if let Some(r) = registry().lock().unwrap_or_else(|p| p.into_inner()).get_mut(uid) {
        f(r);
    }
}

/// The latest rotation for `uid` (running or finished), for `list_sessions`
/// and the rotate RPC's status.
pub fn status(uid: &str) -> Option<Value> {
    registry().lock().unwrap_or_else(|p| p.into_inner()).get(uid).map(Rotation::to_json)
}

/// Tests that touch the host-wide rotation registry take this, so a running
/// record one test plants never trips another's one-at-a-time claim.
#[cfg(test)]
pub(crate) fn test_registry_lock() -> std::sync::MutexGuard<'static, ()> {
    static L: Mutex<()> = Mutex::new(());
    L.lock().unwrap_or_else(|p| p.into_inner())
}

/// Tests: drop `uid`'s arm and due hold.
#[cfg(test)]
pub(crate) fn test_drop_arm(uid: &str) {
    arm_remove(uid);
    forget_due_hold(uid);
}

/// Tests: a rotation record for [`admit`].
#[cfg(test)]
pub(crate) fn test_rotation_record(uid: &str) -> Rotation {
    Rotation {
        phase: "stopping", origin: Origin::Operator, reason: String::new(), started_at: now(),
        from_id: uid.into(), from_bytes: 0, to_id: None, to_bytes: None, protect_unwritten: false, path: "fork",
        outcome: None, finished_at: None, requested_by: None,
    }
}

/// Tests: finish `uid`'s rotation record.
#[cfg(test)]
pub(crate) fn test_finish(uid: &str) {
    finish(uid, "done", "test".into());
}

/// Tests: mark `uid` as mid-rotation (`done` finishes it).
#[cfg(test)]
pub(crate) fn test_set_running(uid: &str, running: bool) {
    let mut reg = registry().lock().unwrap_or_else(|p| p.into_inner());
    if running {
        reg.insert(uid.into(), Rotation {
            phase: "forking", origin: Origin::Operator, reason: String::new(), started_at: now(),
            from_id: String::new(), from_bytes: 0, to_id: None, to_bytes: None, protect_unwritten: false, path: "fork",
            outcome: None, finished_at: None, requested_by: None,
        });
    } else {
        reg.remove(uid);
    }
}

/// Tests: mark `uid` as being rotated off `from_id`, in `phase`.
#[cfg(test)]
pub(crate) fn test_set_rotating(uid: &str, from_id: &str, phase: &'static str) {
    registry().lock().unwrap_or_else(|p| p.into_inner()).insert(uid.into(), Rotation {
        phase, origin: Origin::Operator, reason: String::new(), started_at: now(),
        from_id: from_id.into(), from_bytes: 0, to_id: None, to_bytes: None, protect_unwritten: false, path: "fork",
        outcome: None, finished_at: None, requested_by: None,
    });
}

/// Whether `uid` is being rotated right now (its process is expected to
/// stop and come back).
pub fn in_progress(uid: &str) -> bool {
    registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(uid)
        .is_some_and(|r| r.finished_at.is_none())
}

fn now() -> f64 {
    crate::control::methods::now_unix_f64()
}

/// When the running phase of each rotation ends at the latest (unix secs).
fn etas() -> &'static Mutex<HashMap<String, f64>> {
    static ETAS: std::sync::OnceLock<Mutex<HashMap<String, f64>>> = std::sync::OnceLock::new();
    ETAS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Enter `phase`, which ends within `within` at the latest (`None`: unknown).
fn set_phase(uid: &str, phase: &'static str, within: Option<Duration>) {
    update(uid, |r| r.phase = phase);
    let mut etas = etas().lock().unwrap_or_else(|p| p.into_inner());
    match within {
        Some(d) => etas.insert(uid.to_string(), now() + d.as_secs_f64()),
        None => etas.remove(uid),
    };
}

/// Whether a transcript report (a turn-end hook, the TUI's or the `/proc`
/// detector's `set_transcript_path`) that names `path` for `uid` must be
/// ignored: `uid` is being moved off that very transcript, and its fork is
/// starting or being verified. Only the rotation itself rebinds the row
/// until it finishes (its fallback resumes the original through the
/// restore path, not through a report). If the live fork was left
/// unconfirmed, reject its pinned path until the reconciler verifies and
/// durably binds a recorded turn. This check performs no transcript I/O.
pub fn refuses_restamp(uid: &str, path: &str) -> bool {
    let Some(id) = crate::session::transcript_id_from_path(path) else { return false };
    registry().lock().unwrap_or_else(|p| p.into_inner()).get(uid).is_some_and(|r| {
        (r.finished_at.is_none() && matches!(r.phase, "forking" | "loading" | "notifying" | "verifying" | "reconciling") && r.from_id == id)
            || (r.protect_unwritten && r.to_id.as_deref() == Some(id.as_str()))
    })
}

/// The first words of every "a rotation is running" refusal.
pub const BUSY: &str = "transcript rotation in progress";

fn phase_label(phase: &str) -> &'static str {
    match phase {
        "stopping" => "stopping the old process",
        "forking" => "starting the fork",
        "loading" => "loading history",
        "notifying" => "delivering the fork's first message",
        "verifying" => "confirming the fork's new transcript",
        "falling back" => "resuming the original transcript",
        "reconciling" => "reconciling the fork transcript",
        _ => "finishing",
    }
}

fn short_secs(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s >= 60 { format!("{}m{:02}s", s / 60, s % 60) } else { format!("{s}s") }
}

/// What to tell someone who asks for a restart (Alt+T, A-R, a revive) while
/// `uid` is being rotated: the phase and how long it can still take. It
/// ends "comes straight back" (what viewers key their wait on).
pub fn busy_message(uid: &str) -> Option<String> {
    let reg = registry().lock().unwrap_or_else(|p| p.into_inner());
    let r = reg.get(uid).filter(|r| r.finished_at.is_none())?;
    if r.phase == "reconciling" {
        return Some(format!("{BUSY}: {}; restart is fenced until reconciliation completes", phase_label(r.phase)));
    }
    let t = now();
    let left = etas()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(uid)
        .copied()
        .filter(|&e| e > t)
        .map(|e| format!(", at most {} left", short_secs(e - t)))
        .unwrap_or_default();
    Some(format!(
        "{BUSY}: {} (started {} ago{left}); CM restarts the session itself and it comes straight back",
        phase_label(r.phase),
        short_secs(t - r.started_at)
    ))
}

/// Why `uid` cannot rotate right now, if it cannot. The safe boundary:
/// a live Claude session with a transcript, idle for `idle` with nothing in
/// flight (no open turn, no background jobs), an empty native notification
/// queue (the rotation's own notice aside), Owner not viewing or typing in
/// it for `owner_quiet`, not a
/// workflow participant, not a continuous tick mid-run, and not already
/// rotating.
pub fn boundary(state: &DaemonState, uid: &str, idle: Duration, owner_quiet: Duration) -> Result<(), String> {
    boundary_for(state, uid, idle, owner_quiet, &["claude-code"])
}

/// [`boundary`] for sessions of any of `engines` (#25: an explicit Codex
/// rotation or a handoff; the automatic policy stays Claude-only).
pub fn boundary_for(
    state: &DaemonState,
    uid: &str,
    idle: Duration,
    owner_quiet: Duration,
    engines: &[&str],
) -> Result<(), String> {
    boundary_checked(state, uid, engines, Checks { idle, owner_quiet, draft: !owner_quiet.is_zero(), at_turn_end: false, crons_block: false })
}

/// What a boundary check asks for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Checks {
    /// How long the agent must have been idle.
    pub idle: Duration,
    /// How long Owner must not have viewed or typed in it (and whether a
    /// possible unsent draft blocks it): the automatic policy only.
    pub owner_quiet: Duration,
    /// Whether Owner keystrokes since the agent's last turn (a possible
    /// unsent draft) block it: everyone but an operator forcing it.
    pub draft: bool,
    /// Checked right at a turn end (or forced): queued wakes do not block
    /// (they are held for the new process, `notifications::set_hold`), only
    /// one being submitted to the old process right now does.
    pub at_turn_end: bool,
    /// Whether a pending session cron blocks it. A rotation carries crons
    /// over (`session_crons`: saved, named in the after-notice, re-created
    /// by the agent), so for it they never block (#114: 787 of ~2,200
    /// deferrals of a busy lead); a handoff does not carry them yet.
    pub crons_block: bool,
}

/// An unconfirmed receipt older than this does not block a boundary...
const STALE_RECEIPT_SECS: f64 = 10.0 * 60.0;
/// ...and one older than this is retired (`notifications::retire_stale`).
const RETIRE_RECEIPT_SECS: f64 = 24.0 * 3600.0;

/// Whether a background job's process is still there (a job whose process
/// is gone has exited, even if the agent's last snapshot still lists it).
fn job_alive(job: &crate::agent_state::Job) -> bool {
    job.pid.is_none_or(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists())
}

pub(crate) fn boundary_checked(state: &DaemonState, uid: &str, engines: &[&str], checks: Checks) -> Result<(), String> {
    let Checks { idle, owner_quiet, draft, at_turn_end, crons_block } = checks;
    let sess = state.sessions.get(uid).ok_or_else(|| format!("session '{uid}' is not live on this host"))?;
    if !engines.contains(&sess.session_type.as_str()) {
        return Err(format!("{} sessions cannot do this (only {})", sess.session_type, engines.join(", ")));
    }
    if sess.transcript_path.is_none() {
        return Err("the session has no bound transcript".into());
    }
    if let Some(busy) = busy_message(uid) {
        return Err(busy);
    }
    if crate::handoff::in_progress(uid) {
        return Err("a handoff is running".into());
    }
    if sess.workflow_run_id.is_some() {
        return Err("workflow participant (its run drives it)".into());
    }
    if let Some(ct) = &sess.continuous_task_id {
        let mid_run = crate::continuous::task::load_one(ct).is_some_and(|t| t.in_flight.is_some());
        if mid_run {
            return Err("continuous tick mid-run".into());
        }
    }
    let agent = crate::agent_state::current(sess);
    if agent.state != crate::agent_state::State::Idle {
        return Err(format!("not idle ({})", agent.state.as_str()));
    }
    let idle_for = now() - agent.since;
    if idle_for < idle.as_secs_f64() {
        return Err(format!("idle {:.0}s of the {}s required", idle_for.max(0.0), idle.as_secs()));
    }
    let jobs = agent.background.jobs.iter().filter(|j| job_alive(j)).count();
    if jobs > 0 {
        return Err(format!("{jobs} background job(s) running"));
    }
    // A scheduled wakeup lives in the process: a restart loses it unless
    // the caller carries it over (a rotation does).
    if crons_block && !agent.background.crons.is_empty() {
        return Err(format!("{} scheduled wakeup(s) pending", agent.background.crons.len()));
    }
    if let Some(at) = state.owner_seen.get(uid) {
        if at.elapsed() < owner_quiet {
            return Err(format!("Owner viewed or typed in it {}s ago", at.elapsed().as_secs()));
        }
    }
    let typed = *sess.last_operator_input_at.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(at) = typed {
        if at.elapsed() < owner_quiet {
            return Err(format!("Owner typed in it {}s ago", at.elapsed().as_secs()));
        }
        // Keystrokes after the agent's last turn ended, with no turn since:
        // an unsent draft may sit in its composer. Only an operator forcing
        // it has decided otherwise (an agent's own request has not).
        let typed_unix = now() - at.elapsed().as_secs_f64();
        if draft && typed_unix > agent.since {
            return Err("Owner typed in it since its last turn (a draft may be unsent)".into());
        }
    }
    let t = now();
    let pending = crate::notifications::snapshot(&state.messaging_root, uid)
        .map(|(events, _)| {
            events
                .iter()
                .filter(|e| {
                    let age = t - e["updated_at"].as_f64().or_else(|| e["created_at"].as_f64()).unwrap_or(0.0);
                    match e["status"].as_str() {
                        // Queued wakes wait for the new process (held) at a
                        // turn end; on a poll they are still to come.
                        Some("pending") => !at_turn_end,
                        // Handed to the old process and not yet seen in its
                        // transcript: a kill now could lose it. Past the age
                        // limit it never will be seen, and does not block.
                        Some("submitting" | "submitted" | "uncertain") => age < STALE_RECEIPT_SECS,
                        _ => false,
                    }
                })
                // The rotation's own before-notice never holds it back (a
                // stuck consumer would otherwise block rotation forever).
                .filter(|e| !matches!(e["source"].as_str(), Some("rotation" | "handoff")))
                .count()
        })
        .unwrap_or(0);
    if pending > 0 {
        return Err(if at_turn_end {
            format!("{pending} notification(s) being delivered (not yet confirmed)")
        } else {
            format!("{pending} notification(s) not yet delivered")
        });
    }
    Ok(())
}

/// Whether a boundary refusal can never clear by waiting (anything else
/// clears at a later turn end, so a forced request arms instead).
fn permanent_refusal(why: &str) -> bool {
    why.contains("is not live on this host")
        || why.contains("sessions cannot do this")
        || why.contains("has no bound transcript")
        || why.contains("workflow participant")
}

/// Whether a refusal is about the next few seconds (the agent is mid-turn,
/// a wake being delivered): worth holding new wakes for.
fn hold_worthy(why: &str) -> bool {
    // "not idle (working)" only: working-background, a waiting human or an
    // error can last for hours, and so can background jobs.
    why.contains("not idle (working)") || why.contains("being delivered")
}

/// What a rotation needs from the live session, captured under the lock.
#[derive(Clone)]
pub(crate) struct Snapshot {
    pub(crate) op_id: String,
    pub(crate) entry: crate::manifest::ManifestEntry,
    pub(crate) workspace_id: String,
    pub(crate) worktree: PathBuf,
    pub(crate) from_path: PathBuf,
    pub(crate) from_id: String,
    pub(crate) from_bytes: u64,
}

pub(crate) fn snapshot(state: &DaemonState, uid: &str) -> Result<Snapshot, String> {
    let sess = state.sessions.get(uid).ok_or_else(|| format!("session '{uid}' is not live"))?;
    let from_path = PathBuf::from(sess.transcript_path.clone().ok_or("no bound transcript")?);
    let from_id = crate::session::transcript_id_from_path(&from_path.to_string_lossy())
        .ok_or("the transcript path names no id")?;
    let worktree = state
        .workspaces
        .get(&sess.workspace_id)
        .and_then(|w| w.worktree_path.clone())
        .ok_or("the session's workspace has no worktree path")?;
    let mut entry = crate::resume_identity::entry(state, sess);
    entry.transcript_id = Some(from_id.clone());
    entry.transcript_path = Some(from_path.to_string_lossy().into_owned());
    entry.last_exit = None;
    entry.reported_done_at = None;
    entry.report_reason = None;
    Ok(Snapshot {
        op_id: uuid::Uuid::new_v4().to_string(),
        from_bytes: std::fs::metadata(&from_path).map(|m| m.len()).unwrap_or(0),
        entry,
        workspace_id: sess.workspace_id.clone(),
        worktree,
        from_path,
        from_id,
    })
}

/// Start a rotation of `uid`. Returns at once with the rotation record; the
/// stop/fork/verify runs on a worker thread (`status` reports its phase).
/// `force` skips the boundary check (operator use, e.g. a session that is
/// unusably slow and never settles).
pub fn start(
    state_arc: &Arc<Mutex<DaemonState>>,
    uid: &str,
    reason: &str,
    origin: Origin,
    force: bool,
) -> MethodResult {
    // A running rotation or handoff is not a reason to arm a second one.
    if let Some(busy) = busy_message(uid) {
        return Err((ErrorCode::Conflict, busy));
    }
    if crate::handoff::in_progress(uid) {
        return Err((ErrorCode::Conflict, "a handoff of this session is running".into()));
    }
    let checks = {
        let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        let c = &state.config.transcript_rotation;
        if force {
            // `force` (an operator's explicit request) waives the idle and
            // Owner-quiet waits and does not wait for queued wakes (held for
            // the new process); a tool call, background job, a wake going in
            // right now, a workflow transition or a continuous run still
            // refuse, and then the request is ARMED for the next turn end.
            Checks { idle: Duration::ZERO, owner_quiet: Duration::ZERO, draft: false, at_turn_end: true, crons_block: false }
        } else {
            Checks {
                idle: Duration::from_secs(c.idle_secs),
                owner_quiet: if origin == Origin::Policy { Duration::from_secs(c.owner_quiet_secs) } else { Duration::ZERO },
                draft: origin != Origin::Operator,
                at_turn_end: false,
                crons_block: false,
            }
        }
    };
    match start_with(state_arc, uid, reason, origin, checks) {
        Err((ErrorCode::Conflict, why)) if force && !permanent_refusal(&why) => {
            let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
            let mut v = arm(&state, uid, reason, origin)?;
            v["deferred"] = json!(why);
            Ok(v)
        }
        other => other,
    }
}

/// [`start`] with explicit boundary checks.
pub(crate) fn start_with(
    state_arc: &Arc<Mutex<DaemonState>>,
    uid: &str,
    reason: &str,
    origin: Origin,
    checks: Checks,
) -> MethodResult {
    start_with_arm(state_arc, uid, reason, origin, checks, None)
}

fn start_with_arm(
    state_arc: &Arc<Mutex<DaemonState>>,
    uid: &str,
    reason: &str,
    origin: Origin,
    checks: Checks,
    expected_arm: Option<f64>,
) -> MethodResult {
    let (snap, record, messaging_root, manager, started_at, source_pid, source_incarnation) = {
        let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        if expected_arm.is_some_and(|expected| {
            arms().lock().unwrap_or_else(|p| p.into_inner()).get(uid).is_none_or(|a| a.armed_at != expected)
        }) {
            return Err((ErrorCode::Conflict, "rotation arm was cancelled or replaced".into()));
        }
        // #25: an explicit request may rotate Codex too (`codex fork`); the
        // automatic policy stays Claude-only.
        let engines: &[&str] = if origin == Origin::Policy { &["claude-code"] } else { &["claude-code", "codex"] };
        boundary_checked(&state, uid, engines, checks).map_err(|why| (ErrorCode::Conflict, format!("not at a safe boundary: {why}")))?;
        if origin != Origin::Operator {
            if let Some(left) = pause_left() {
                return Err((ErrorCode::Conflict, format!("pausing {}s after the last rotation", left.as_secs())));
            }
        }
        let snap = snapshot(&state, uid).map_err(|e| (ErrorCode::Conflict, e))?;
        let requested_by = arms().lock().unwrap_or_else(|p| p.into_inner()).get(uid).and_then(|a| a.requested_by.clone());
        let rotation = Rotation {
            phase: "stopping",
            origin,
            reason: reason.to_string(),
            started_at: now(),
            from_id: snap.from_id.clone(),
            from_bytes: snap.from_bytes,
            to_id: None,
            to_bytes: None,
            protect_unwritten: false,
            path: "fork",
            outcome: None,
            finished_at: None,
            requested_by,
        };
        let record = rotation.to_json();
        let started_at = rotation.started_at;
        let manager = state.sessions.get(uid).and_then(|s| s.managed_by_uid.clone());
        let source_pid = state.sessions.get(uid).map_or(0, |s| s.pid);
        let source_incarnation = state.sessions.get(uid).and_then(|s| s.holder_incarnation);
        admit(&state, uid, rotation).map_err(|why| (ErrorCode::Conflict, why))?;
        // New wakes wait for the new process (lifted when this finishes).
        hold(&state, uid, HoldOwner::Rotation);
        arm_remove(uid);
        (snap, record, state.messaging_root.clone(), manager, started_at, source_pid, source_incarnation)
    };
    if let Err(e) = crate::rotation_wake::begin(&messaging_root, uid, &snap.from_id, started_at, manager, source_pid, source_incarnation) {
        finish(uid, "failed", format!("rotation wake watch could not be saved: {e}"));
        return Err((ErrorCode::Internal, format!("rotation wake watch could not be saved: {e}")));
    }
    // A brain restart between the stop and the respawn must not leave the
    // session dead: the marker lets the next brain resume the old transcript.
    if let Err(e) = inflight_put(&state_arc.lock().unwrap_or_else(|p| p.into_inner()), uid, &snap) {
        finish(uid, "failed", format!("rotation recovery marker could not be saved: {e}"));
        return Err((ErrorCode::Internal, format!("rotation recovery marker could not be saved: {e}")));
    }
    let state = Arc::clone(state_arc);
    let uid_owned = uid.to_string();
    let original = snap.from_path.clone();
    std::thread::Builder::new()
        .name(format!("cm-rotate-{uid}"))
        .spawn(move || {
            let op_id = snap.op_id.clone();
            run(&state, &uid_owned, snap);
            if !fork_unresolved(&state, &uid_owned, &original) {
                inflight_remove(&state.lock().unwrap_or_else(|p| p.into_inner()), &uid_owned, &op_id);
            }
        })
        .map_err(|e| (ErrorCode::Internal, format!("rotation worker: {e}")))?;
    Ok(json!({ "ok": true, "session_uid": uid, "rotation": record }))
}

const STOP_DEADLINE: Duration = Duration::from_secs(20);
/// How long the fork has to record its first message: 180 s plus 60 s per
/// GB of source (Claude reads the whole source to fork it; a 1.7 GB
/// transcript forked in 23 s on cm-sessions with a warm cache), at most 20 min.
fn verify_deadline(source_bytes: u64) -> Duration {
    Duration::from_secs_f64((180.0 + 60.0 * source_bytes as f64 / 1e9).min(1200.0))
}

/// The pause between two rotations on a host (not for an operator's own).
const PAUSE_BETWEEN: Duration = Duration::from_secs(120);

pub(crate) fn wait_gone(state_arc: &Arc<Mutex<DaemonState>>, uid: &str) -> bool {
    wait_gone_for(state_arc, uid, STOP_DEADLINE)
}

fn wait_gone_for(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if !state_arc.lock().unwrap_or_else(|p| p.into_inner()).sessions.contains_key(uid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// How a stop went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stopped {
    /// Gone within the stop deadline.
    Yes,
    /// Gone, but only after the deadline: Owner was alerted meanwhile.
    Late,
    /// Still running 10 minutes after the kill: Owner alerted.
    Stuck,
}

/// Stop `uid` (attributed to `killer`) and wait for it. A process that is
/// still there after the stop deadline is not "left as it was": the kill
/// was sent, so Owner is alerted and CM keeps watching it for 10 minutes.
pub(crate) fn stop_tracked(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, killer: &str, what: &str) -> Stopped {
    crate::control::methods::kill_with_attribution(state_arc, uid, killer);
    if wait_gone(state_arc, uid) {
        return Stopped::Yes;
    }
    let alert = |message: String| {
        let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = crate::owner_attention::raise_system(&st, uid, &message) {
            eprintln!("cm-daemon: {what} alert for {uid}: {e}");
        }
    };
    alert(format!(
        "CM stopped this session for a {what}, but it is still running {}s later. CM keeps \
         watching it and resumes its original conversation once it exits.",
        STOP_DEADLINE.as_secs()
    ));
    if wait_gone_for(state_arc, uid, Duration::from_secs(600)) {
        return Stopped::Late;
    }
    alert(format!(
        "CM stopped this session for a {what}, but it is still running 10 minutes later. \
         Check the process; kill_session or A-R once it is gone."
    ));
    Stopped::Stuck
}

/// How far into a fork's file CM looks for its first message row. A fork
/// opens with metadata and `file-history-snapshot` rows (34 KB each on EP's
/// 2026-11-07 fork, whose first message sat at byte 275,257: the old 256 KB
/// window never saw it, and a working fork was rolled back).
const MESSAGE_SCAN_BYTES: u64 = 256 * 1024 * 1024;

/// One bounded forward-only scan. Incomplete rows stay buffered across polls;
/// no prefix is reread, and replacement, truncation or limits fail closed.
struct MessageScan {
    offset: u64,
    line: Vec<u8>,
    identity: Option<(u64, u64)>,
    max_bytes: u64,
    max_line: usize,
}

#[derive(Debug, PartialEq, Eq)]
enum ScanResult { Pending { eof: bool, partial: bool }, Found(u64), Limit(String) }

impl MessageScan {
    fn new(offset: u64) -> Self {
        Self { offset, line: Vec::new(), identity: None, max_bytes: offset.saturating_add(MESSAGE_SCAN_BYTES), max_line: 16 * 1024 * 1024 }
    }

    fn poll(&mut self, path: &Path) -> ScanResult {
        use std::io::{Read, Seek, SeekFrom};
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let mut file = match std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.identity.is_some() => return ScanResult::Limit("fork transcript was removed".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ScanResult::Pending { eof: true, partial: false },
            Err(e) => return ScanResult::Limit(format!("cannot read fork transcript: {e}")),
        };
        let meta = match file.metadata() { Ok(meta) => meta, Err(e) => return ScanResult::Limit(format!("cannot stat fork transcript: {e}")) };
        if !meta.is_file() { return ScanResult::Limit("fork transcript is not a regular file".into()); }
        let identity = (meta.dev(), meta.ino());
        if self.identity.is_some_and(|old| old != identity) || meta.len() < self.offset {
            return ScanResult::Limit("fork transcript was replaced or truncated".into());
        }
        self.identity = Some(identity);
        if self.offset >= self.max_bytes { return ScanResult::Limit("fork scan byte limit reached".into()); }
        let available = meta.len() - self.offset;
        let count = available.min(self.max_bytes - self.offset).min(4 * 1024 * 1024) as usize;
        if count == 0 { return ScanResult::Pending { eof: true, partial: !self.line.is_empty() }; }
        if let Err(e) = file.seek(SeekFrom::Start(self.offset)) { return ScanResult::Limit(format!("cannot seek fork transcript: {e}")); }
        let mut buf = vec![0; count];
        let read = match file.read(&mut buf) { Ok(n) => n, Err(e) => return ScanResult::Limit(format!("cannot read fork transcript: {e}")) };
        if read == 0 { return ScanResult::Limit("fork transcript changed while reading".into()); }
        for byte in &buf[..read] {
            self.offset += 1;
            self.line.push(*byte);
            if self.line.len() > self.max_line { return ScanResult::Limit("fork record size limit reached".into()); }
            if *byte == b'\n' {
                let row = match serde_json::from_slice::<Value>(&self.line) { Ok(row) => row, Err(_) => return ScanResult::Limit("fork transcript contains an invalid record".into()) };
                if matches!(row["type"].as_str(), Some("user" | "assistant")) && row.get("parentUuid").is_none() {
                    return ScanResult::Limit("fork message lacks a parent link".into());
                }
                if matches!(row["type"].as_str(), Some("user" | "assistant" | "response_item")) { return ScanResult::Found(meta.len()); }
                self.line.clear();
            }
        }
        if self.offset >= self.max_bytes { return ScanResult::Limit("fork scan byte limit reached".into()); }
        ScanResult::Pending { eof: self.offset >= meta.len(), partial: !self.line.is_empty() }
    }
}

/// Whether the fork at `path` is in use: the after-notice's marker is
/// recorded, or any new turn is. A Claude fork's file is only written when
/// its first message is recorded, whatever that message was (a wake that got
/// in first still proves the fork took). A Codex fork's rollout starts with
/// the copied history, so it needs a user row after `since` (its length when
/// first bound).
fn fork_took(path: &Path, marker: &str, claude: bool, since: u64) -> bool {
    if tail_contains(path, marker) || claude {
        return true;
    }
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    if f.seek(SeekFrom::Start(since)).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    let _ = f.take(4 * 1024 * 1024).read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    text.lines().any(|l| l.contains("\"role\":\"user\"") || l.contains("\"type\":\"user\""))
}

/// Whether the last `TAIL` bytes of `path` contain `marker` (the delivered
/// notice was recorded in this transcript).
pub(crate) fn tail_contains(path: &Path, marker: &str) -> bool {
    const TAIL: u64 = 4 * 1024 * 1024;
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if f.seek(SeekFrom::Start(len.saturating_sub(TAIL))).is_err() {
        return false;
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).is_ok() && buf.windows(marker.len()).any(|w| w == marker.as_bytes())
}

/// A short random id for a notice marker.
pub(crate) fn nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let n = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("{:08x}", (n as u64 ^ (std::process::id() as u64).rotate_left(32)) & 0xffff_ffff)
}

fn mb(bytes: u64) -> String {
    if bytes >= 10_000_000 {
        format!("{:.0} MB", bytes as f64 / 1e6)
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1e6)
    } else {
        format!("{} KB", bytes / 1000)
    }
}

/// The first message of the rotated session (it writes the new file).
pub fn after_notice(from_bytes: u64) -> String {
    after_notice_marked(from_bytes, "")
}

fn after_notice_marked(from_bytes: u64, marker: &str) -> String {
    after_notice_for(from_bytes, marker, None)
}

fn after_notice_for(from_bytes: u64, marker: &str, requested_by: Option<&str>) -> String {
    let asked = requested_by.map(|by| format!(" {by} asked for it.")).unwrap_or_default();
    format!(
        "[cm-rotation{marker}] CM moved this conversation to a fresh transcript: the old one was {},{asked} \
         and the agent slows down badly past a few hundred MB. You continue from your latest \
         compaction summary. Nothing else changed: same CM session, chat name, task and workspace. \
         Before you continue, re-read anything handoff-critical from CM rather than assuming it: \
         your board items, standing rules and Owner rulings, open monitors, and your chat inbox. \
         Then carry on with what you were doing.",
        mb(from_bytes)
    )
}

/// A phrase only the fallback notice carries (its delivery confirmation).
const FALLBACK_NEEDLE: &str = "CM tried to move this conversation to a fresh transcript";

pub(crate) fn fallback_notice(why: &str) -> String {
    format!(
        "[cm-rotation] CM tried to move this conversation to a fresh transcript, but it did not \
         take ({why}). You are back on your original transcript; nothing was lost. Carry on."
    )
}

/// A live view of a session's rendered screen, fed from its PTY output.
struct ScreenWatch {
    text: Arc<Mutex<String>>,
    last_output: Arc<Mutex<Instant>>,
    enter: Arc<Mutex<&'static [u8]>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl ScreenWatch {
    fn start(state_arc: &Arc<Mutex<DaemonState>>, uid: &str) -> Option<ScreenWatch> {
        let (fanout, cols, rows) = {
            let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
            let s = st.sessions.get(uid)?;
            (Arc::clone(&s.fanout), s.last_cols.max(80), s.last_rows.max(24))
        };
        let rx = fanout.subscribe();
        let watch = ScreenWatch {
            text: Arc::new(Mutex::new(String::new())),
            last_output: Arc::new(Mutex::new(Instant::now())),
            enter: Arc::new(Mutex::new(b"\r")),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let (text, last, enter, stop) =
            (Arc::clone(&watch.text), Arc::clone(&watch.last_output), Arc::clone(&watch.enter), Arc::clone(&watch.stop));
        std::thread::Builder::new()
            .name(format!("cm-rotate-screen-{uid}"))
            .spawn(move || {
                let mut tracker = crate::workflow::pty_tracker::PtyModeTracker::with_size(cols as usize, rows as usize);
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    match rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(bytes) => {
                            tracker.feed(&bytes, Instant::now());
                            *text.lock().unwrap_or_else(|p| p.into_inner()) = tracker.visible_text();
                            *enter.lock().unwrap_or_else(|p| p.into_inner()) = tracker.enter_bytes();
                            *last.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                }
            })
            .ok()?;
        Some(watch)
    }

    fn screen(&self) -> String {
        self.text.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The composer is drawn and the screen has been still for `quiet`.
    fn ready(&self, quiet: Duration) -> bool {
        crate::claude_channels::client_ready(&self.screen())
            && self.last_output.lock().unwrap_or_else(|p| p.into_inner()).elapsed() >= quiet
    }
}

impl Drop for ScreenWatch {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// How a [`deliver_ready`] went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delivered {
    /// Queued for native delivery; verification happens separately.
    Unconfirmed,
    /// The session is gone.
    Vanished,
    /// Still alive without a composer at the absolute loading cap.
    LoadingCap,
    /// The bounded scan cannot prove a turn.
    ScanLimit,
}

/// Once the composer is drawn, how long CM waits for the screen to settle
/// before typing anyway: a busy session's footer (a background job's timer,
/// a spinner) never settles. Both of EP's 2026-11-07 waits ran the full
/// 239 s and the notice was then recorded within 5 s.
const COMPOSER_GRACE: Duration = Duration::from_secs(10);
fn loading_cap(state: &Arc<Mutex<DaemonState>>) -> Duration {
    Duration::from_secs(state.lock().unwrap_or_else(|p| p.into_inner()).config.transcript_rotation.loading_cap_secs.max(1))
}

#[derive(Debug, PartialEq, Eq)]
enum LoadingDecision { Wait, Vanished, Cap }

fn may_resume_after_wait(claude: bool, live: bool) -> bool {
    !claude || !live
}

fn loading_decision(live: bool, elapsed: Duration, cap: Duration) -> LoadingDecision {
    if !live { LoadingDecision::Vanished }
    else if elapsed >= cap { LoadingDecision::Cap }
    else { LoadingDecision::Wait }
}

/// Queue `text` for `uid` on the durable native notification queue (it
/// never types into the composer; rotation notices are exempt from the
/// wake hold).
fn publish_notice(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, key: &str, text: &str, marker: &str) {
    let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
    if let Err(e) = crate::notifications::publish(&st.messaging_root, uid, key, "rotation", text, marker) {
        eprintln!("cm-daemon: rotation of {uid}: notice not queued: {e}");
    }
}

/// Queue the notice without typing into the PTY, then wait for readiness or
/// a recorded turn. A live fork is never stopped by the loading cap.
fn deliver_ready(
    state_arc: &Arc<Mutex<DaemonState>>,
    uid: &str,
    text: String,
    needle: &str,
    ready_at: &mut Option<Instant>,
    turns: Option<(&Path, u64)>,
    key: &str,
) -> Delivered {
    publish_notice(state_arc, uid, key, &text, needle);
    let Some(watch) = ScreenWatch::start(state_arc, uid) else {
        return if state_arc.lock().unwrap_or_else(|p| p.into_inner()).sessions.contains_key(uid) {
            Delivered::LoadingCap
        } else {
            Delivered::Vanished
        };
    };
    let started = Instant::now();
    let cap = loading_cap(state_arc);
    let mut composer_at: Option<Instant> = None;
    let mut scan = turns.map(|(_, since)| MessageScan::new(since));
    while !watch.ready(Duration::from_millis(1500)) {
        let live = state_arc.lock().unwrap_or_else(|p| p.into_inner()).sessions.get(uid).is_some_and(|s| !s.last_exit.kernel_set());
        if !live { return Delivered::Vanished; }
        if let (Some((path, _)), Some(scan)) = (turns, scan.as_mut()) {
            match scan.poll(path) {
                ScanResult::Found(_) => break,
                ScanResult::Limit(reason) => { eprintln!("cm-daemon: rotation of {uid}: {reason}"); return Delivered::ScanLimit; }
                ScanResult::Pending { .. } => {}
            }
        }
        if crate::claude_channels::client_ready(&watch.screen()) {
            if composer_at.get_or_insert_with(Instant::now).elapsed() >= COMPOSER_GRACE {
                eprintln!(
                    "cm-daemon: rotation of {uid}: composer up for {}s but the screen keeps changing; typing",
                    COMPOSER_GRACE.as_secs()
                );
                break;
            }
        }
        match loading_decision(true, started.elapsed(), cap) {
            LoadingDecision::Wait => {},
            LoadingDecision::Cap => {
                eprintln!("cm-daemon: rotation of {uid}: still loading after {}s; reconciling the fork", cap.as_secs());
                return Delivered::LoadingCap;
            }
            LoadingDecision::Vanished => return Delivered::Vanished,
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    *ready_at = Some(composer_at.unwrap_or_else(Instant::now));
    Delivered::Unconfirmed
}

pub(crate) fn deliver(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, text: String) -> bool {
    deliver_with(state_arc, uid, text, true, false)
}

/// Deliver a notice to a session resuming a large transcript. Strict mode
/// waits for the real composer-ready signal instead of typing at the old
/// render-wait cap, where a resume can still be loading.
pub(crate) fn deliver_resume(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, text: String) -> bool {
    deliver_with(state_arc, uid, text, true, true)
}

/// [`deliver`] to a session that is already running (`fresh: false`: no
/// wait for a startup render).
pub(crate) fn deliver_live(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, text: String) -> bool {
    deliver_with(state_arc, uid, text, false, false)
}

fn deliver_with(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, text: String, fresh: bool, strict_ready: bool) -> bool {
    let io = {
        let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        state.sessions.get(uid).map(|s| (s.input_handle(), s.fanout.clone()))
    };
    let Some((handle, fanout)) = io else { return false };
    crate::control::methods::deliver_agent_prompt(handle, fanout, uid.to_string(), text, fresh, strict_ready, Arc::clone(state_arc));
    true
}

fn finish(uid: &str, phase: &'static str, outcome: String) {
    eprintln!("cm-daemon: rotation of {uid}: {outcome}");
    unhold(uid, HoldOwner::Rotation);
    etas().lock().unwrap_or_else(|p| p.into_inner()).remove(uid);
    update(uid, |r| {
        r.phase = phase;
        r.outcome = Some(outcome);
        r.finished_at = Some(now());
    });
    *last_finished().lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
    let mut f = failures().lock().unwrap_or_else(|p| p.into_inner());
    if phase == "failed" {
        f.entry(uid.to_string()).or_default().0 += 1;
        if let Some(e) = f.get_mut(uid) {
            e.1 = now();
        }
    } else if f.remove(uid).is_none() {
        return;
    }
    save_failures(&f);
}

/// Where the failure counts persist (set at brain start, next to the
/// session registry), so a deploy does not retry a failing session at once.
fn failures_path() -> &'static std::sync::OnceLock<PathBuf> {
    static P: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    &P
}

fn save_failures(f: &HashMap<String, (u32, f64)>) {
    let Some(path) = failures_path().get() else { return };
    let v: serde_json::Map<String, Value> =
        f.iter().map(|(uid, (count, at))| (uid.clone(), json!({"count": count, "at": at}))).collect();
    if let Err(e) = crate::state::write_json_atomic(path, &Value::Object(v).to_string(), true) {
        eprintln!("cm-daemon: rotation failure counts not saved: {e}");
    }
}

/// Load the persisted failure counts (brain start).
fn load_failures(path: &Path) {
    let _ = failures_path().set(path.to_path_buf());
    let loaded: HashMap<String, (u32, f64)> = inflight_read(path)
        .into_iter()
        .filter_map(|(uid, v)| Some((uid, (v["count"].as_u64()? as u32, v["at"].as_f64()?))))
        .collect();
    failures().lock().unwrap_or_else(|p| p.into_inner()).extend(loaded);
}

/// A failed rotation: recorded, and Owner is alerted from the second
/// consecutive failure on (the policy backs off exponentially meanwhile).
fn fail(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, outcome: String) {
    finish(uid, "failed", outcome.clone());
    let count = failures().lock().unwrap_or_else(|p| p.into_inner()).get(uid).map_or(0, |e| e.0);
    let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
    // A session left not running needs Owner now; a repeated failure on a
    // running one is worth knowing too.
    let message = if !state.sessions.contains_key(uid) {
        announce_not_back(&state, uid, KILLED_BY_FAILED);
        format!(
            "Transcript rotation of this session failed and it is NOT running now ({outcome}). \
             A-R revives it on its original transcript."
        )
    } else if count >= 2 {
        format!(
            "Transcript rotation of this session failed {count} times in a row (latest: {outcome}). \
             CM backs off and retries later; Alt+T retries now."
        )
    } else {
        return;
    };
    if let Err(e) = crate::owner_attention::raise_system(&state, uid, &message) {
        eprintln!("cm-daemon: rotation alert for {uid}: {e}");
    }
}

fn retain_reconciliation(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, outcome: String) {
    set_phase(uid, "reconciling", None);
    update(uid, |r| r.outcome = Some(outcome.clone()));
    let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
    if !state.sessions.contains_key(uid) { announce_not_back(&state, uid, KILLED_BY_FAILED); }
    if let Err(e) = crate::owner_attention::raise_system(&state, uid, &format!("{outcome}; restart is fenced and the recovery marker is retained for reconciliation")) {
        eprintln!("cm-daemon: rotation reconciliation alert for {uid}: {e}");
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PendingAlertCondition { scan: bool, scan_bytes: u64, token: u64, op_id: String, marker: Value }

// Identity upgrades and the immutable facts needed to alert remain available
// even when the marker file cannot currently be read or written.
fn marker_cache() -> &'static Mutex<HashMap<(String, String), Value>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<(String, String), Value>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}
fn legacy_upgrades() -> &'static Mutex<HashMap<(String, String), Value>> {
    static UPGRADES: std::sync::OnceLock<Mutex<HashMap<(String, String), Value>>> = std::sync::OnceLock::new();
    UPGRADES.get_or_init(|| Mutex::new(HashMap::new()))
}
fn cache_marker(uid: &str, marker: &Value) {
    let op_id = marker["op_id"].as_str().unwrap_or_default();
    if uuid::Uuid::parse_str(op_id).is_err() { return; }
    let candidate_valid = valid_alert_marker(uid, op_id, marker);
    let mut cache = marker_cache().lock().unwrap_or_else(|p| p.into_inner());
    let key = (uid.into(), op_id.into());
    if let Some(previous) = cache.get(&key) {
        if valid_alert_marker(uid, op_id, previous) {
            if !candidate_valid { return; }
            let mut updated = marker.clone();
            restore_cached_facts(&mut updated, previous);
            cache.insert(key, updated);
            return;
        }
    }
    if candidate_valid { cache.insert(key, marker.clone()); }
}

/// Once known, these facts define the operation and its alert IDs. A later
/// write may add a fork identity, but may not erase or replace one.
fn restore_cached_facts(marker: &mut Value, cached: &Value) {
    for field in ["at", "rotation_started"] {
        if cached[field].as_f64().is_some_and(|t| t.is_finite() && t > 0.0) { marker[field] = cached[field].clone(); }
    }
    if let Some(started) = cached["rotation_started"].as_f64().or_else(|| cached["at"].as_f64()).filter(|t| t.is_finite() && *t > 0.0) {
        marker["rotation_started"] = json!(started);
    }
    let fork_path = cached["fork_path"].as_str().filter(|p| crate::session::transcript_id_from_path(p).is_some_and(|id| uuid::Uuid::parse_str(&id).is_ok()));
    if let Some(path) = fork_path { marker["fork_path"] = json!(path); }
    let fork_id = cached["alert_fork_id"].as_str().filter(|id| uuid::Uuid::parse_str(id).is_ok())
        .map(str::to_owned).or_else(|| fork_path.and_then(crate::session::transcript_id_from_path));
    if let Some(id) = fork_id { marker["alert_fork_id"] = json!(id); }
}
fn owns_marker(uid: &str, op_id: &str, marker: &Value) -> bool {
    if marker["op_id"].as_str().is_some_and(|id| !id.is_empty()) { return marker["op_id"] == op_id; }
    if op_id.is_empty() { return true; }
    legacy_upgrades().lock().unwrap_or_else(|p| p.into_inner()).get(&(uid.into(), op_id.into())).is_some_and(|original| original == marker)
}
fn legacy_op_for(uid: &str, marker: &Value) -> Option<String> {
    legacy_upgrades().lock().unwrap_or_else(|p| p.into_inner()).iter()
        .find_map(|((key, op), original)| (key == uid && original == marker).then(|| op.clone()))
}

/// Only a structurally valid record can prove that another operation replaced
/// the pending one. A damaged entry is no stronger evidence than a bad file.
fn valid_alert_marker(uid: &str, op_id: &str, marker: &Value) -> bool {
    let valid_id = marker["op_id"].as_str().is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
        || legacy_op_for(uid, marker).as_deref() == Some(op_id);
    let started = marker["rotation_started"].as_f64().or_else(|| marker["at"].as_f64());
    valid_id && started.is_some_and(|t| t.is_finite() && t > 0.0)
        && marker["workspace_id"].as_str().is_some_and(|s| !s.is_empty())
        && marker["worktree"].as_str().is_some_and(|s| !s.is_empty())
        && marker["from_id"].is_string()
        && serde_json::from_value::<crate::manifest::ManifestEntry>(marker["entry"].clone()).is_ok()
}

#[cfg(test)]
pub(crate) static FAIL_ALERT_MARKER_WRITE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn write_alert_marker(path: &Path, all: &serde_json::Map<String, Value>) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_ALERT_MARKER_WRITE.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "injected marker write failure"));
    }
    crate::state::write_json_atomic(path, &Value::Object(all.clone()).to_string(), true)
}

fn pending_alerts() -> &'static Mutex<HashMap<(String, String), PendingAlertCondition>> {
    static PENDING: std::sync::OnceLock<Mutex<HashMap<(String, String), PendingAlertCondition>>> = std::sync::OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn rekey_legacy_pending(uid: &str, op_id: &str) {
    let mut pending = pending_alerts().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(mut old) = pending.remove(&(uid.into(), String::new())) {
        old.op_id = op_id.into();
        old.marker["op_id"] = json!(op_id);
        let current = pending.entry((uid.into(), op_id.into())).or_insert_with(|| old.clone());
        if old.scan && !current.scan { current.scan = true; current.scan_bytes = old.scan_bytes; }
    }
}

#[cfg(test)]
pub(crate) fn pending_alert_for_test(uid: &str) -> bool {
    pending_alerts().lock().unwrap_or_else(|p| p.into_inner()).keys().any(|(key, _)| key == uid)
}

fn queue_alert_condition(uid: &str, op_id: &str, scan: bool, scan_bytes: u64, marker: Value) -> PendingAlertCondition {
    let mut pending = pending_alerts().lock().unwrap_or_else(|p| p.into_inner());
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let entry = pending.entry((uid.into(), op_id.into())).or_insert_with(|| PendingAlertCondition { scan: false, scan_bytes, token: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed), op_id: op_id.into(), marker });
    if scan && !entry.scan { entry.scan = true; entry.scan_bytes = scan_bytes; }
    entry.clone()
}

fn persist_alert_condition(st: &DaemonState, uid: &str, condition: &PendingAlertCondition) -> std::io::Result<()> {
    let path = inflight_path(st).ok_or_else(|| std::io::Error::other("rotation marker store is unavailable"))?;
    let mut all: serde_json::Map<String, Value> = serde_json::from_slice(&std::fs::read(&path)?)?;
    let marker = all.get_mut(uid).ok_or_else(|| std::io::Error::other("rotation marker is missing"))?;
    if !owns_marker(uid, &condition.op_id, marker) { return Err(std::io::Error::other("rotation alert belongs to an older operation")); }
    if !valid_alert_marker(uid, &condition.op_id, marker) { return Err(std::io::Error::other("rotation marker is malformed")); }
    marker["op_id"] = json!(condition.op_id);
    if marker["alert_cap"] != true {
        if !marker["alert_fork_id"].is_string() {
            let fork = marker["fork_path"].as_str().and_then(crate::session::transcript_id_from_path).unwrap_or_else(|| "unknown".into());
            marker["alert_fork_id"] = json!(fork);
        }
        if let Some(session) = st.sessions.get(uid) { marker["alert_manager"] = json!(session.managed_by_uid.clone()); }
        else if marker.get("alert_manager").is_none() { marker["alert_manager"] = Value::Null; }
        marker["alert_scan_bytes"] = json!(condition.scan_bytes);
        marker["alert_scan_line"] = json!(16 * 1024 * 1024u64);
        if !marker["rotation_started"].is_number() { marker["rotation_started"] = marker["at"].clone(); }
    }
    marker["alert_cap"] = json!(true);
    if condition.scan {
        if marker["alert_scan"] != true { marker["alert_scan_bytes"] = json!(condition.scan_bytes); }
        marker["alert_scan"] = json!(true);
    }
    write_alert_marker(&path, &all)
}

fn clear_pending_if(uid: &str, condition: &PendingAlertCondition) {
    let mut pending = pending_alerts().lock().unwrap_or_else(|p| p.into_inner());
    let key = (uid.to_string(), condition.op_id.clone());
    if pending.get(&key) == Some(condition) { pending.remove(&key); }
}

/// Retry a condition whose marker write failed. The mutex is never held while
/// acquiring the daemon lock or delivering a notification.
pub(crate) fn retry_pending_alerts(state: &Arc<Mutex<DaemonState>>) {
    {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        retry_legacy_upgrades(&st);
    }
    let pending = pending_alerts().lock().unwrap_or_else(|p| p.into_inner()).clone();
    for ((uid, op_id), condition) in pending {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if pending_alerts().lock().unwrap_or_else(|p| p.into_inner()).get(&(uid.clone(), op_id)) != Some(&condition) { continue; }
        match persist_alert_condition(&st, &uid, &condition) {
            Ok(()) => clear_pending_if(&uid, &condition),
            Err(e) => eprintln!("cm-daemon: retrying rotation alert marker for {uid}: {e}"),
        }
    }
}

/// Only upgrade the exact legacy record captured at recovery. A replacement
/// operation is never overwritten by a retry from an older one.
fn retry_legacy_upgrades(st: &DaemonState) {
    let Some(path) = inflight_path(st) else { return };
    let upgrades = legacy_upgrades().lock().unwrap_or_else(|p| p.into_inner()).clone();
    if upgrades.is_empty() { return; }
    let Ok(bytes) = std::fs::read(&path) else { return };
    let Ok(mut all) = serde_json::from_slice::<serde_json::Map<String, Value>>(&bytes) else { return };
    let mut done = Vec::new();
    let mut changed = false;
    for ((uid, op_id), original) in &upgrades {
        match all.get_mut(uid) {
            Some(marker) if &*marker == original => { marker["op_id"] = json!(op_id); changed = true; done.push((uid.clone(), op_id.clone())); }
            Some(marker) if marker["op_id"].as_str() == Some(op_id.as_str()) => done.push((uid.clone(), op_id.clone())),
            _ => done.push((uid.clone(), op_id.clone())),
        }
    }
    if changed {
        if let Err(e) = write_alert_marker(&path, &all) {
            eprintln!("cm-daemon: retrying rotation marker identity upgrade: {e}");
            return;
        }
    }
    let mut pending = legacy_upgrades().lock().unwrap_or_else(|p| p.into_inner());
    for key in done { if pending.get(&key) == upgrades.get(&key) { pending.remove(&key); } }
}

/// Overlay or synthesize conditions that could not be persisted, including
/// when the marker itself is unreadable or corrupt.
pub(crate) fn overlay_pending_alerts(st: &DaemonState, all: &mut serde_json::Map<String, Value>) {
    let pending = pending_alerts().lock().unwrap_or_else(|p| p.into_inner()).clone();
    for ((uid, _), condition) in pending {
        if all.get(&uid).is_some_and(|m| valid_alert_marker(&uid, &condition.op_id, m) && !owns_marker(&uid, &condition.op_id, m)) { continue; }
        if all.get(&uid).is_some_and(|m| !valid_alert_marker(&uid, &condition.op_id, m)) {
            all.insert(uid.clone(), condition.marker.clone());
        }
        let marker = all.entry(uid.clone()).or_insert_with(|| condition.marker.clone());
        marker["op_id"] = json!(condition.op_id);
        if !marker["alert_fork_id"].is_string() {
            marker["alert_fork_id"] = json!(marker["fork_path"].as_str().and_then(crate::session::transcript_id_from_path).unwrap_or_else(|| "unknown".into()));
        }
        if marker.get("alert_manager").is_none() { marker["alert_manager"] = json!(st.sessions.get(&uid).and_then(|s| s.managed_by_uid.clone())); }
        if !marker["rotation_started"].is_number() { marker["rotation_started"] = marker["at"].clone(); }
        marker["alert_cap"] = json!(true);
        if condition.scan {
            marker["alert_scan"] = json!(true);
            marker["alert_scan_bytes"] = json!(condition.scan_bytes);
        }
        if !marker["alert_scan_line"].is_number() { marker["alert_scan_line"] = json!(16 * 1024 * 1024u64); }
    }
}

fn alert_rotation(state: &Arc<Mutex<DaemonState>>, uid: &str, snap: &Snapshot, scan: bool, scan_bytes: u64) {
    {
        // Serialize the in-memory condition with marker removal, but leave
        // all disk and notification work to the independent alert pass.
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        let mut marker = None;
        if let Some(path) = inflight_path(&st) {
            if let Ok(bytes) = std::fs::read(path) {
                if let Ok(all) = serde_json::from_slice::<serde_json::Map<String, Value>>(&bytes) {
                    if let Some(found) = all.get(uid) {
                        if valid_alert_marker(uid, &snap.op_id, found) {
                            if !owns_marker(uid, &snap.op_id, found) { return; }
                            marker = Some(found.clone());
                        }
                    }
                }
            }
        }
        // A missing cache entry means this operation was already removed or
        // superseded; a late worker must not recreate alert state for it.
        let Some(marker) = marker.or_else(|| marker_cache().lock().unwrap_or_else(|p| p.into_inner()).get(&(uid.into(), snap.op_id.clone())).cloned()) else { return };
        queue_alert_condition(uid, &snap.op_id, scan, scan_bytes, marker);
    }
    // Never wait for notification locks on the cap or reconciliation path.
    let state = Arc::clone(state);
    if let Err(e) = std::thread::Builder::new().name("cm-rotation-alert".into()).spawn(move || {
        crate::rotation_wake::forced_pass(&state);
    }) { eprintln!("cm-daemon: could not start rotation alert pass: {e}"); }
}

fn loading_cap_reconcile(state: &Arc<Mutex<DaemonState>>, uid: &str, snap: &Snapshot, fork: Option<&Path>) {
    let candidates: Vec<PathBuf> = fork.into_iter().map(Path::to_path_buf).collect();
    alert_rotation(state, uid, snap, false, MESSAGE_SCAN_BYTES);
    leave_unconfirmed_live(state, uid, snap, &candidates, "fork is still loading at the configured cap");
}

/// Keep the live PTY on its pinned fork and fence restart until its first
/// recorded turn or exit can be reconciled.
fn leave_unconfirmed_live(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, snap: &Snapshot, candidates: &[PathBuf], why: &str) {
    leave_unconfirmed_with_limit(state_arc, uid, snap, candidates, why, MESSAGE_SCAN_BYTES);
}

fn leave_unconfirmed_with_limit(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, snap: &Snapshot, candidates: &[PathBuf], why: &str, scan_limit: u64) {
    let mut state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
    let Some(session) = state.sessions.get(uid) else {
        drop(state);
        if candidates.is_empty() { retain_reconciliation(state_arc, uid, format!("{why}; the fork path is unknown")); }
        else { resume_old(state_arc, uid, snap, why, candidates.first().map(PathBuf::as_path)); }
        return;
    };
    let current = session.transcript_path.as_deref().map(PathBuf::from);
    let fork_id = candidates.first().and_then(|p| crate::session::transcript_id_from_path(&p.to_string_lossy()))
        .or_else(|| current.as_ref().filter(|p| *p != &snap.from_path)
            .and_then(|p| crate::session::transcript_id_from_path(&p.to_string_lossy())));
    update(uid, |r| {
        r.protect_unwritten = true;
        if fork_id.is_some() { r.to_id = fork_id; }
    });
    let session = state.sessions.get_mut(uid).expect("session held under state lock");
    // The live process is the pinned fork. Keep its identity in the row as
    // well; the in-progress fence prevents a restart until it is reconciled.
    let binding = candidates.first().map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| snap.from_path.to_string_lossy().into_owned());
    if session.transcript_path.as_deref() != Some(binding.as_str()) {
        session.generation = session.generation.saturating_add(1);
        session.transcript_path = Some(binding);
    }
    let entry = crate::control::methods::transcript_updated_entry(session);
    state.persist_sessions_best_effort();
    crate::control::methods::broadcast_transcript_updated(&state, uid, entry);
    drop(state);
    set_phase(uid, "reconciling", None);
    update(uid, |r| r.outcome = Some(format!("{why}; waiting for the live fork to record a turn or exit")));
    // Wakes can make the fork record its first turn; the rotation remains
    // busy, so an operator restart cannot race its unresolved binding.
    unhold(uid, HoldOwner::Rotation);
    let trim = {
        let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        inflight_path(&st).and_then(|path| inflight_read(&path).get(uid).and_then(|v| recovered_trim_path(v, snap)))
    };
    let state = Arc::clone(state_arc);
    let uid = uid.to_string();
    let snap = snap.clone();
    let candidates = candidates.to_vec();
    let alert_uid = uid.clone();
    if let Err(e) = std::thread::Builder::new().name(format!("cm-rotate-unconfirmed-{uid}")).spawn(move || {
        let _trim = trim.map(|path| TrimSource { uid: uid.clone(), path, original: snap.from_path.clone(), state: Arc::clone(&state) });
        let mut scans: HashMap<PathBuf, MessageScan> = candidates.iter().cloned().map(|p| {
            let mut scan = MessageScan::new(0);
            scan.max_bytes = scan_limit;
            (p, scan)
        }).collect();
        loop {
            let (present, live) = {
                let st = state.lock().unwrap_or_else(|p| p.into_inner());
                let session = st.sessions.get(&uid);
                (session.is_some(), session.is_some_and(|s| !s.last_exit.kernel_set()))
            };
            if !live && present {
                // Let the session reaper remove the old UID before any
                // restore, otherwise the new process could collide with it.
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            let mut finished = false;
            let mut all_eof = true;
            let mut partial = false;
            for (path, scan) in &mut scans {
                match scan.poll(path) {
                    ScanResult::Found(_) => {
                        keep_fork(&state, &uid, &snap, path, if live { "fork recorded its first turn" } else { "fork exited after recording its first turn" });
                        if !fork_unresolved(&state, &uid, &snap.from_path) { inflight_remove(&state.lock().unwrap_or_else(|p| p.into_inner()), &uid, &snap.op_id); }
                        finished = true;
                        break;
                    }
                    ScanResult::Limit(reason) => {
                        update(&uid, |r| r.outcome = Some(format!("fork scan stopped: {reason}; reconciliation is required")));
                        alert_rotation(&state, &uid, &snap, true, scan_limit);
                        finished = true;
                        break;
                    }
                    ScanResult::Pending { eof, partial: row_partial } => { all_eof &= eof; partial |= row_partial; }
                }
            }
            if finished { break; }
            if !live {
                if candidates.is_empty() { retain_reconciliation(&state, &uid, "unconfirmed fork exited and its transcript path is unknown".into()); }
                else if !all_eof { continue; }
                else if partial { retain_reconciliation(&state, &uid, "unconfirmed fork exited with an incomplete transcript record".into()); }
                else { resume_old(&state, &uid, &snap, "unconfirmed fork exited", candidates.first().map(PathBuf::as_path)); }
                if !fork_unresolved(&state, &uid, &snap.from_path) {
                    inflight_remove(&state.lock().unwrap_or_else(|p| p.into_inner()), &uid, &snap.op_id);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }) { eprintln!("cm-daemon: rotation of {alert_uid}: could not start reconciler: {e}"); }
}

/// `killed_by` on the `Exited` a viewer gets when a rotation leaves the
/// session not running (the stop's own `Exited` said "transcript-rotation").
pub const KILLED_BY_FAILED: &str = "transcript-rotation failed";

/// Tell viewers that a uid a rotation or handoff stopped is NOT coming back:
/// they followed the stop as a respawn gap (#24 B2) and keep the row
/// reconnecting until they hear otherwise.
pub(crate) fn announce_not_back(state: &DaemonState, uid: &str, killed_by: &str) {
    state.manifest_watcher.broadcast(crate::manifest::ManifestDiff::Exited {
        uid: uid.to_string(),
        last_exit: crate::manifest::LastExit {
            code: None,
            memory_cap_kill: false,
            kills_file_offset: None,
            exited_at: now(),
            killed_by: Some(killed_by.to_string()),
        },
    });
}

/// Consecutive failed rotations per session: (count, last failure at).
fn failures() -> &'static Mutex<HashMap<String, (u32, f64)>> {
    static F: std::sync::OnceLock<Mutex<HashMap<String, (u32, f64)>>> = std::sync::OnceLock::new();
    F.get_or_init(|| Mutex::new(HashMap::new()))
}

fn last_finished() -> &'static Mutex<Option<Instant>> {
    static L: std::sync::OnceLock<Mutex<Option<Instant>>> = std::sync::OnceLock::new();
    L.get_or_init(|| Mutex::new(None))
}

fn pause_left() -> Option<Duration> {
    let at = (*last_finished().lock().unwrap_or_else(|p| p.into_inner()))?;
    PAUSE_BETWEEN.checked_sub(at.elapsed()).filter(|d| !d.is_zero())
}

/// Admit a rotation of `uid` on the host: no handoff running and no other
/// rotation, then claimed. Takes the state guard's target so it can only be
/// called with the state lock held: a handoff admits under the same lock
/// (`handoff::tick`), so the two cannot both get in (lock order state →
/// handoff → rotation).
pub(crate) fn admit(_locked: &DaemonState, uid: &str, rotation: Rotation) -> Result<(), String> {
    if crate::claude_recovery::internal_active(uid)
        || crate::claude_recovery::lifecycle_gate(uid).try_read().is_err()
    {
        return Err("Claude native background recovery is running".into());
    }
    if crate::claude_recovery::admission_blocked(uid) {
        return Err("Claude native background recovery is running or needs reconciliation".into());
    }
    if crate::codex_recovery::in_progress(uid) {
        return Err("native Codex continuation recovery is running".into());
    }
    if crate::handoff::in_progress(uid) {
        return Err("a handoff of this session is running".into());
    }
    claim(uid, rotation)
}

/// Register `rotation` for `uid` unless another rotation is running: one at a
/// time per host (a fork reads its whole source; a deploy may find many big
/// sessions). Checked and inserted under one lock, so two starters (Alt+T
/// and a policy pass) cannot both get in.
fn claim(uid: &str, rotation: Rotation) -> Result<(), String> {
    let mut reg = registry().lock().unwrap_or_else(|p| p.into_inner());
    if let Some((other, _)) = reg.iter().find(|(_, r)| r.finished_at.is_none()) {
        return Err(format!("another rotation is running ({other}); one at a time per host"));
    }
    reg.insert(uid.to_string(), rotation);
    Ok(())
}

/// The session being rotated now, if any (one at a time per host).
pub(crate) fn running_any() -> Option<String> {
    registry()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .find(|(_, r)| r.finished_at.is_none())
        .map(|(uid, _)| uid.clone())
}

// ---- in-flight markers (a brain restart mid-rotation) ------------------------

pub(crate) fn inflight_path(state: &DaemonState) -> Option<PathBuf> {
    state.daemon_sessions_path.as_ref().map(|p| p.with_file_name("rotations-inflight.json"))
}

pub(crate) fn inflight_read(path: &Path) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}


fn update_loading_marker(state: &Arc<Mutex<DaemonState>>, uid: &str, loading: bool) -> std::io::Result<()> {
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    let path = inflight_path(&st).ok_or_else(|| std::io::Error::other("rotation marker store is unavailable"))?;
    let mut all: serde_json::Map<String, Value> = serde_json::from_slice(&std::fs::read(&path)?)?;
    let marker = all.get_mut(uid).ok_or_else(|| std::io::Error::other("rotation marker is missing"))?;
    if marker["op_id"].as_str().is_none_or(str::is_empty) {
        if let Some(op_id) = legacy_op_for(uid, marker) {
            marker["op_id"] = json!(op_id);
        }
    }
    let op_id = marker["op_id"].as_str().unwrap_or_default();
    let cached = marker_cache().lock().unwrap_or_else(|p| p.into_inner()).get(&(uid.into(), op_id.into())).cloned();
    if let Some(cached) = cached.filter(|m| valid_alert_marker(uid, op_id, m)) {
        if !valid_alert_marker(uid, op_id, marker) {
            let damaged = marker.clone();
            *marker = cached.clone();
            // Preserve delivery receipts and loading progress while restoring
            // the operation's required facts from the validated snapshot.
            for field in ["alert_loading", "alert_deadline", "alert_cap", "alert_scan", "alert_scan_bytes", "alert_scan_line", "alert_manager", "alert_manager_pin", "cap_alerted_owner", "cap_alerted_manager", "scan_alerted_owner", "scan_alerted_manager"] {
                if let Some(value) = damaged.get(field) { marker[field] = value.clone(); }
            }
        }
        restore_cached_facts(marker, &cached);
    }
    if loading {
        if marker["alert_loading"] != true {
            marker["alert_deadline"] = json!(now() + st.config.transcript_rotation.loading_cap_secs.max(1) as f64);
        }
        if !marker["rotation_started"].is_number() { marker["rotation_started"] = marker["at"].clone(); }
        if !marker["alert_fork_id"].is_string() {
            marker["alert_fork_id"] = json!(marker["fork_path"].as_str().and_then(crate::session::transcript_id_from_path).unwrap_or_else(|| "unknown".into()));
        }
        if marker.get("alert_manager").is_none() { marker["alert_manager"] = json!(st.sessions.get(uid).and_then(|s| s.managed_by_uid.clone())); }
        if !marker["alert_scan_bytes"].is_number() { marker["alert_scan_bytes"] = json!(MESSAGE_SCAN_BYTES); }
        if !marker["alert_scan_line"].is_number() { marker["alert_scan_line"] = json!(16 * 1024 * 1024u64); }
    }
    marker["alert_loading"] = json!(loading);
    crate::state::write_json_atomic(&path, &Value::Object(all.clone()).to_string(), true)?;
    cache_marker(uid, &all[uid]);
    Ok(())
}

/// Promote expired loading deadlines while holding the daemon lock. Persist
/// before publishing so a crash cannot lose the condition.
pub(crate) fn alert_markers(state: &DaemonState, at: f64) -> std::io::Result<serde_json::Map<String, Value>> {
    let Some(path) = inflight_path(state) else { return Err(std::io::Error::other("rotation marker store is unavailable")) };
    let mut all: serde_json::Map<String, Value> = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(serde_json::Map::new()),
        Err(e) => return Err(e),
    };
    let mut changed = false;
    let mut promoted = Vec::new();
    for (uid, marker) in all.iter_mut() {
        if marker["op_id"].as_str().is_none_or(str::is_empty) {
            if let Some(op_id) = legacy_op_for(uid, marker) {
                marker["op_id"] = json!(op_id);
            }
        }
        // A pending condition already owns the alarm. Do not derive a second
        // one from damaged fields such as a missing or invalid operation ID.
        let pending_op = pending_alerts().lock().unwrap_or_else(|p| p.into_inner()).keys()
            .find_map(|(key, op)| (key == uid).then(|| op.clone()));
        if pending_op.as_deref().is_some_and(|op| !valid_alert_marker(uid, op, marker)) { continue; }
        if marker["alert_loading"] == true && marker["alert_cap"] != true
            && marker["alert_deadline"].as_f64().is_some_and(|deadline| deadline <= at) {
            let condition = queue_alert_condition(uid, marker["op_id"].as_str().unwrap_or_default(), false, MESSAGE_SCAN_BYTES, marker.clone());
            promoted.push((uid.clone(), condition));
            marker["alert_cap"] = json!(true);
            changed = true;
        }
    }
    if changed {
        write_alert_marker(&path, &all)?;
        for (uid, condition) in promoted { if !condition.scan { clear_pending_if(&uid, &condition); } }
    }
    Ok(all)
}

/// Record a successful publication only on the same still-inflight rotation.
pub(crate) fn record_alert_delivery(state: &Arc<Mutex<DaemonState>>, uid: &str, op_id: &str, started: f64, field: &str, manager: Option<&str>) -> std::io::Result<bool> {
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    record_alert_delivery_locked(&st, uid, op_id, started, field, manager)
}

pub(crate) fn current_alert_marker(state: &DaemonState, uid: &str, op_id: &str, started: f64) -> std::io::Result<Option<Value>> {
    let read = inflight_path(state).ok_or_else(|| std::io::Error::other("rotation marker store unavailable"))
        .and_then(std::fs::read).and_then(|bytes| serde_json::from_slice::<serde_json::Map<String, Value>>(&bytes).map_err(Into::into));
    if let Ok(all) = &read {
        if let Some(marker) = all.get(uid) {
            if valid_alert_marker(uid, op_id, marker) {
                return Ok((owns_marker(uid, op_id, marker) && marker["rotation_started"].as_f64().or_else(|| marker["at"].as_f64()) == Some(started)).then(|| marker.clone()));
            }
        }
    }
    let pending = pending_alerts().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(condition) = pending.get(&(uid.into(), op_id.into())) {
        let marker = &condition.marker;
        if marker["rotation_started"].as_f64().or_else(|| marker["at"].as_f64()) == Some(started) { return Ok(Some(marker.clone())); }
    }
    match read {
        Ok(all) => Ok(all.get(uid).filter(|m| owns_marker(uid, op_id, m) && m["rotation_started"].as_f64().or_else(|| m["at"].as_f64()) == Some(started)).cloned()),
        Err(e) => Err(e),
    }
}

pub(crate) fn record_alert_delivery_locked(st: &DaemonState, uid: &str, op_id: &str, started: f64, field: &str, manager: Option<&str>) -> std::io::Result<bool> {
    let Some(path) = inflight_path(st) else { return Ok(false) };
    let bytes = match std::fs::read(&path) { Ok(bytes) => bytes, Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false), Err(e) => return Err(e) };
    let mut all: serde_json::Map<String, Value> = serde_json::from_slice(&bytes)?;
    let Some(marker) = all.get_mut(uid).filter(|m| owns_marker(uid, op_id, m) && m["rotation_started"].as_f64().or_else(|| m["at"].as_f64()) == Some(started)) else { return Ok(false) };
    if marker[field] != true {
        marker["op_id"] = json!(op_id);
        if let Some(manager) = manager { marker["alert_manager_pin"] = json!(manager); }
        marker[field] = json!(true);
        write_alert_marker(&path, &all)?;
    }
    Ok(true)
}

fn process_has_fork_pin(pid: libc::pid_t, pin: &str) -> bool {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else { return false };
    let args: Vec<&[u8]> = bytes.split(|b| *b == 0).collect();
    args.windows(2).any(|pair| pair[0] == b"--session-id" && pair[1] == pin.as_bytes())
        && args.iter().any(|arg| *arg == b"--fork-session")
}

fn process_is_source_resume(pid: libc::pid_t, source_id: &str, pin: &str) -> bool {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else { return false };
    let args: Vec<&[u8]> = bytes.split(|b| *b == 0).collect();
    args.windows(2).any(|pair| pair[0] == b"--resume" && pair[1] == source_id.as_bytes())
        && !args.iter().any(|arg| *arg == b"--fork-session" || *arg == pin.as_bytes())
}

fn install_recovery_fence(uid: &str, snap: &Snapshot, fork: &Path, why: &str) {
    let record = Rotation { phase: "reconciling", origin: Origin::Policy, reason: "recovering an interrupted rotation".into(),
        started_at: now(), from_id: snap.from_id.clone(), from_bytes: snap.from_bytes,
        to_id: crate::session::transcript_id_from_path(&fork.to_string_lossy()), to_bytes: None,
        protect_unwritten: true, path: "fork", outcome: Some(why.into()), finished_at: None, requested_by: None };
    registry().lock().unwrap_or_else(|p| p.into_inner()).insert(uid.to_string(), record);
}

/// Startup restore leaves interrupted rotations to the recovery worker,
/// which inspects the pinned fork before choosing a transcript.
pub(crate) fn inflight_uids(state: &DaemonState) -> std::collections::HashSet<String> {
    inflight_path(state).map(|p| inflight_read(&p).into_iter().map(|(uid, _)| uid).collect()).unwrap_or_default()
}

pub(crate) fn inflight_put(state: &DaemonState, uid: &str, snap: &Snapshot) -> std::io::Result<()> {
    inflight_begin_with(state, uid, snap, json!({}))
}

/// Start a new operation, explicitly superseding any older marker. Its
/// worker can no longer update or remove this operation's marker.
pub(crate) fn inflight_begin_with(state: &DaemonState, uid: &str, snap: &Snapshot, extra: Value) -> std::io::Result<()> {
    let Some(path) = inflight_path(state) else { return Ok(()) };
    let mut all = inflight_read(&path);
    let mut marker = json!({
        "op_id": snap.op_id,
        "workspace_id": snap.workspace_id,
        "worktree": snap.worktree,
        "from_id": snap.from_id,
        "entry": snap.entry,
        "at": now(),
        "rotation_started": status(uid).and_then(|v| v["started_at"].as_f64()).unwrap_or_else(now),
    });
    if let (Some(m), Some(x)) = (marker.as_object_mut(), extra.as_object()) {
        m.extend(x.clone());
    }
    all.insert(uid.to_string(), marker);
    crate::state::write_json_atomic(&path, &Value::Object(all.clone()).to_string(), true)?;
    crate::rotation_wake::retire_other_operations(uid, &snap.op_id);
    cache_marker(uid, &all[uid]);
    marker_cache().lock().unwrap_or_else(|p| p.into_inner()).retain(|(key, op), _| key != uid || op == &snap.op_id);
    legacy_upgrades().lock().unwrap_or_else(|p| p.into_inner()).retain(|(key, op), _| key != uid || op == &snap.op_id);
    let mut pending = pending_alerts().lock().unwrap_or_else(|p| p.into_inner());
    pending.retain(|(key, op), _| key != uid || op == &snap.op_id);
    Ok(())
}

/// Update only the marker owned by this operation; a late worker must not
/// merge into or recreate a replacement marker.
pub(crate) fn inflight_put_with(state: &DaemonState, uid: &str, snap: &Snapshot, extra: Value) -> std::io::Result<()> {
    let Some(path) = inflight_path(state) else { return Ok(()) };
    let mut all = inflight_read(&path);
    let marker = all.get_mut(uid).filter(|m| owns_marker(uid, &snap.op_id, m))
        .ok_or_else(|| std::io::Error::other("rotation marker belongs to another operation or is missing"))?;
    marker["op_id"] = json!(snap.op_id);
    if let (Some(m), Some(x)) = (marker.as_object_mut(), extra.as_object()) { m.extend(x.clone()); }
    crate::state::write_json_atomic(&path, &Value::Object(all.clone()).to_string(), true)?;
    cache_marker(uid, &all[uid]);
    Ok(())
}

fn persist_fork_before_launch(state: &DaemonState, uid: &str, snap: &Snapshot, fork: &Path, trim: Option<&Path>) -> std::io::Result<()> {
    if inflight_path(state).is_none() {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "rotation recovery store is unavailable"));
    }
    inflight_put_with(state, uid, snap, json!({"fork_path":fork,"trim_source":trim}))
}

fn launch_with_persisted_fork(
    state: &Arc<Mutex<DaemonState>>, uid: &str, snap: &Snapshot, fork: &Path, trim: Option<&Path>,
    launch: impl FnOnce() -> MethodResult,
) -> MethodResult {
    {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        persist_fork_before_launch(&st, uid, snap, fork, trim)
            .map_err(|e| (ErrorCode::Internal, format!("could not persist fork identity before launch: {e}")))?;
    }
    launch()
}

pub(crate) fn inflight_remove(state: &DaemonState, uid: &str, op_id: &str) {
    let Some(path) = inflight_path(state) else { return };
    let mut all = inflight_read(&path);
    if all.get(uid).is_none_or(|m| !owns_marker(uid, op_id, m)) { return; }
    all.remove(uid);
    let result = if all.is_empty() {
            std::fs::remove_file(&path)
        } else {
            crate::state::write_json_atomic(&path, &Value::Object(all).to_string(), true)
        };
    if result.is_ok() {
        let key = (uid.to_string(), op_id.to_string());
        pending_alerts().lock().unwrap_or_else(|p| p.into_inner()).remove(&key);
        marker_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(&key);
        legacy_upgrades().lock().unwrap_or_else(|p| p.into_inner()).remove(&key);
        crate::rotation_wake::retire_operation(uid, op_id);
    }
}

/// At brain start: a rotation the previous brain left between stopping a
/// session and confirming its fork. A session that is not live is resumed
/// on its original transcript and told so; a live one (the fork came up) is
/// left as it is. Returns how many were resumed.
pub fn recover_inflight(state_arc: &Arc<Mutex<DaemonState>>) -> usize {
    let (path, all) = {
        let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        // Wake holds belong to rotations and handoffs of the previous brain;
        // none survives it (the recoveries below hold again if they run).
        let _ = messaging_root().set(state.messaging_root.clone());
        let cleared = crate::notifications::clear_all_holds(&state.messaging_root);
        if cleared > 0 {
            eprintln!("cm-daemon: lifted {cleared} wake hold(s) left by the previous brain");
        }
        if let Some(p) = state.daemon_sessions_path.as_ref().map(|p| p.with_file_name("rotation-arms.json")) {
            load_arms(&p);
        }
        if let Some(p) = state.daemon_sessions_path.as_ref().map(|p| p.with_file_name("rotation-failures.json")) {
            load_failures(&p);
        }
        let Some(path) = inflight_path(&state) else { return 0 };
        let mut all = inflight_read(&path);
        for (uid, marker) in all.iter_mut() {
            if !marker.is_object() { continue; }
            if marker["op_id"].as_str().is_none_or(|id| id.is_empty()) {
                let op_id = legacy_op_for(uid, marker).unwrap_or_else(|| {
                    let id = uuid::Uuid::new_v4().to_string();
                    legacy_upgrades().lock().unwrap_or_else(|p| p.into_inner()).insert((uid.clone(), id.clone()), marker.clone());
                    id
                });
                crate::rotation_wake::rekey_legacy_operation(uid, &op_id);
                rekey_legacy_pending(uid, &op_id);
                marker["op_id"] = json!(op_id);
            }
            cache_marker(uid, marker);
        }
        retry_legacy_upgrades(&state);
        (path, all)
    };
    let mut resumed = 0;
    for (uid, v) in &all {
        let root = state_arc.lock().unwrap_or_else(|p| p.into_inner()).messaging_root.clone();
        if let Err(e) = crate::rotation_wake::activate(&root, uid) { eprintln!("cm-daemon: rotation wake watch recovery: {e}"); }
        let entry: Option<crate::manifest::ManifestEntry> = serde_json::from_value(v["entry"].clone()).ok();
        let (Some(entry), Some(ws), Some(wt)) = (entry, v["workspace_id"].as_str(), v["worktree"].as_str()) else {
            eprintln!("cm-daemon: rotation marker for {uid} is unreadable; dropped");
            continue;
        };
        let live_path = {
            let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
            state.sessions.get(uid).map(|s| (s.transcript_path.clone(), s.pid))
        };
        if let Some((live_path, live_pid)) = live_path {
            if v["kind"] == "handoff" {
                // #25: the new engine is live (it came up before the
                // restart); tell it about its handoff document if it switched.
                let snap = Snapshot {
                    op_id: v["op_id"].as_str().unwrap_or_default().to_string(),
                    from_path: PathBuf::from(entry.transcript_path.clone().unwrap_or_default()),
                    from_id: v["from_id"].as_str().unwrap_or_default().to_string(),
                    from_bytes: 0,
                    workspace_id: ws.to_string(),
                    worktree: PathBuf::from(wt),
                    entry,
                };
                // Confirms or rolls back on its own thread; that thread clears
                // the marker when it is done.
                if !crate::handoff::recover_live(state_arc, uid, snap, v["file"].as_str()) {
                    inflight_remove(&state_arc.lock().unwrap_or_else(|p| p.into_inner()), uid, v["op_id"].as_str().unwrap_or_default());
                }
                continue;
            }
            let snap = Snapshot {
                op_id: v["op_id"].as_str().unwrap_or_default().to_string(),
                from_path: PathBuf::from(entry.transcript_path.clone().unwrap_or_default()),
                from_id: v["from_id"].as_str().unwrap_or_default().to_string(),
                from_bytes: 0,
                workspace_id: ws.to_string(),
                worktree: PathBuf::from(wt),
                entry,
            };
            let fork_path = v["fork_path"].as_str().map(PathBuf::from);
            if let Some(fork) = fork_path.as_ref() {
                let fork_id = crate::session::transcript_id_from_path(&fork.to_string_lossy());
                let matches = fork_id.as_deref().is_some_and(|id| process_has_fork_pin(live_pid, id));
                if !matches {
                    let source_bound = {
                        let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
                        let same_process = st.sessions.get(uid).is_some_and(|s| s.pid == live_pid && !s.last_exit.kernel_set()
                            && s.transcript_path.as_deref() == snap.from_path.to_str());
                        let durable = same_process && fork_id.as_deref().is_some_and(|id| process_is_source_resume(live_pid, &snap.from_id, id))
                            && st.daemon_sessions_path.as_deref().is_some_and(|path| st.save_daemon_sessions_checked(path).is_ok());
                        if durable {
                            inflight_remove(&st, uid, &snap.op_id);
                            true
                        } else { false }
                    };
                    if source_bound {
                        // Fallback already bound the source before the last
                        // brain could remove its marker. Never fence it as a fork.
                        let mut records = registry().lock().unwrap_or_else(|p| p.into_inner());
                        if records.get(uid).is_some_and(|r| r.from_id == snap.from_id && (r.to_id.is_none() || r.to_id.as_deref() == fork_id.as_deref())) { records.remove(uid); }
                        drop(records);
                        if let Some(trim) = recovered_trim_path(v, &snap) { let _ = std::fs::remove_file(trim); }
                        eprintln!("cm-daemon: rotation of {uid}: cleared stale marker after verified source fallback");
                        continue;
                    }
                    install_recovery_fence(uid, &snap, fork, "could not verify the live process against the pinned fork");
                    let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
                    let message = format!("Rotation of {uid}: live process identity could not be verified against the pinned fork {}; restart is fenced and both transcripts are retained for reconciliation", fork.display());
                    if let Err(e) = crate::owner_attention::raise_system(&st, uid, &message) { eprintln!("cm-daemon: rotation recovery alert: {e}"); }
                    continue;
                }
            }
            // The marker is written only after the source process has
            // stopped. Its pinned fork remains authoritative even when the
            // live row was deliberately restored to the original binding.
            let candidate = fork_path.clone().or_else(|| live_path.map(PathBuf::from).filter(|p| p != &snap.from_path));
            match candidate {
                // The fork never started, or the fallback already ran.
                None => eprintln!("cm-daemon: rotation of {uid} was interrupted by a restart; it is on its original transcript"),
                // A live fork: finish what the previous brain started (its
                // marker stays until that is done).
                Some(to_path) => {
                    let trim_path = recovered_trim_path(v, &snap);
                    if complete_after_restart(state_arc, uid, snap, to_path, fork_path, trim_path) {
                        continue;
                    }
                }
            }
            if v["fork_path"].is_string() {
                eprintln!("cm-daemon: rotation of {uid}: retained its marker and temporary source; the live process may still be the unconfirmed fork");
            } else {
                inflight_remove(&state_arc.lock().unwrap_or_else(|p| p.into_inner()), uid, v["op_id"].as_str().unwrap_or_default());
            }
            continue;
        }
        // A Claude fork that already holds turns is resumed, not discarded
        // (#114): the original lacks them.
        let mut entry = entry;
        let fork_path = v["fork_path"].as_str().map(PathBuf::from);
        if recovery_fork_state(fork_path.as_deref()) == ForkEvidence::Uncertain {
            if let Some(path) = fork_path.as_deref() {
                let snap = Snapshot { op_id: v["op_id"].as_str().unwrap_or_default().to_string(), from_path: PathBuf::from(entry.transcript_path.clone().unwrap_or_default()),
                    from_id: v["from_id"].as_str().unwrap_or_default().into(), from_bytes: 0,
                    workspace_id: ws.into(), worktree: wt.into(), entry: entry.clone() };
                install_recovery_fence(uid, &snap, path, "fork evidence is unreadable");
            }
            let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
            let message = format!("Rotation of {uid} has incomplete or unreadable fork records at {}; both transcripts are preserved for operator reconciliation", fork_path.as_ref().map(|p| p.display().to_string()).unwrap_or_default());
            if let Err(e) = crate::owner_attention::raise_system(&st, uid, &message) { eprintln!("cm-daemon: rotation recovery alert: {e}"); }
            continue;
        }
        let fork = fork_path.filter(|p| recovery_fork_state(Some(p)) == ForkEvidence::Turn);
        if let Some(fork) = &fork {
            entry.transcript_id = crate::session::transcript_id_from_path(&fork.to_string_lossy());
            entry.transcript_path = Some(fork.to_string_lossy().into_owned());
        }
        let restored = match crate::control::methods::restore_one_session_launch(state_arc, ws, Path::new(wt), &entry, None, false) {
            Ok(result) if result["launched"] != false => true,
            Ok(_) => { eprintln!("cm-daemon: rotation of {uid}: restore deferred; retaining recovery marker"); false }
            Err((_, e)) => { eprintln!("cm-daemon: rotation of {uid} was interrupted; resuming it failed: {e}"); false }
        };
        let bound = {
            let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
            let matches = fork.as_ref().is_none_or(|path| state.sessions.get(uid)
                .is_some_and(|s| s.transcript_path.as_deref() == path.to_str()));
            matches && state.daemon_sessions_path.as_deref().is_none_or(|path| {
                state.save_daemon_sessions_checked(path).map_err(|e| eprintln!("cm-daemon: rotation recovery binding not persisted: {e}")).is_ok()
            })
        };
        if !restored || !bound {
            let original = serde_json::from_value::<crate::manifest::ManifestEntry>(v["entry"].clone()).expect("validated above");
            let snap = Snapshot { op_id: v["op_id"].as_str().unwrap_or_default().to_string(), from_path: PathBuf::from(original.transcript_path.clone().unwrap_or_default()),
                from_id: v["from_id"].as_str().unwrap_or_default().into(), from_bytes: 0,
                workspace_id: ws.into(), worktree: wt.into(), entry: original };
            let fence_path = fork.as_deref().unwrap_or(&snap.from_path);
            install_recovery_fence(uid, &snap, fence_path, "recovery launch failed or did not bind the fork");
            let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
            if let Err(e) = crate::owner_attention::raise_system(&st, uid, "Interrupted rotation could not restore and bind its chosen transcript; restart is fenced and recovery evidence is retained") {
                eprintln!("cm-daemon: rotation recovery alert: {e}");
            }
            continue;
        }
        resumed += 1;
        rebroadcast_binding(state_arc, uid);
        let text = if fork.is_some() {
            "[cm-rotation] A daemon restart interrupted CM while it was moving this session to a \
             fresh transcript. You are on the new transcript, with everything you did there. Re-read \
             your board items and inbox from CM, then carry on."
        } else {
            "[cm-rotation] A daemon restart interrupted CM while it was moving this session (a \
             transcript rotation or handoff). You are back on your original conversation; \
             nothing was lost. Carry on."
        };
        deliver(state_arc, uid, text.into());
        eprintln!("cm-daemon: rotation of {uid} was interrupted by a restart; resumed its {} transcript", if fork.is_some() { "forked" } else { "original" });
        if let Some(trim) = v["trim_source"].as_str().map(PathBuf::from).filter(|p| {
            crate::session::transcript_id_from_path(&p.to_string_lossy()).is_some_and(|id| {
                uuid::Uuid::parse_str(&id).is_ok() && crate::transcript_detect::claude_transcript_path(Path::new(wt), &id).as_ref() == Some(p)
                    && entry.transcript_path.as_deref() != p.to_str()
            })
        }) {
            if let Err(e) = std::fs::remove_file(&trim) { eprintln!("cm-daemon: rotation temporary source cleanup failed: {e}"); }
        }
        inflight_remove(&state_arc.lock().unwrap_or_else(|p| p.into_inner()), uid, v["op_id"].as_str().unwrap_or_default());
    }
    let _ = path;
    resumed
}

/// A fork the previous brain spawned but did not confirm: deliver the
/// after-notice, verify the fork records it, record the lineage; else roll
/// back to the original transcript. Runs on its own thread and blocks new
/// rotations while recovery remains unresolved.
fn complete_after_restart(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, snap: Snapshot, to_path: PathBuf, fork_path: Option<PathBuf>, trim_path: Option<PathBuf>) -> bool {
    let record = Rotation {
        phase: "verifying",
        origin: Origin::Policy,
        reason: "completing a rotation a daemon restart interrupted".into(),
        started_at: now(),
        from_id: snap.from_id.clone(),
        from_bytes: snap.from_bytes,
        to_id: crate::session::transcript_id_from_path(&to_path.to_string_lossy()),
        to_bytes: None,
        protect_unwritten: fork_path.is_some(),
        path: "fork",
        outcome: None,
        finished_at: None,
        requested_by: None,
    };
    {
        let mut records = registry().lock().unwrap_or_else(|p| p.into_inner());
        if records.get(uid).is_some_and(|r| r.finished_at.is_none()) {
            eprintln!("cm-daemon: rotation of {uid} already has a recovery worker");
            return false;
        }
        // Recover every persisted fork even when another recovery is active;
        // the normal one-at-a-time admission gate still blocks new rotations.
        records.insert(uid.to_string(), record);
    }
    hold(&state_arc.lock().unwrap_or_else(|p| p.into_inner()), uid, HoldOwner::Rotation);
    let state = Arc::clone(state_arc);
    let uid = uid.to_string();
    let log_uid = uid.clone();
    let spawned = std::thread::Builder::new().name(format!("cm-rotate-recover-{uid}")).spawn(move || {
        let _trim = trim_path.map(|path| TrimSource { uid: uid.clone(), path, original: snap.from_path.clone(), state: Arc::clone(&state) });
        complete_fork(&state, &uid, &snap, &to_path, fork_path.as_deref());
        if !fork_unresolved(&state, &uid, &snap.from_path) { inflight_remove(&state.lock().unwrap_or_else(|p| p.into_inner()), &uid, &snap.op_id); }
    });
    if let Err(e) = spawned {
        eprintln!("cm-daemon: rotation of {log_uid}: could not start recovery worker: {e}");
        retain_reconciliation(state_arc, &log_uid, format!("could not start the fork recovery worker: {e}"));
        return false;
    }
    true
}

fn complete_fork(state: &Arc<Mutex<DaemonState>>, uid: &str, snap: &Snapshot, to_path: &Path, fork_path: Option<&Path>) {
    // The fork the previous brain pinned, if it said, else the live path.
    let pinned = fork_path.unwrap_or(to_path);
    let mut ready_at = None;
    if snap.entry.session_type == "claude-code" {
        if let Err(e) = update_loading_marker(state, uid, true) { eprintln!("cm-daemon: rotation loading deadline for {uid}: {e}"); }
        set_phase(uid, "loading", Some(loading_cap(state)));
        let marker = format!("[cm-rotation {}]", nonce());
        let notice = format!("{} {marker}", after_notice(snap.from_bytes));
        match deliver_ready(state, uid, notice, &marker, &mut ready_at, Some((pinned, 0)), &format!("rotation-recover:{uid}:{marker}")) {
            Delivered::Vanished => {
                resume_old(state, uid, snap, "the forked session vanished after a daemon restart", Some(pinned));
                return;
            }
            Delivered::LoadingCap => {
                loading_cap_reconcile(state, uid, snap, Some(pinned));
                return;
            }
            Delivered::ScanLimit => {
                alert_rotation(state, uid, snap, true, MESSAGE_SCAN_BYTES);
                leave_unconfirmed_with_limit(state, uid, snap, &[pinned.to_path_buf()], "fork scan reached its limit", 0);
                return;
            }
            _ => {}
        }
        if let Err(e) = update_loading_marker(state, uid, false) { eprintln!("cm-daemon: rotation loading completion for {uid}: {e}"); }
    } else if !deliver(state, uid, after_notice(snap.from_bytes)) {
        resume_old(state, uid, snap, "the forked session vanished after a daemon restart", Some(pinned));
        return;
    }
    let deadline = ready_at.unwrap_or_else(Instant::now) + verify_deadline(std::fs::metadata(&snap.from_path).map(|m| m.len()).unwrap_or(0));
    set_phase(uid, "verifying", Some(deadline.saturating_duration_since(Instant::now())));
    let mut scans: HashMap<PathBuf, MessageScan> = [pinned, to_path].into_iter().map(|p| (p.to_path_buf(), MessageScan::new(0))).collect();
    while Instant::now() < deadline {
        let live = state.lock().unwrap_or_else(|p| p.into_inner()).sessions.contains_key(uid);
        for (path, scan) in &mut scans {
            match scan.poll(path) {
                ScanResult::Found(bytes) => {
                    if live && bind_written_fork(state, uid, path) { succeed(state, uid, snap, path, bytes, "completed after a restart"); }
                    else { keep_fork(state, uid, snap, path, "the fork exited after recording turns"); }
                    return;
                }
                ScanResult::Limit(reason) => {
                    alert_rotation(state, uid, snap, true, MESSAGE_SCAN_BYTES);
                    leave_unconfirmed_with_limit(state, uid, snap, &[pinned.to_path_buf()], &reason, 0);
                    return;
                }
                ScanResult::Pending { .. } => {}
            }
        }
        if !live {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if !may_resume_after_wait(snap.entry.session_type == "claude-code", state.lock().unwrap_or_else(|p| p.into_inner()).sessions.contains_key(uid)) {
        leave_unconfirmed_live(state, uid, snap, &[pinned.to_path_buf(), to_path.to_path_buf()], "fork unconfirmed after daemon restart");
        return;
    }
    resume_old(state, uid, snap, "the fork a daemon restart interrupted wrote no transcript", Some(pinned));
}

/// The rotation took: record the lineage (the A-s / A-e pickers label the
/// old file) and finish.
fn succeed(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, snap: &Snapshot, to_path: &Path, bytes: u64, how: &str) {
    let to_id = crate::session::transcript_id_from_path(&to_path.to_string_lossy());
    update(uid, |r| {
        r.to_id = to_id.clone();
        r.to_bytes = Some(bytes);
        r.protect_unwritten = false;
    });
    if let Some(to) = to_id.as_deref() {
        let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = crate::resume_identity::record_rotation(&st, &snap.from_id, to) {
            eprintln!("cm-daemon: rotation of {uid}: lineage not recorded: {e}");
        }
    }
    finish(
        uid,
        "done",
        format!(
            "{how}: {} ({}) to {} ({})",
            snap.from_id,
            mb(snap.from_bytes),
            to_id.as_deref().unwrap_or("?"),
            mb(bytes)
        ),
    );
}

/// Bind a proven fork before declaring the rotation complete.
fn bind_written_fork(state: &Arc<Mutex<DaemonState>>, uid: &str, fork: &Path) -> bool {
    let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
    let Some(session) = st.sessions.get_mut(uid) else { return false };
    if session.last_exit.kernel_set() { return false; }
    let path = fork.to_string_lossy().into_owned();
    let entry = if session.transcript_path.as_deref() != Some(path.as_str()) {
        session.generation = session.generation.saturating_add(1);
        session.transcript_path = Some(path);
        Some(crate::control::methods::transcript_updated_entry(session))
    } else { None };
    let persisted = st.daemon_sessions_path.as_deref().is_none_or(|path| {
        st.save_daemon_sessions_checked(path).map_err(|e| eprintln!("cm-daemon: rotation fork binding not persisted: {e}")).is_ok()
    });
    if let Some(entry) = entry { crate::control::methods::broadcast_transcript_updated(&st, uid, entry); }
    persisted
}

/// Keep an unconfirmed (or already exited) fork rather than discard what it
/// holds: tell Owner, and leave the session on it.
fn keep_fork(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, snap: &Snapshot, fork: &Path, why: &str) {
    let live = state_arc.lock().unwrap_or_else(|p| p.into_inner()).sessions.get(uid).is_some_and(|s| !s.last_exit.kernel_set());
    let fork_id = crate::session::transcript_id_from_path(&fork.to_string_lossy()).unwrap_or_default();
    let written = recovery_fork_state(Some(fork)) == ForkEvidence::Turn;
    if live && snap.entry.session_type == "claude-code" && !written {
        leave_unconfirmed_live(state_arc, uid, snap, &[fork.to_path_buf()], why);
        return;
    }
    if !live && !written {
        retain_reconciliation(state_arc, uid, format!("{why}; the fork {fork_id} exited without a verified turn and needs reconciliation"));
        return;
    }
    if !live {
        // The fork exited after recording turns: bring it back on the fork,
        // not on the original (which lacks them).
        let mut entry = snap.entry.clone();
        entry.transcript_id = Some(fork_id.clone());
        entry.transcript_path = Some(fork.to_string_lossy().into_owned());
        let restored = crate::control::methods::restore_one_session_launch(
            state_arc, &snap.workspace_id, &snap.worktree, &entry, None, false,
        );
        match restored {
            Ok(result) if result["launched"] != false => {},
            Ok(_) => { retain_reconciliation(state_arc, uid, format!("{why}; the fork {fork_id} holds new turns, but its resume was deferred")); return; }
            Err((_, e)) => { retain_reconciliation(state_arc, uid, format!("{why}; the fork {fork_id} holds new turns, but resuming it failed: {e}")); return; }
        }
        let bound = state_arc.lock().unwrap_or_else(|p| p.into_inner()).sessions.get(uid)
            .is_some_and(|session| session.transcript_path.as_deref() == fork.to_str());
        if !bound {
            retain_reconciliation(state_arc, uid, format!("{why}; the fork {fork_id} holds new turns, but its resumed process did not bind that transcript"));
            return;
        }
        rebroadcast_binding(state_arc, uid);
    }
    let bytes = std::fs::metadata(fork).map(|m| m.len()).unwrap_or(0);
    if written {
        // A Stop hook may have raced the timeout and left the live row on
        // the original. The kept fork must also be the restart binding.
        if !bind_written_fork(state_arc, uid, fork) {
            retain_reconciliation(state_arc, uid, format!("{why}; the fork {fork_id} holds turns but its binding could not be durably confirmed"));
            return;
        }
        succeed(state_arc, uid, snap, fork, bytes, &format!("kept the fork ({why})"));
    } else {
        update(uid, |r| r.to_id = Some(fork_id.clone()));
        finish(uid, "done", format!("kept the unconfirmed fork {fork_id} ({why})"));
    }
    let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
    let message = format!(
        "CM moved this session to a fresh transcript ({fork_id}) but could not confirm it ({why}). CM kept \
         the fork and its restart binding to preserve its history. The original transcript is retained as lineage."
    );
    if let Err(e) = crate::owner_attention::raise_system(&st, uid, &message) {
        eprintln!("cm-daemon: rotation of {uid}: kept-fork alert: {e}");
    }
}

/// Re-send `uid`'s live transcript binding to every viewer. A fallback
/// resumes the transcript the row had before the fork, so the restore path
/// sees no change to broadcast, while viewers were told about the fork
/// (#114: Owner's A-e picker still marked the rolled-back fork "this").
pub(crate) fn rebroadcast_binding(state_arc: &Arc<Mutex<DaemonState>>, uid: &str) {
    let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(sess) = st.sessions.get(uid) {
        let entry = crate::control::methods::transcript_updated_entry(sess);
        crate::control::methods::broadcast_transcript_updated(&st, uid, entry);
    }
}

/// The source copy remains available while an unconfirmed live fork may be
/// reading it. A finished rotation or restored source no longer needs it.
struct TrimSource { uid: String, path: PathBuf, original: PathBuf, state: Arc<Mutex<DaemonState>> }
fn unconfirmed_live(uid: &str) -> bool {
    registry().lock().unwrap_or_else(|p| p.into_inner()).get(uid)
        .is_some_and(|r| r.phase == "failed" && r.outcome.as_deref().is_some_and(|s|
            s.contains("left the live fork running") || s.contains("forked process is still running")))
}
fn fork_unresolved(state: &Arc<Mutex<DaemonState>>, uid: &str, original: &Path) -> bool {
    if in_progress(uid) { return true; }
    if unconfirmed_live(uid) { return true; }
    let (failed, unresolved) = registry().lock().unwrap_or_else(|p| p.into_inner()).get(uid)
        .map(|r| (r.phase == "failed", r.outcome.as_deref().is_some_and(|s| s.contains("operator reconciliation"))))
        .unwrap_or((false, false));
    if unresolved { return true; }
    failed && state.lock().unwrap_or_else(|p| p.into_inner()).sessions.get(uid)
        .is_some_and(|s| s.transcript_path.as_deref() != original.to_str())
}

fn recovered_trim_path(marker: &Value, snap: &Snapshot) -> Option<PathBuf> {
    let path = PathBuf::from(marker["trim_source"].as_str()?);
    let id = crate::session::transcript_id_from_path(&path.to_string_lossy())?;
    (uuid::Uuid::parse_str(&id).is_ok() && path != snap.from_path
        && crate::transcript_detect::claude_transcript_path(&snap.worktree, &id).as_ref() == Some(&path)).then_some(path)
}
impl Drop for TrimSource {
    fn drop(&mut self) {
        if std::thread::panicking() { return; }
        let outcome = registry().lock().unwrap_or_else(|p| p.into_inner()).get(&self.uid)
            .filter(|r| r.finished_at.is_some()).map(|r| (r.phase, r.outcome.clone()));
        let restored = self.state.lock().unwrap_or_else(|p| p.into_inner()).sessions.get(&self.uid)
            .is_none_or(|s| s.transcript_path.as_deref() == self.original.to_str());
        let removable = outcome.is_some_and(|(phase, message)| phase == "done" || (phase == "failed" && restored
            && !message.as_deref().is_some_and(|s| s.contains("left the live fork running") || s.contains("forked process is still running"))));
        if removable {
            if let Err(e) = std::fs::remove_file(&self.path) {
                if e.kind() == std::io::ErrorKind::NotFound { return; }
                eprintln!("cm-daemon: could not remove rotation source {}: {e}", self.path.display());
            }
        } else {
            eprintln!("cm-daemon: retained rotation source {} while its fork remains unresolved", self.path.display());
        }
    }
}

fn run(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, snap: Snapshot) {
    // Session crons die with the process: note them before the stop so the
    // after-notice can hand them back (#114).
    let root = state_arc.lock().unwrap_or_else(|p| p.into_inner()).messaging_root.clone();
    if let Err(e) = crate::rotation_wake::activate(&root, uid) {
        fail(state_arc, uid, format!("rotation wake watch could not be activated: {e}"));
        return;
    }
    let crons = crate::session_crons::capture(&state_arc.lock().unwrap_or_else(|p| p.into_inner()), uid);
    // 1. Stop the process. Viewers and monitors see killed_by
    //    `transcript-rotation`: the uid comes straight back.
    set_phase(uid, "stopping", Some(STOP_DEADLINE));
    match stop_tracked(state_arc, uid, ROTATION_KILLER, "transcript rotation") {
        Stopped::Yes => {}
        Stopped::Late => {
            resume_old(state_arc, uid, &snap, "the session stopped only after a delay", None);
            return;
        }
        Stopped::Stuck => {
            fail(state_arc, uid, "the kill was sent but the process is still running after 10 min".into());
            return;
        }
    }
    let carried = crate::session_crons::with_prompts(&crons, Some(&snap.from_path));
    let cron_file = if carried.is_empty() {
        None
    } else {
        crate::session_crons::save(&state_arc.lock().unwrap_or_else(|p| p.into_inner()), uid, "transcript rotation", &carried)
    };
    let cron_note = crate::session_crons::notice(&carried, cron_file.as_deref());
    let claude = snap.entry.session_type == "claude-code";
    let trimmed = if claude {
        let Some(project) = crate::transcript_detect::claude_transcript_dir_for(&snap.worktree) else {
            resume_old(state_arc, uid, &snap, "could not find the Claude project directory for a trimmed source", None);
            return;
        };
        match crate::rotation_tail::create(&snap.from_path, &project) {
            Ok(path) => {
                eprintln!("cm-daemon: rotation of {uid}: prepared verified source {} ({} bytes)", path.display(), std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0));
                Some(TrimSource { uid: uid.to_string(), path, original: snap.from_path.clone(), state: Arc::clone(state_arc) })
            }
            Err(crate::rotation_tail::TrimError::NoBoundary) => {
                eprintln!("cm-daemon: rotation of {uid}: using full source: no compact boundary");
                None
            }
            Err(crate::rotation_tail::TrimError::Malformed(why)) => {
                eprintln!("cm-daemon: rotation of {uid}: using full source: structural proof failed ({why})");
                None
            }
            Err(crate::rotation_tail::TrimError::Io(e)) => {
                resume_old(state_arc, uid, &snap, &format!("could not prepare a trimmed source: {e}"), None);
                return;
            }
        }
    } else { None };
    if let Some(source) = &trimmed {
        let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = inflight_put_with(&st, uid, &snap, json!({ "trim_source": source.path })) {
            drop(st);
            resume_old(state_arc, uid, &snap, &format!("could not persist trimmed source: {e}"), None);
            return;
        }
    }
    // Persist the exact Claude fork identity before a process can start.
    let pinned = if claude {
        let id = uuid::Uuid::new_v4().to_string();
        let Some(path) = crate::transcript_detect::claude_transcript_path(&snap.worktree, &id) else {
            resume_old(state_arc, uid, &snap, "could not determine the fork transcript path", None);
            return;
        };
        if path.exists() {
            resume_old(state_arc, uid, &snap, "the newly selected fork transcript already exists", None);
            return;
        }
        update(uid, |r| r.to_id = Some(id));
        Some(path)
    } else { None };
    // 2. Fork at the same uid.
    set_phase(uid, "forking", Some(Duration::from_secs(60)));
    let launch = if let Some(path) = &pinned {
        let id = crate::session::transcript_id_from_path(&path.to_string_lossy()).expect("new UUID path");
        launch_with_persisted_fork(state_arc, uid, &snap, path, trimmed.as_ref().map(|s| s.path.as_path()), ||
            crate::control::methods::restore_rotation_fork(state_arc, &snap.workspace_id, &snap.worktree, &snap.entry, trimmed.as_ref().map(|s| s.path.as_path()), &id))
    } else {
        crate::control::methods::restore_one_session_launch(state_arc, &snap.workspace_id, &snap.worktree, &snap.entry, None, true)
    };
    match launch {
        Ok(result) if result["launched"] == false => {
            retain_reconciliation(state_arc, uid, "fork launch was deferred; its pinned identity remains reserved".into());
            return;
        }
        Err((_, e)) => {
            resume_old(state_arc, uid, &snap, &format!("the fork did not start: {e}"), pinned.as_deref());
            return;
        }
        Ok(_) => {}
    }
    // The file a Claude fork writes is the one the daemon pinned with
    // `--session-id` and stamped at spawn: verification watches IT, whatever
    // the row's transcript_path says later.
    if let Some(p) = &pinned {
        update(uid, |r| r.to_id = crate::session::transcript_id_from_path(&p.to_string_lossy()));
        if let Some(id) = crate::session::transcript_id_from_path(&p.to_string_lossy()) {
            let root = state_arc.lock().unwrap_or_else(|p| p.into_inner()).messaging_root.clone();
            if let Err(e) = crate::rotation_wake::pin_fork(&root, uid, &id) { eprintln!("cm-daemon: rotation wake fork pin: {e}"); }
        }
    }
    // 3. The first message writes a Claude fork's file; a Codex fork's
    //    rollout is bound by the detector. Either way the new transcript must
    //    record a turn (a Claude fork) or the notice (its marker) before the
    //    rotation counts.
    let marker = format!(" {}", nonce());
    let needle = format!("[cm-rotation{marker}]");
    let requester = registry().lock().unwrap_or_else(|p| p.into_inner()).get(uid).and_then(|r| r.requested_by.clone());
    let notice = format!("{}{cron_note}", after_notice_for(snap.from_bytes, &marker, requester.as_deref()));
    if claude { if let Err(e) = update_loading_marker(state_arc, uid, true) { eprintln!("cm-daemon: rotation loading deadline for {uid}: {e}"); } }
    set_phase(uid, if claude { "loading" } else { "notifying" }, if claude { Some(loading_cap(state_arc)) } else { Some(verify_deadline(snap.from_bytes) + Duration::from_secs(120)) });
    if claude { eprintln!("cm-daemon: rotation of {uid}: loading history ({})", mb(snap.from_bytes)); }
    let mut ready_at = None;
    let delivered = if claude {
        // A large fork loads its history after the process is up: wait for
        // its composer, then make sure the notice was submitted (#24: a 1 GB
        // fork took the notice while still loading and never sent it).
        deliver_ready(state_arc, uid, notice, &needle, &mut ready_at,
                      pinned.as_deref().map(|p| (p, 0)), &format!("rotation-after:{uid}{marker}"))
    } else if deliver(state_arc, uid, notice) {
        Delivered::Unconfirmed
    } else {
        Delivered::Vanished
    };
    if delivered == Delivered::LoadingCap {
        loading_cap_reconcile(state_arc, uid, &snap, pinned.as_deref());
        return;
    }
    if delivered == Delivered::ScanLimit {
        alert_rotation(state_arc, uid, &snap, true, MESSAGE_SCAN_BYTES);
        leave_unconfirmed_with_limit(state_arc, uid, &snap, &pinned.iter().cloned().collect::<Vec<_>>(), "fork scan reached its limit", 0);
        return;
    }
    if delivered == Delivered::Vanished {
        resume_old(state_arc, uid, &snap, "the forked session vanished before its first message", pinned.as_deref());
        return;
    }
    if claude { if let Err(e) = update_loading_marker(state_arc, uid, false) { eprintln!("cm-daemon: rotation loading completion for {uid}: {e}"); } }
    let deadline = ready_at.unwrap_or_else(Instant::now) + verify_deadline(snap.from_bytes);
    set_phase(uid, "verifying", Some(deadline.saturating_duration_since(Instant::now())));
    let mut first_len: Option<(PathBuf, u64)> = None;
    let mut candidates: Vec<PathBuf> = pinned.iter().cloned().collect();
    let mut scans: HashMap<PathBuf, MessageScan> = HashMap::new();
    while Instant::now() < deadline {
        let (live, live_path) = {
            let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
            let sess = st.sessions.get(uid);
            (sess.is_some(), sess.and_then(|s| s.transcript_path.clone()).map(PathBuf::from))
        };
        if let Some(p) = live_path.filter(|p| p != &snap.from_path && !candidates.contains(p)) {
            candidates.push(p);
        }
        for to_path in &candidates {
            if first_len.as_ref().is_none_or(|(p, _)| p != to_path) && Some(to_path) != pinned.as_ref() {
                first_len = Some((to_path.clone(), std::fs::metadata(to_path).map(|m| m.len()).unwrap_or(0)));
            }
            let since = first_len.as_ref().filter(|(p, _)| p == to_path).map_or(0, |(_, n)| *n);
            let scanned = scans.entry(to_path.clone()).or_insert_with(|| MessageScan::new(0)).poll(to_path);
            if let ScanResult::Limit(reason) = &scanned {
                alert_rotation(state_arc, uid, &snap, true, MESSAGE_SCAN_BYTES);
                leave_unconfirmed_with_limit(state_arc, uid, &snap, &candidates, reason, 0);
                return;
            }
            if let ScanResult::Found(bytes) = scanned {
                if !fork_took(to_path, &needle, claude, since) { continue; }
                if live && bind_written_fork(state_arc, uid, to_path) {
                    succeed(state_arc, uid, &snap, to_path, bytes, "rotated");
                } else {
                    keep_fork(state_arc, uid, &snap, to_path, "the fork exited after recording turns");
                }
                return;
            }
        }
        if !live {
            resume_old(state_arc, uid, &snap, "the forked session exited before writing its transcript", pinned.as_deref());
            return;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let why = "the fork wrote no transcript in time (API error or a menu?)";
    if !may_resume_after_wait(claude, state_arc.lock().unwrap_or_else(|p| p.into_inner()).sessions.contains_key(uid)) {
        leave_unconfirmed_live(state_arc, uid, &snap, &candidates, why);
        return;
    }
    resume_old(state_arc, uid, &snap, why, pinned.as_deref());
}

#[derive(Debug, PartialEq, Eq)]
enum ForkEvidence { NoTurn, Turn, Uncertain }

/// Inspect an exited fork with the same bounded, forward-only scanner.
fn recovery_fork_state(path: Option<&Path>) -> ForkEvidence {
    let Some(path) = path else { return ForkEvidence::NoTurn };
    let mut scan = MessageScan::new(0);
    loop {
        match scan.poll(path) {
            ScanResult::Found(_) => return ForkEvidence::Turn,
            ScanResult::Limit(_) => return ForkEvidence::Uncertain,
            ScanResult::Pending { eof: true, partial } => return if partial { ForkEvidence::Uncertain } else { ForkEvidence::NoTurn },
            ScanResult::Pending { .. } => {}
        }
    }
}

fn resume_old(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, snap: &Snapshot, why: &str, fork: Option<&Path>) {
    let source_bytes = std::fs::metadata(&snap.from_path).map(|m| m.len()).unwrap_or(snap.from_bytes);
    // Never signal a live or not-yet-reaped process. A fork is reconciled
    // asynchronously; an unexpected source process remains fenced.
    if state_arc.lock().unwrap_or_else(|p| p.into_inner()).sessions.contains_key(uid) {
        if let Some(fork) = fork { leave_unconfirmed_live(state_arc, uid, snap, &[fork.to_path_buf()], why); }
        else { retain_reconciliation(state_arc, uid, format!("{why}; a process is still present")); }
        return;
    }
    set_phase(uid, "falling back", Some(verify_deadline(source_bytes) + Duration::from_secs(120)));
    match recovery_fork_state(fork) {
        ForkEvidence::Turn => {
            if let Some(fork) = fork { keep_fork(state_arc, uid, snap, fork, &format!("{why}, but the fork holds turns")); }
            return;
        }
        ForkEvidence::Uncertain => {
            let message = format!("{why}; the stopped fork {} has incomplete or unreadable records; preserved both transcripts for operator reconciliation", fork.map(|p| p.display().to_string()).unwrap_or_default());
            retain_reconciliation(state_arc, uid, message);
            alert_rotation(state_arc, uid, snap, true, MESSAGE_SCAN_BYTES);
            return;
        }
        ForkEvidence::NoTurn => {}
    }
    match crate::control::methods::restore_one_session_launch(
        state_arc,
        &snap.workspace_id,
        &snap.worktree,
        &snap.entry,
        None,
        false,
    ) {
        Ok(result) if result["launched"] != false => {
            let bound = {
                let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
                st.sessions.get(uid).is_some_and(|s| s.transcript_path.as_deref() == snap.from_path.to_str())
                    && st.daemon_sessions_path.as_deref().is_none_or(|path| {
                        st.save_daemon_sessions_checked(path).map_err(|e| eprintln!("cm-daemon: rotation fallback binding not persisted: {e}")).is_ok()
                    })
            };
            if !bound {
                retain_reconciliation(state_arc, uid, format!("{why}; the original transcript could not be durably rebound"));
                return;
            }
            // Viewers were told about the fork: point them back.
            rebroadcast_binding(state_arc, uid);
            if snap.entry.session_type == "claude-code" {
                // Queue the notice durably; do not make restoration wait for
                // the large original to finish loading a second time.
                let key = format!("rotation-fallback:{uid}:{}", nonce());
                publish_notice(state_arc, uid, &key, &fallback_notice(why), FALLBACK_NEEDLE);
            } else {
                deliver(state_arc, uid, fallback_notice(why));
            }
            // Again, for a viewer that was still reattaching the first time.
            rebroadcast_binding(state_arc, uid);
            update(uid, |r| r.path = "fallback-resume");
            fail(state_arc, uid, format!("{why}; resumed the original transcript {}", snap.from_id));
        }
        Ok(_) => retain_reconciliation(state_arc, uid, format!("{why}; resuming the original was deferred")),
        Err((_, e)) => retain_reconciliation(state_arc, uid, format!("{why}; resuming the original also failed: {e}")),
    }
}

// ---- the automatic policy -------------------------------------------------

/// Compaction counts per transcript, scanned incrementally (offset, count).
fn compaction_cache() -> &'static Mutex<HashMap<PathBuf, (u64, u64)>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<PathBuf, (u64, u64)>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `compact_boundary` rows in `path`, reading only what was appended since
/// the last call (the files only grow; a shrink restarts the count).
pub fn compactions(path: &Path) -> u64 {
    use std::io::{BufRead, Seek, SeekFrom};
    let Ok(meta) = std::fs::metadata(path) else { return 0 };
    let len = meta.len();
    let mut cache = compaction_cache().lock().unwrap_or_else(|p| p.into_inner());
    let (mut offset, mut count) = cache.get(path).copied().unwrap_or((0, 0));
    if len < offset {
        (offset, count) = (0, 0);
    }
    if let Ok(mut f) = std::fs::File::open(path) {
        if f.seek(SeekFrom::Start(offset)).is_ok() {
            let mut reader = std::io::BufReader::with_capacity(1 << 20, f);
            let mut line = Vec::new();
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if line.last() != Some(&b'\n') {
                            break; // a partial last line: count it next time
                        }
                        offset += n as u64;
                        if line.windows(18).any(|w| w == b"\"compact_boundary\"") {
                            count += 1;
                        }
                    }
                }
            }
        }
    }
    cache.insert(path.to_path_buf(), (offset, count));
    count
}

/// Sessions whose before-notice went out (uid → transcript id it was for).
fn noticed() -> &'static Mutex<HashMap<String, String>> {
    static N: std::sync::OnceLock<Mutex<HashMap<String, String>>> = std::sync::OnceLock::new();
    N.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Why a transcript is over the policy's thresholds, if it is.
pub fn over_threshold(cfg: &crate::config::TranscriptRotationConfig, bytes: u64, compactions: u64) -> Option<String> {
    if cfg.max_bytes > 0 && bytes >= cfg.max_bytes {
        return Some(format!("transcript is {} (threshold {})", mb(bytes), mb(cfg.max_bytes)));
    }
    if cfg.max_compactions > 0 && compactions >= cfg.max_compactions {
        return Some(format!("{compactions} compactions (threshold {})", cfg.max_compactions));
    }
    None
}

fn before_notice(why: &str) -> String {
    format!(
        "[cm-rotation] Heads-up: your {why}. Claude Code slows down badly on transcripts this \
         large, so CM will move this conversation to a fresh transcript right after your next \
         turn ends (with no tool or background job running). You will continue from your latest \
         compaction summary at the same CM session, name, task and workspace; messages that \
         arrive meanwhile wait for the new transcript. Keep anything a successor would need in \
         files, board items or notes, as usual; nothing to do otherwise."
    )
}

/// A rotation asked for but not at a boundary yet: an agent's own request,
/// or an operator's forced one that met a turn in progress. Carried out at
/// the session's next turn end ([`on_turn_end`]), else by the policy pass.
#[derive(Clone, Debug)]
struct Arm {
    reason: String,
    origin: Origin,
    armed_at: f64,
    requested_by: Option<String>,
}

fn arms() -> &'static Mutex<HashMap<String, Arm>> {
    static R: std::sync::OnceLock<Mutex<HashMap<String, Arm>>> = std::sync::OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Where arms persist (set at brain start), so a restart keeps them.
fn arms_path() -> &'static std::sync::OnceLock<PathBuf> {
    static P: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    &P
}

fn write_arms(arms: &HashMap<String, Arm>) -> std::io::Result<()> {
    let Some(path) = arms_path().get() else { return Ok(()) };
    let v: serde_json::Map<String, Value> = arms
        .iter()
        .map(|(uid, a)| {
            (uid.clone(), json!({"reason": a.reason, "origin": a.origin.as_str(), "armed_at": a.armed_at,
                                 "requested_by": a.requested_by}))
        })
        .collect();
    crate::state::write_json_atomic(path, &Value::Object(v).to_string(), true)
}

fn save_arms(arms: &HashMap<String, Arm>) {
    if let Err(e) = write_arms(arms) {
        eprintln!("cm-daemon: rotation arms not saved: {e}");
    }
}

/// Load persisted arms (brain start).
fn load_arms(path: &Path) {
    let _ = arms_path().set(path.to_path_buf());
    let loaded: HashMap<String, Arm> = inflight_read(path)
        .into_iter()
        .filter_map(|(uid, v)| {
            let origin = match v["origin"].as_str()? {
                "operator" => Origin::Operator,
                "agent" => Origin::Agent,
                _ => Origin::Policy,
            };
            Some((uid, Arm {
                reason: v["reason"].as_str()?.to_string(),
                origin,
                armed_at: v["armed_at"].as_f64()?,
                requested_by: v["requested_by"].as_str().map(str::to_string),
            }))
        })
        .collect();
    if !loaded.is_empty() {
        eprintln!("cm-daemon: {} armed rotation(s) carried over from the previous brain", loaded.len());
    }
    arms().lock().unwrap_or_else(|p| p.into_inner()).extend(loaded);
}

fn arm_insert(uid: &str, arm: Arm) {
    let mut a = arms().lock().unwrap_or_else(|p| p.into_inner());
    a.insert(uid.to_string(), arm);
    save_arms(&a);
}

fn arm_remove(uid: &str) {
    let mut a = arms().lock().unwrap_or_else(|p| p.into_inner());
    if a.remove(uid).is_some() {
        save_arms(&a);
    }
}

/// Whether a rotation of `uid` is armed (waits for its next turn end).
pub fn armed(uid: &str) -> bool {
    arms().lock().unwrap_or_else(|p| p.into_inner()).contains_key(uid)
}

/// An armed rotation that found no usable turn end in this long is dropped.
const ARM_EXPIRY_SECS: f64 = 6.0 * 3600.0;

/// How long the hold on new wakes lasts at most (a daemon that dies with a
/// hold in place stops holding after this).
const HOLD_SECS: f64 = 30.0 * 60.0;

/// Who holds a uid's wakes. Each feature lifts only its own hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HoldOwner {
    /// A due rotation waiting for a clean turn end (capped per episode).
    Due,
    /// A rotation that is running.
    Rotation,
    /// A handoff that is running.
    Handoff,
    /// Native Codex continuation recovery in the existing process.
    CodexRecovery,
    /// A guarded ordinary Claude limit-recovery prompt.
    ClaudeAccountRecovery,
}

struct Hold {
    root: PathBuf,
    owner: HoldOwner,
    /// When this due episode's hold began (the cap counts from here).
    episode_start: f64,
    /// The particular explicit arm that created this hold, if any.
    due_arm: Option<f64>,
    /// A policy request also needs this episode's hold.
    due_policy: bool,
}

fn holds() -> &'static Mutex<HashMap<String, Hold>> {
    static H: std::sync::OnceLock<Mutex<HashMap<String, Hold>>> = std::sync::OnceLock::new();
    H.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The messaging root, for lifting a hold this brain has no record of.
fn messaging_root() -> &'static std::sync::OnceLock<PathBuf> {
    static R: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    &R
}

/// A due session's wakes are held for at most this long in all (one
/// episode); renewals never extend it, so wakes are delayed minutes, not
/// hours.
const DUE_HOLD_CAP_SECS: f64 = 10.0 * 60.0;
/// After a spent episode, no new due hold for this long.
const DUE_HOLD_REST_SECS: f64 = 60.0 * 60.0;

/// Hold `uid`'s new wakes for the new process (`notifications::set_hold`).
/// A due hold never replaces a running rotation's or handoff's, and stops
/// renewing once its episode has held for [`DUE_HOLD_CAP_SECS`]. Returns
/// whether wakes are held now.
pub(crate) fn hold(state: &DaemonState, uid: &str, owner: HoldOwner) -> bool {
    hold_for_arm(state, uid, owner, None)
}

fn hold_for_arm(state: &DaemonState, uid: &str, owner: HoldOwner, due_arm: Option<f64>) -> bool {
    let _ = messaging_root().set(state.messaging_root.clone());
    let t = now();
    let mut h = holds().lock().unwrap_or_else(|p| p.into_inner());
    let (episode_start, until, hold_arm, policy) = match (owner, h.get(uid)) {
        (HoldOwner::Due, Some(e)) if e.owner != HoldOwner::Due => return true,
        (HoldOwner::Due, Some(e)) => {
            let age = t - e.episode_start;
            if age >= DUE_HOLD_CAP_SECS + DUE_HOLD_REST_SECS {
                (t, t + DUE_HOLD_CAP_SECS, due_arm, due_arm.is_none())
            } else if age >= DUE_HOLD_CAP_SECS {
                return false;
            } else {
                (e.episode_start, e.episode_start + DUE_HOLD_CAP_SECS,
                    due_arm.or(e.due_arm), e.due_policy || due_arm.is_none())
            }
        }
        (HoldOwner::Due, None) => (t, t + DUE_HOLD_CAP_SECS, due_arm, due_arm.is_none()),
        (_, _) => (t, t + HOLD_SECS, None, false),
    };
    if let Err(e) = crate::notifications::set_hold(&state.messaging_root, uid, until) {
        eprintln!("cm-daemon: could not hold wakes of {uid}: {e}");
        return false;
    }
    h.insert(uid.to_string(), Hold { root: state.messaging_root.clone(), owner, episode_start, due_arm: hold_arm, due_policy: policy });
    true
}

/// Lift `owner`'s hold on `uid`: queued wakes go to whatever runs there now.
/// Another owner's hold is left alone. A due episode keeps its original start
/// even after early release, so a later retry cannot reset the cap.
pub(crate) fn unhold(uid: &str, owner: HoldOwner) {
    let mut h = holds().lock().unwrap_or_else(|p| p.into_inner());
    let root = match h.get(uid) {
        Some(e) if e.owner != owner => return,
        Some(e) => {
            let root = e.root.clone();
            if owner != HoldOwner::Due {
                h.remove(uid);
            }
            root
        }
        // Nothing in this brain owns it (a hold from before a restart).
        None => match messaging_root().get() {
            Some(root) => root.clone(),
            None => return,
        },
    };
    crate::notifications::clear_hold(&root, uid);
}

/// Remove only a due hold, including its episode record. The caller owns the
/// daemon state lock, serializing this with an armed start and a retry.
fn forget_due_hold(uid: &str) -> bool {
    let mut h = holds().lock().unwrap_or_else(|p| p.into_inner());
    if h.get(uid).is_some_and(|entry| entry.owner == HoldOwner::Due) {
        let entry = h.remove(uid).expect("checked above");
        crate::notifications::clear_hold(&entry.root, uid);
        true
    } else {
        false
    }
}

fn forget_arm_hold(uid: &str, armed_at: f64) -> bool {
    let mut h = holds().lock().unwrap_or_else(|p| p.into_inner());
    if h.get(uid).is_some_and(|entry| entry.owner == HoldOwner::Due && entry.due_arm == Some(armed_at)) {
        if h.get(uid).is_some_and(|entry| entry.due_policy) {
            h.get_mut(uid).expect("checked above").due_arm = None;
            return false;
        }
        let entry = h.remove(uid).expect("checked above");
        crate::notifications::clear_hold(&entry.root, uid);
        true
    } else { false }
}

/// Cancel a queued rotation, never the process of a rotation already running.
pub fn cancel(state: &Arc<Mutex<DaemonState>>, uid: &str) -> MethodResult {
    let _state = state.lock().unwrap_or_else(|p| p.into_inner());
    let mut guard = arms().lock().unwrap_or_else(|p| p.into_inner());
    let mut next = guard.clone();
    let removed_arm = next.remove(uid);
    let was_armed = removed_arm.is_some();
    if was_armed {
        write_arms(&next).map_err(|e| (ErrorCode::Internal, format!("could not persist rotation cancellation: {e}")))?;
        *guard = next;
    }
    drop(guard);
    let hold_removed = removed_arm.is_some_and(|arm| forget_arm_hold(uid, arm.armed_at));
    Ok(json!({"ok": true, "session_uid": uid, "cancelled": was_armed,
           "due_hold_removed": hold_removed, "in_progress": in_progress(uid)}))
}

/// Who holds `uid`'s wakes in this brain, if anyone.
#[cfg(test)]
fn hold_owner(uid: &str) -> Option<HoldOwner> {
    holds().lock().unwrap_or_else(|p| p.into_inner()).get(uid).map(|h| h.owner)
}

/// Arm a rotation of `uid` for its next turn end, holding new wakes so that
/// turn end is not raced by one. Returns what it will wait for.
pub fn arm(state: &DaemonState, uid: &str, reason: &str, origin: Origin) -> Result<Value, (ErrorCode, String)> {
    arm_by(state, uid, reason, origin, None)
}

/// [`arm`], recording which other session asked (`requested_by`).
pub fn arm_by(
    state: &DaemonState,
    uid: &str,
    reason: &str,
    origin: Origin,
    requested_by: Option<String>,
) -> Result<Value, (ErrorCode, String)> {
    match state.sessions.get(uid) {
        Some(s) if matches!(s.session_type.as_str(), "claude-code" | "codex") && s.transcript_path.is_some() => {}
        Some(s) if !matches!(s.session_type.as_str(), "claude-code" | "codex") => {
            return Err((ErrorCode::InvalidParams, format!("only Claude and Codex sessions rotate (this is {})", s.session_type)))
        }
        Some(_) => return Err((ErrorCode::Conflict, "the session has no bound transcript yet".into())),
        None => return Err((ErrorCode::NotFound, format!("session '{uid}' is not live on this host"))),
    }
    let armed_at = now();
    arm_insert(uid, Arm { reason: reason.to_string(), origin, armed_at, requested_by });
    hold_for_arm(state, uid, HoldOwner::Due, Some(armed_at));
    Ok(json!({
        "ok": true,
        "queued": true,
        "armed": true,
        "session_uid": uid,
        "note": "CM moves this conversation to a fresh transcript as soon as its current turn ends \
                 (within a second or two). New wakes wait for the new transcript. End your turn normally.",
    }))
}

/// Queue `uid`'s own request (an agent asks mid-turn): armed for its next
/// turn end.
pub fn request(state: &DaemonState, uid: &str, reason: &str) -> Result<Value, (ErrorCode, String)> {
    arm(state, uid, reason, Origin::Agent)
}

/// An agent's request for its own session (`requested_by: None`) or, with
/// authority checked by the caller, for another one: armed for that
/// session's next turn end, at its own safe boundary.
pub fn request_by(
    state: &DaemonState,
    uid: &str,
    reason: &str,
    requested_by: Option<String>,
) -> Result<Value, (ErrorCode, String)> {
    arm_by(state, uid, reason, Origin::Agent, requested_by)
}

/// Called when `uid` reports a turn end (`session.turn_ended` /
/// `session.agent_report`). A session that is due (armed, or over the size
/// threshold) rotates right then, within about a second, before the next
/// wake starts another turn. Runs on its own thread; returns at once.
pub fn on_turn_end(state_arc: &Arc<Mutex<DaemonState>>, uid: &str) {
    if in_progress(uid) || crate::handoff::in_progress(uid) {
        return;
    }
    let due = armed(uid) || {
        let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        policy_due(&st, uid).is_some()
    };
    if !due {
        return;
    }
    let state = Arc::clone(state_arc);
    let uid = uid.to_string();
    let _ = std::thread::Builder::new().name(format!("cm-rotate-turn-{uid}")).spawn(move || {
        // The Stop report can reach the daemon before the agent's state
        // source (presence, the relay) says idle; that observation lands a
        // moment later, backdated. Start the moment it reads idle; if it
        // never does in the window (a wake already started the next turn),
        // try anyway: the refusal holds new wakes for the next turn end.
        let deadline = Instant::now() + TURN_END_WINDOW;
        loop {
            std::thread::sleep(TURN_END_POLL);
            let idle = {
                let st = state.lock().unwrap_or_else(|p| p.into_inner());
                st.sessions
                    .get(&uid)
                    .is_some_and(|s| crate::agent_state::current(s).state == crate::agent_state::State::Idle)
            };
            if idle || Instant::now() >= deadline {
                break;
            }
        }
        try_due(&state, &uid);
    });
}

/// How long after a reported turn end the agent may take to read idle.
const TURN_END_WINDOW: Duration = Duration::from_secs(5);
const TURN_END_POLL: Duration = Duration::from_millis(100);

/// Why the policy wants `uid` rotated now, if it does (over the size
/// threshold, not backing off, a Claude session the boundary can accept).
fn policy_due(state: &DaemonState, uid: &str) -> Option<String> {
    let cfg = &state.config.transcript_rotation;
    if !cfg.enabled || in_progress(uid) || crate::handoff::in_progress(uid) || recently_failed(uid) {
        return None;
    }
    let s = state.sessions.get(uid)?;
    if s.session_type != "claude-code" || s.workflow_run_id.is_some() {
        return None;
    }
    let path = PathBuf::from(s.transcript_path.clone()?);
    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    if rotation_did_not_shrink(uid, &path, cfg.max_bytes) {
        return None;
    }
    // Size only here (a stat); compaction counts are the policy pass's.
    over_threshold(cfg, bytes, 0)
}

/// Whether `path` is the transcript `uid`'s last rotation produced and it is
/// still over the threshold: rotating it again would not help (a fork keeps
/// everything after the last compaction; under 5 MB Claude copies the whole
/// file), so the policy leaves it until it has a new transcript.
fn rotation_did_not_shrink(uid: &str, path: &Path, max_bytes: u64) -> bool {
    let id = crate::session::transcript_id_from_path(&path.to_string_lossy());
    registry().lock().unwrap_or_else(|p| p.into_inner()).get(uid).is_some_and(|r| {
        r.phase == "done" && r.to_id.is_some() && r.to_id == id && r.to_bytes.is_some_and(|b| max_bytes > 0 && b >= max_bytes)
    })
}

/// Retire `uid`'s receipts that will never be confirmed.
fn retire_stale_receipts(state: &DaemonState, uid: &str) {
    match crate::notifications::retire_stale(&state.messaging_root, uid, RETIRE_RECEIPT_SECS, now()) {
        Ok(0) => {}
        Ok(n) => eprintln!("cm-daemon: retired {n} stale unconfirmed notification receipt(s) of {uid}"),
        Err(e) => eprintln!("cm-daemon: retiring stale receipts of {uid}: {e}"),
    }
}

/// The turn-end attempt for a due session.
fn try_due(state_arc: &Arc<Mutex<DaemonState>>, uid: &str) {
    // A rotation or handoff already running owns this session (and its hold).
    if in_progress(uid) || crate::handoff::in_progress(uid) {
        return;
    }
    retire_stale_receipts(&state_arc.lock().unwrap_or_else(|p| p.into_inner()), uid);
    let arm = arms().lock().unwrap_or_else(|p| p.into_inner()).get(uid).cloned();
    let expected_arm = arm.as_ref().map(|a| a.armed_at);
    let (reason, origin, checks) = match arm {
        // An armed request: no idle wait, no Owner-quiet window; only an
        // operator's (Owner's) own request skips the unsent-draft check.
        Some(a) => (
            a.reason,
            a.origin,
            Checks { idle: Duration::ZERO, owner_quiet: Duration::ZERO, draft: a.origin != Origin::Operator, at_turn_end: true, crons_block: false },
        ),
        None => {
            let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
            let Some(why) = policy_due(&st, uid) else { return };
            if notice_first(&st, uid, &why) {
                // The notice's own turn ends next; rotate then.
                return;
            }
            let quiet = Duration::from_secs(st.config.transcript_rotation.owner_quiet_secs);
            (why, Origin::Policy, Checks { idle: Duration::ZERO, owner_quiet: quiet, draft: true, at_turn_end: true, crons_block: false })
        }
    };
    match start_with_arm(state_arc, uid, &reason, origin, checks, expected_arm) {
        Ok(_) => eprintln!("cm-daemon: rotating {uid} at its turn end: {reason}"),
        Err((_, why)) if permanent_refusal(&why) => {
            eprintln!("cm-daemon: rotation of {uid} dropped: {why}");
            let _st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
            let matches = expected_arm.is_none_or(|expected| {
                arms().lock().unwrap_or_else(|p| p.into_inner()).get(uid).is_some_and(|a| a.armed_at == expected)
            });
            if matches {
                arm_remove(uid);
                if let Some(armed_at) = expected_arm { forget_arm_hold(uid, armed_at); }
                else { forget_due_hold(uid); }
            }
        }
        Err((_, why)) => {
            eprintln!("cm-daemon: rotation of {uid} deferred at its turn end: {why}");
            // A wake raced this turn end, or the agent went straight on:
            // hold new wakes so the next turn end is clean. A lasting reason
            // (Owner around, a scheduled wakeup) lets them flow meanwhile.
            // Only this feature's own due hold is renewed or lifted, and a
            // due hold is capped per episode (`hold`).
            let st = state_arc.lock().unwrap_or_else(|p| p.into_inner());
            if expected_arm.is_some_and(|expected| {
                arms().lock().unwrap_or_else(|p| p.into_inner()).get(uid).is_none_or(|a| a.armed_at != expected)
            }) { return; }
            if hold_worthy(&why) {
                hold_for_arm(&st, uid, HoldOwner::Due, expected_arm);
            } else {
                unhold(uid, HoldOwner::Due);
            }
        }
    }
}

/// A session exited on its own (or was killed by someone else): its arm and
/// due hold go with it. A rotation's or handoff's own stop is theirs to
/// handle. Called from `handle_session_exit` (state lock held).
pub(crate) fn on_session_exit(uid: &str) {
    if in_progress(uid) || crate::handoff::in_progress(uid) {
        return;
    }
    arm_remove(uid);
    forget_due_hold(uid);
}

/// Publish the policy's before-notice for `uid`'s current transcript, once.
/// Returns whether it went out now (the rotation then waits a turn).
fn notice_first(state: &DaemonState, uid: &str, why: &str) -> bool {
    let Some(path) = state.sessions.get(uid).and_then(|s| s.transcript_path.clone()) else { return false };
    let id = crate::session::transcript_id_from_path(&path).unwrap_or_default();
    let first = {
        let mut n = noticed().lock().unwrap_or_else(|p| p.into_inner());
        n.get(uid) != Some(&id) && {
            n.insert(uid.to_string(), id.clone());
            true
        }
    };
    if first {
        let marker = format!("[cm-rotation-notice {id}]");
        let text = format!("{marker} {}", before_notice(why));
        match crate::notifications::publish(
            &state.messaging_root,
            uid,
            &format!("rotation-notice:{id}"),
            "rotation",
            &text,
            &marker,
        ) {
            Ok(_) => {}
            // This transcript was already noticed (by an earlier brain, with
            // older wording): nothing more to say before rotating.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return false,
            Err(e) => {
                eprintln!("cm-daemon: rotation notice for {uid}: {e}");
                return false;
            }
        }
    }
    first
}

/// After a failed rotation the policy leaves the session alone this long.
const FAILURE_BACKOFF_SECS: f64 = 6.0 * 3600.0;

/// Whether the policy should still leave `uid` alone after failures: 6 h
/// after the first, doubling with each consecutive one, at most a week.
fn recently_failed(uid: &str) -> bool {
    failures().lock().unwrap_or_else(|p| p.into_inner()).get(uid).is_some_and(|&(count, at)| {
        now() - at < backoff_secs(count)
    })
}

fn backoff_secs(failures: u32) -> f64 {
    (FAILURE_BACKOFF_SECS * 2f64.powi(failures.saturating_sub(1).min(16) as i32)).min(7.0 * 86400.0)
}

/// One policy pass: notice, then rotate at a safe boundary.
pub fn tick(state_arc: &Arc<Mutex<DaemonState>>) {
    let (cfg, candidates) = {
        let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        let cfg = state.config.transcript_rotation.clone();
        if !cfg.enabled {
            return;
        }
        let candidates: Vec<(String, PathBuf)> = state
            .sessions
            .iter()
            .filter(|(_, s)| s.session_type == "claude-code")
            // The boundary always refuses these: no notice, no attempt.
            .filter(|(_, s)| s.workflow_run_id.is_none())
            .filter(|(_, s)| {
                s.continuous_task_id
                    .as_deref()
                    .is_none_or(|ct| crate::continuous::task::load_one(ct).is_none_or(|t| t.in_flight.is_none()))
            })
            .filter_map(|(uid, s)| Some((uid.clone(), PathBuf::from(s.transcript_path.clone()?))))
            .collect();
        (cfg, candidates)
    };
    // Armed requests first (a fallback: they normally run at the next turn
    // end). No threshold, no before-notice (they asked), only the boundary.
    let asked: Vec<(String, f64)> =
        arms().lock().unwrap_or_else(|p| p.into_inner()).iter().map(|(u, a)| (u.clone(), a.armed_at)).collect();
    for (uid, armed_at) in asked {
        if now() - armed_at > ARM_EXPIRY_SECS {
            eprintln!("cm-daemon: armed rotation of {uid} expired without a usable turn end");
            let _state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
            let same = arms().lock().unwrap_or_else(|p| p.into_inner()).get(&uid).is_some_and(|a| a.armed_at == armed_at);
            if same { arm_remove(&uid); forget_due_hold(&uid); }
            continue;
        }
        try_due(state_arc, &uid);
    }
    // Sizes first (a stat each); compactions are counted only for files big
    // enough to matter, off a low-priority thread (the first pass after a
    // brain start reads them from the beginning).
    let sized: Vec<(String, PathBuf, u64)> = candidates
        .into_iter()
        .map(|(uid, path)| {
            let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            (uid, path, bytes)
        })
        .collect();
    let scan: Vec<PathBuf> = sized
        .iter()
        .filter(|(_, _, bytes)| cfg.max_compactions > 0 && *bytes >= compaction_scan_floor(&cfg))
        .map(|(_, p, _)| p.clone())
        .collect();
    let counted = count_compactions_quietly(scan);
    for (uid, path, bytes) in sized {
        if armed(&uid) {
            continue;
        }
        if rotation_did_not_shrink(&uid, &path, cfg.max_bytes) {
            continue;
        }
        let why = over_threshold(&cfg, bytes, counted.get(&path).copied().unwrap_or(0));
        let Some(why) = why else { continue };
        if recently_failed(&uid) {
            continue;
        }
        retire_stale_receipts(&state_arc.lock().unwrap_or_else(|p| p.into_inner()), &uid);
        if notice_first(&state_arc.lock().unwrap_or_else(|p| p.into_inner()), &uid, &why) {
            continue; // rotate at its next turn end, after the notice
        }
        match start(state_arc, &uid, &why, Origin::Policy, false) {
            Ok(_) => {
                eprintln!("cm-daemon: rotating {uid}: {why}");
                return; // one per pass; the next waits for it and a pause
            }
            Err((_, refusal)) => {
                eprintln!("cm-daemon: rotation of {uid} deferred: {refusal}")
            }
        }
    }
}

/// Files smaller than this are not scanned for compactions: a quarter of
/// the size threshold (a session that compacts that often grows fast).
fn compaction_scan_floor(cfg: &crate::config::TranscriptRotationConfig) -> u64 {
    if cfg.max_bytes == 0 {
        0
    } else {
        cfg.max_bytes / 4
    }
}

/// [`compactions`] for each path, on a short-lived thread at the lowest CPU
/// and idle I/O priority. (Niceness is per thread and inherited, so the
/// policy thread itself, whose rotation workers respawn sessions, keeps its
/// own.)
fn count_compactions_quietly(paths: Vec<PathBuf>) -> HashMap<PathBuf, u64> {
    if paths.is_empty() {
        return HashMap::new();
    }
    std::thread::Builder::new()
        .name("cm-rotation-scan".into())
        .spawn(move || {
            lower_priority();
            paths.into_iter().map(|p| {
                let n = compactions(&p);
                (p, n)
            }).collect()
        })
        .ok()
        .and_then(|h| h.join().ok())
        .unwrap_or_default()
}

/// nice 19 and the idle I/O class, for the calling thread only.
fn lower_priority() {
    // SAFETY: plain syscalls on the calling thread's own id.
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, 19);
        const IOPRIO_WHO_PROCESS: libc::c_int = 1;
        const IOPRIO_CLASS_IDLE: libc::c_int = 3;
        libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, tid as libc::c_int, IOPRIO_CLASS_IDLE << 13);
    }
}

/// The policy thread (checks every `check_secs`; config re-read each pass).
pub fn start_policy(state_arc: &Arc<Mutex<DaemonState>>) {
    let state = Arc::clone(state_arc);
    let _ = std::thread::Builder::new().name("cm-rotation-policy".into()).spawn(move || loop {
        let secs = state.lock().unwrap_or_else(|p| p.into_inner()).config.transcript_rotation.check_secs.max(30);
        std::thread::sleep(Duration::from_secs(secs));
        tick(&state);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_name_the_reason() {
        let cfg = crate::config::TranscriptRotationConfig::default();
        assert!(over_threshold(&cfg, 799_000_000, 10_000).is_none(), "the first release counts no compactions");
        assert!(over_threshold(&cfg, 800_000_000, 0).unwrap().contains("800 MB"));
        let cfg = crate::config::TranscriptRotationConfig { max_compactions: 200, ..cfg };
        assert!(over_threshold(&cfg, 1_000, 200).unwrap().contains("200 compactions"));
        assert_eq!(compaction_scan_floor(&cfg), 200_000_000);
        let off = crate::config::TranscriptRotationConfig { max_bytes: 0, max_compactions: 0, ..cfg };
        assert!(over_threshold(&off, u64::MAX, u64::MAX).is_none());
    }

    #[test]
    fn deadlines_and_backoff_scale() {
        assert_eq!(verify_deadline(9_000_000), Duration::from_secs_f64(180.54));
        assert_eq!(verify_deadline(0), Duration::from_secs(180));
        assert_eq!(verify_deadline(1_700_000_000), Duration::from_secs(282));
        assert_eq!(verify_deadline(u64::MAX), Duration::from_secs(1200));
        assert_eq!(backoff_secs(1), 6.0 * 3600.0);
        assert_eq!(backoff_secs(3), 24.0 * 3600.0);
        assert_eq!(backoff_secs(30), 7.0 * 86400.0);
    }

    #[test]
    fn only_one_rotation_can_claim_the_host() {
        let _serial = test_registry_lock();
        let r = |uid: &str| Rotation {
            phase: "stopping", origin: Origin::Operator, reason: String::new(), started_at: now(),
            from_id: uid.into(), from_bytes: 0, to_id: None, to_bytes: None, protect_unwritten: false, path: "fork",
            outcome: None, finished_at: None, requested_by: None,
        };
        claim("ts-claim-a", r("a")).unwrap();
        assert!(claim("ts-claim-b", r("b")).unwrap_err().contains("ts-claim-a"));
        assert_eq!(running_any().as_deref(), Some("ts-claim-a"));
        finish("ts-claim-a", "done", "ok".into());
        claim("ts-claim-b", r("b")).unwrap();
        finish("ts-claim-b", "done", "ok".into());
    }

    #[test]
    fn loading_fork_is_not_abandoned_at_the_old_deadline() {
        let old = verify_deadline(802_000_000);
        let cap = Duration::from_secs(600);
        assert_eq!(loading_decision(true, old + Duration::from_secs(1), cap), LoadingDecision::Wait);
        assert_eq!(loading_decision(true, cap, cap), LoadingDecision::Cap);
        assert_eq!(loading_decision(false, old, cap), LoadingDecision::Vanished);
        assert!(!may_resume_after_wait(true, true), "never reload the large source while Claude lives");
        assert!(may_resume_after_wait(true, false), "a dead fork still falls back");
        assert!(may_resume_after_wait(false, true), "Codex behavior is unchanged");
        let _serial = test_registry_lock();
        test_set_rotating("ts-loading-status", "old", "loading");
        update("ts-loading-status", |r| r.from_bytes = 802_000_000);
        assert_eq!(status("ts-loading-status").unwrap()["progress"], "loading history (802 MB)");
        test_set_running("ts-loading-status", false);
    }

    #[test]
    fn rotation_does_not_stop_a_session_without_a_recovery_marker() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("not-a-directory");
        std::fs::write(&parent, "file").unwrap();
        let old = dir.path().join("old-id.jsonl");
        std::fs::write(&old, "{\"type\":\"user\",\"parentUuid\":null}\n").unwrap();
        let uid = "ts-no-rotation-marker";
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(parent.join("daemon-sessions.json"));
        daemon.messaging_root = dir.path().join("messaging");
        let mut ws = crate::manifest::ManifestWorkspace::default();
        ws.id = "ws-marker".into();
        ws.worktree_path = Some(dir.path().into());
        daemon.workspaces.insert(ws.id.clone(), ws);
        let mut session = idle_session(uid, 0);
        session.workspace_id = "ws-marker".into();
        session.transcript_path = Some(old.to_string_lossy().into_owned());
        let pid = session.pid;
        daemon.sessions.insert(uid.into(), session);
        let state = Arc::new(Mutex::new(daemon));
        let checks = Checks { idle: Duration::ZERO, owner_quiet: Duration::ZERO, draft: false, at_turn_end: true, crons_block: false };
        let error = start_with(&state, uid, "test", Origin::Operator, checks).unwrap_err();
        assert!(error.1.contains("recovery marker could not be saved"), "{}", error.1);
        assert_eq!(state.lock().unwrap().sessions[uid].pid, pid, "the source is still running");
        assert!(!in_progress(uid));
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    #[test]
    fn fork_loading_cap_defaults_to_ten_minutes_and_is_configurable() {
        let config = crate::config::TranscriptRotationConfig::default();
        assert_eq!(config.loading_cap_secs, 600);
        let config: crate::config::TranscriptRotationConfig = toml::from_str("loading_cap_secs = 42").unwrap();
        let cap = Duration::from_secs(config.loading_cap_secs);
        assert_eq!(loading_decision(true, Duration::from_secs(41), cap), LoadingDecision::Wait);
        assert_eq!(loading_decision(true, Duration::from_secs(42), cap), LoadingDecision::Cap);
    }

    #[test]
    fn loading_cap_alerts_both_and_never_stops_a_live_fork() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-cap-live";
        let old = dir.path().join("old-id.jsonl");
        let fork = dir.path().join("new-id.jsonl");
        std::fs::write(&old, "{\"type\":\"user\",\"parentUuid\":null}\n").unwrap();
        let mut daemon = DaemonState::new();
        daemon.messaging_root = dir.path().join("messaging");
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut session = idle_session(uid, 0);
        session.managed_by_uid = Some("manager".into());
        session.transcript_path = Some(fork.to_string_lossy().into_owned());
        let pid = session.pid;
        session.input_handle().write_and_stamp_operator(b"unsent draft").unwrap();
        daemon.sessions.insert(uid.into(), session);
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_id":"old-id","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old-id".into(), from_bytes:0 };
        inflight_put(&daemon, uid, &snap).unwrap();
        persist_fork_before_launch(&daemon, uid, &snap, &fork, None).unwrap();
        let root = daemon.messaging_root.clone();
        crate::rotation_wake::begin(&root, uid, "old-id", now(), Some("manager".into()), pid - 1, None).unwrap();
        crate::rotation_wake::activate(&root, uid).unwrap();
        let state = Arc::new(Mutex::new(daemon));
        test_set_rotating(uid, "old-id", "loading");
        loading_cap_reconcile(&state, uid, &snap, Some(&fork));
        let deadline = Instant::now() + Duration::from_secs(3);
        while crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty() && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        {
            let st = state.lock().unwrap();
            assert_eq!(st.sessions[uid].pid, pid);
            assert!(!st.sessions[uid].last_exit.kernel_set(), "the fork must not receive a kill");
            assert_eq!(st.sessions[uid].transcript_path.as_deref(), fork.to_str());
            assert_eq!(crate::owner_attention::snapshot(&st).unwrap().len(), 1);
        }
        assert!(in_progress(uid));
        assert_eq!(status(uid).unwrap()["phase"], "reconciling", "the live fork remains fenced");
        let deadline = Instant::now() + Duration::from_secs(3);
        while crate::notifications::snapshot_strict(&root, "manager").unwrap().0.is_empty() && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 1, "one alert per rotation");
        std::fs::write(&fork, "{\"type\":\"user\",\"parentUuid\":null}\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while in_progress(uid) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        assert!(!in_progress(uid));
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    #[test]
    fn rotation_alert_locked_queue_does_not_block_reconciler_start() {
        use std::os::fd::AsRawFd;
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-cap-lock";
        let old = dir.path().join("old.jsonl");
        let fork = dir.path().join("fork.jsonl");
        std::fs::write(&old, "").unwrap();
        let mut daemon = DaemonState::new();
        daemon.messaging_root = dir.path().join("messaging");
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut session = idle_session(uid, 0);
        session.managed_by_uid = Some("manager".into());
        session.transcript_path = Some(fork.to_string_lossy().into_owned());
        daemon.sessions.insert(uid.into(), session);
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_id":"old","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old".into(), from_bytes:0 };
        inflight_put(&daemon, uid, &snap).unwrap();
        persist_fork_before_launch(&daemon, uid, &snap, &fork, None).unwrap();
        let queue = crate::notifications::directory(&daemon.messaging_root, "manager");
        std::fs::create_dir_all(&queue).unwrap();
        let guard = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(queue.join("queue.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let state = Arc::new(Mutex::new(daemon));
        test_set_rotating(uid, "old", "loading");
        let worker_state = Arc::clone(&state);
        let worker_fork = fork.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            loading_cap_reconcile(&worker_state, uid, &snap, Some(&worker_fork));
            tx.send(()).unwrap();
        });
        let completed = rx.recv_timeout(Duration::from_millis(750));
        unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_UN); }
        worker.join().unwrap();
        assert!(completed.is_ok(), "queue lock delayed the rotation reconciler");
        assert_eq!(status(uid).unwrap()["phase"], "reconciling");
        std::fs::write(&fork, "{\"type\":\"user\",\"parentUuid\":null}\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while in_progress(uid) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    #[test]
    fn rotation_alert_retries_scan_condition_after_transient_marker_write_error() {
        use std::os::unix::fs::PermissionsExt;
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-alert-write-retry";
        let old = dir.path().join("old.jsonl");
        let fork = dir.path().join("fork.jsonl");
        let mut daemon = DaemonState::new();
        daemon.messaging_root = dir.path().join("messaging");
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut session = idle_session(uid, 0);
        session.managed_by_uid = Some("manager".into());
        daemon.sessions.insert(uid.into(), session);
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old".into(), from_bytes:0 };
        test_set_rotating(uid, "old", "reconciling");
        inflight_put(&daemon, uid, &snap).unwrap();
        persist_fork_before_launch(&daemon, uid, &snap, &fork, None).unwrap();
        let root = daemon.messaging_root.clone();
        std::fs::create_dir_all(crate::notifications::directory(&root, "manager")).unwrap();
        let state = Arc::new(Mutex::new(daemon));
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        alert_rotation(&state, uid, &snap, true, 64);
        let queued = pending_alert_for_test(uid);
        let deadline = Instant::now() + Duration::from_secs(3);
        while crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len() < 2 && Instant::now() < deadline {
            crate::rotation_wake::forced_pass(&state);
            std::thread::sleep(Duration::from_millis(20));
        }
        let delivered = crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(queued, "failed scan condition must remain in memory");
        assert_eq!(delivered, 2, "the manager still receives cap and scan while marker writes fail");
        retry_pending_alerts(&state);
        crate::rotation_wake::forced_pass(&state);
        let deadline = Instant::now() + Duration::from_secs(3);
        while crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let marker = inflight_read(&dir.path().join("rotations-inflight.json"));
        assert_eq!(marker[uid]["alert_scan"], true);
        assert_eq!(marker[uid]["alert_scan_bytes"], 64);
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 2);
        inflight_remove(&state.lock().unwrap(), uid, &snap.op_id);
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    #[test]
    fn corrupt_marker_still_alerts_from_pending_memory() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-corrupt-alert";
        let old = dir.path().join("old.jsonl");
        let fork = dir.path().join("b910079c-b751-4ebd-966c-0c87754dd251.jsonl");
        let mut daemon = DaemonState::new();
        daemon.messaging_root = dir.path().join("messaging");
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut session = idle_session(uid, 0);
        session.managed_by_uid = Some("manager".into());
        daemon.sessions.insert(uid.into(), session);
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old".into(), from_bytes:0 };
        test_set_rotating(uid, "old", "reconciling");
        inflight_put(&daemon, uid, &snap).unwrap();
        persist_fork_before_launch(&daemon, uid, &snap, &fork, None).unwrap();
        let path = dir.path().join("rotations-inflight.json");
        let original = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"corrupt marker").unwrap();
        let root = daemon.messaging_root.clone();
        let state = Arc::new(Mutex::new(daemon));
        alert_rotation(&state, uid, &snap, true, 64);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            crate::rotation_wake::forced_pass(&state);
            let owner = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len();
            let manager = crate::notifications::snapshot_strict(&root, "manager").map(|v| v.0.len()).unwrap_or(0);
            if owner == 2 && manager == 2 { break; }
            assert!(Instant::now() < deadline, "both recipients must receive cap and scan from memory");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::write(&path, original).unwrap();
        retry_pending_alerts(&state);
        inflight_remove(&state.lock().unwrap(), uid, &snap.op_id);
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    #[test]
    fn loading_restores_and_retains_cached_facts_after_timestamp_damage() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-loading-facts";
        let old = dir.path().join("old.jsonl");
        let fork_id = "b910079c-b751-4ebd-966c-0c87754dd251";
        let fork = dir.path().join(format!("{fork_id}.jsonl"));
        let mut daemon = DaemonState::new();
        daemon.messaging_root = dir.path().join("messaging");
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut session = idle_session(uid, 0);
        session.managed_by_uid = Some("manager".into());
        daemon.sessions.insert(uid.into(), session);
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old".into(), from_bytes:0 };
        test_set_rotating(uid, "old", "reconciling");
        inflight_put(&daemon, uid, &snap).unwrap();
        persist_fork_before_launch(&daemon, uid, &snap, &fork, None).unwrap();
        let path = dir.path().join("rotations-inflight.json");
        let original = inflight_read(&path);
        let started = original[uid]["rotation_started"].as_f64().unwrap();
        let mut poisoned = original[uid].clone();
        let fields = poisoned.as_object_mut().unwrap();
        fields.remove("at"); fields.remove("rotation_started"); fields.remove("fork_path");
        cache_marker(uid, &poisoned);
        let cached = marker_cache().lock().unwrap().get(&(uid.into(), snap.op_id.clone())).cloned().unwrap();
        assert_eq!(cached["rotation_started"], json!(started));
        assert_eq!(cached["fork_path"], json!(fork));
        let mut altered = original[uid].clone();
        altered["at"] = json!(started + 10.0);
        altered["rotation_started"] = json!(started + 10.0);
        altered["fork_path"] = json!(dir.path().join("b910079c-b751-4ebd-966c-0c87754dd252.jsonl"));
        altered["alert_fork_id"] = json!("b910079c-b751-4ebd-966c-0c87754dd252");
        cache_marker(uid, &altered);
        let cached = marker_cache().lock().unwrap().get(&(uid.into(), snap.op_id.clone())).cloned().unwrap();
        assert_eq!(cached["rotation_started"], json!(started));
        assert_eq!(cached["fork_path"], json!(fork));
        assert_eq!(cached["alert_fork_id"], fork_id);
        let mut damaged = original.clone();
        let fields = damaged.get_mut(uid).unwrap().as_object_mut().unwrap();
        fields.remove("at"); fields.remove("rotation_started");
        std::fs::write(&path, Value::Object(damaged).to_string()).unwrap();
        let root = daemon.messaging_root.clone();
        let state = Arc::new(Mutex::new(daemon));
        update_loading_marker(&state, uid, true).unwrap();
        let repaired = inflight_read(&path);
        assert_eq!(repaired[uid]["rotation_started"], json!(started));
        assert_eq!(repaired[uid]["fork_path"], json!(fork));
        assert_eq!(repaired[uid]["alert_fork_id"], fork_id);
        alert_rotation(&state, uid, &snap, false, MESSAGE_SCAN_BYTES);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            crate::rotation_wake::forced_pass(&state);
            let owner = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len();
            let manager = crate::notifications::snapshot_strict(&root, "manager").map(|v| v.0.len()).unwrap_or(0);
            if owner == 1 && manager == 1 { break; }
            assert!(Instant::now() < deadline, "the repaired loading marker must alert both recipients");
            std::thread::sleep(Duration::from_millis(20));
        }
        inflight_remove(&state.lock().unwrap(), uid, &snap.op_id);
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    #[test]
    fn damaged_marker_entries_use_pending_or_cached_alert_facts() {
        use std::sync::atomic::Ordering;
        struct Reset;
        impl Drop for Reset { fn drop(&mut self) { FAIL_ALERT_MARKER_WRITE.store(false, Ordering::SeqCst); } }
        let _serial = test_registry_lock();
        let _reset = Reset;
        for case in ["empty-after", "empty-before", "missing-id", "invalid-id", "missing-time", "invalid-time", "missing-entry"] {
            let dir = tempfile::tempdir().unwrap();
            let uid = format!("ts-r9-{case}");
            let old = dir.path().join("old.jsonl");
            let fork = dir.path().join("b910079c-b751-4ebd-966c-0c87754dd251.jsonl");
            let mut daemon = DaemonState::new();
            daemon.messaging_root = dir.path().join("messaging");
            daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
            let mut session = idle_session(&uid, 0);
            session.managed_by_uid = Some("manager".into());
            daemon.sessions.insert(uid.clone(), session);
            let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_path":old})).unwrap();
            let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old".into(), from_bytes:0 };
            test_set_rotating(&uid, "old", "reconciling");
            inflight_put(&daemon, &uid, &snap).unwrap();
            persist_fork_before_launch(&daemon, &uid, &snap, &fork, None).unwrap();
            let path = dir.path().join("rotations-inflight.json");
            let original = inflight_read(&path);
            if case != "empty-before" { queue_alert_condition(&uid, &snap.op_id, true, 64, original[&uid].clone()); }
            let mut damaged = original.clone();
            match case {
                "empty-after" | "empty-before" => damaged.insert(uid.clone(), json!({})),
                "missing-id" => { let marker = damaged.get_mut(&uid).unwrap(); marker.as_object_mut().unwrap().remove("op_id"); marker["alert_loading"] = json!(true); marker["alert_deadline"] = json!(1.0); None },
                "invalid-id" => { damaged.get_mut(&uid).unwrap()["op_id"] = json!("not-a-uuid"); None },
                "missing-time" => { let fields = damaged.get_mut(&uid).unwrap().as_object_mut().unwrap(); fields.remove("at"); fields.remove("rotation_started"); None },
                "invalid-time" => { let marker = damaged.get_mut(&uid).unwrap(); marker["at"] = json!(-1); marker["rotation_started"] = json!(-1); None },
                "missing-entry" => { damaged.get_mut(&uid).unwrap().as_object_mut().unwrap().remove("entry"); None },
                _ => unreachable!(),
            };
            std::fs::write(&path, Value::Object(damaged).to_string()).unwrap();
            if case == "missing-id" { FAIL_ALERT_MARKER_WRITE.store(true, Ordering::SeqCst); }
            let root = daemon.messaging_root.clone();
            let state = Arc::new(Mutex::new(daemon));
            if case == "empty-before" { alert_rotation(&state, &uid, &snap, true, 64); }
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                crate::rotation_wake::forced_pass(&state);
                let owner = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len();
                let manager = crate::notifications::snapshot_strict(&root, "manager").map(|v| v.0.len()).unwrap_or(0);
                if owner == 2 && manager == 2 { break; }
                assert!(Instant::now() < deadline, "{case}: both recipients must receive cap and scan");
                std::thread::sleep(Duration::from_millis(20));
            }
            if case == "missing-id" {
                assert!(!pending_alerts().lock().unwrap().contains_key(&(uid.clone(), String::new())), "damaged deadlines must not create an identity-less condition");
                FAIL_ALERT_MARKER_WRITE.store(false, Ordering::SeqCst);
            }
            std::fs::write(&path, Value::Object(original).to_string()).unwrap();
            inflight_remove(&state.lock().unwrap(), &uid, &snap.op_id);
            if let Some(mut session) = state.lock().unwrap().sessions.remove(&uid) { let _ = session.kill(); }
            test_set_running(&uid, false);
        }
    }

    #[test]
    fn valid_replacement_still_suppresses_an_old_pending_alert() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-r9-replacement";
        let old = dir.path().join("old.jsonl");
        let mut daemon = DaemonState::new();
        daemon.messaging_root = dir.path().join("messaging");
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut session = idle_session(uid, 0);
        session.managed_by_uid = Some("manager".into());
        daemon.sessions.insert(uid.into(), session);
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old".into(), from_bytes:0 };
        test_set_rotating(uid, "old", "reconciling");
        inflight_put(&daemon, uid, &snap).unwrap();
        let path = dir.path().join("rotations-inflight.json");
        let mut marker = inflight_read(&path);
        queue_alert_condition(uid, &snap.op_id, true, 64, marker[uid].clone());
        let new_id = uuid::Uuid::new_v4().to_string();
        marker.get_mut(uid).unwrap()["op_id"] = json!(new_id);
        std::fs::write(&path, Value::Object(marker).to_string()).unwrap();
        let root = daemon.messaging_root.clone();
        let state = Arc::new(Mutex::new(daemon));
        crate::rotation_wake::forced_pass(&state);
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        assert!(crate::notifications::snapshot_strict(&root, "manager").map(|v| v.0.is_empty()).unwrap_or(true));
        assert!(current_alert_marker(&state.lock().unwrap(), uid, &snap.op_id, status(uid).unwrap()["started_at"].as_f64().unwrap()).unwrap().is_none());
        // A replacement is also authoritative when it appears before the cap.
        pending_alerts().lock().unwrap().remove(&(uid.into(), snap.op_id.clone()));
        alert_rotation(&state, uid, &snap, true, 64);
        assert!(!pending_alert_for_test(uid));
        inflight_remove(&state.lock().unwrap(), uid, &new_id);
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    #[test]
    fn rotation_alert_retains_saved_manager_after_fork_exit() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-alert-exited";
        let old = dir.path().join("old.jsonl");
        let fork = dir.path().join("fork.jsonl");
        let mut daemon = DaemonState::new();
        daemon.messaging_root = dir.path().join("messaging");
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old".into(), from_bytes:0 };
        inflight_put(&daemon, uid, &snap).unwrap();
        persist_fork_before_launch(&daemon, uid, &snap, &fork, None).unwrap();
        let path = dir.path().join("rotations-inflight.json");
        let mut marker = inflight_read(&path);
        marker.get_mut(uid).unwrap()["alert_manager"] = json!("manager");
        std::fs::write(&path, Value::Object(marker).to_string()).unwrap();
        let root = daemon.messaging_root.clone();
        let state = Arc::new(Mutex::new(daemon));
        alert_rotation(&state, uid, &snap, true, 64);
        retry_pending_alerts(&state);
        crate::rotation_wake::forced_pass(&state);
        let deadline = Instant::now() + Duration::from_secs(3);
        while crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len() < 2 && Instant::now() < deadline {
            crate::rotation_wake::forced_pass(&state);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 2);
        inflight_remove(&state.lock().unwrap(), uid, &snap.op_id);
    }

    #[test]
    fn message_scan_advances_once_and_bounds_partial_records() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fork.jsonl");
        let metadata = "{\"type\":\"file-history-snapshot\",\"messageId\":\"m\"}\n";
        std::fs::write(&path, metadata.repeat(110_000)).unwrap();
        let mut scan = MessageScan::new(0);
        assert!(matches!(scan.poll(&path), ScanResult::Pending { eof: false, .. }));
        let first = scan.offset;
        assert_eq!(first, 4 * 1024 * 1024);
        assert!(matches!(scan.poll(&path), ScanResult::Pending { eof: true, partial: false }));
        let end = scan.offset;
        assert!(end > first);
        assert!(matches!(scan.poll(&path), ScanResult::Pending { eof: true, .. }));
        assert_eq!(scan.offset, end, "idle polls must not reread the prefix");
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        write!(file, "{{\"type\":\"user\",\"parentUuid\":null}}").unwrap();
        assert!(matches!(scan.poll(&path), ScanResult::Pending { eof: true, partial: true }));
        writeln!(file).unwrap();
        assert!(matches!(scan.poll(&path), ScanResult::Found(_)));
        let mut limited = MessageScan::new(0);
        limited.max_bytes = 64;
        assert!(matches!(limited.poll(&path), ScanResult::Limit(_)));
        let mut oversized = MessageScan::new(0);
        oversized.max_line = 8;
        assert!(matches!(oversized.poll(&path), ScanResult::Limit(_)));
        let mut removed = MessageScan::new(0);
        assert!(matches!(removed.poll(&path), ScanResult::Pending { .. }));
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(removed.poll(&path), ScanResult::Limit(_)));
    }

    #[test]
    fn restamp_fence_never_opens_the_transcript() {
        use std::os::unix::ffi::OsStrExt;
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b910079c-b751-4ebd-966c-0c87754dd251.jsonl");
        let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        assert!(matches!(MessageScan::new(0).poll(&path), ScanResult::Limit(_)), "non-regular files must not block the reconciler");
        let uid = "ts-restamp-no-io";
        test_set_rotating(uid, "old-id", "reconciling");
        update(uid, |r| { r.to_id = Some("b910079c-b751-4ebd-966c-0c87754dd251".into()); r.protect_unwritten = true; });
        let (tx, rx) = std::sync::mpsc::channel();
        let reported = path.to_string_lossy().into_owned();
        let worker = std::thread::spawn(move || { let _ = tx.send(refuses_restamp(uid, &reported)); });
        let result = rx.recv_timeout(Duration::from_millis(500));
        if result.is_err() {
            let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_WRONLY | libc::O_NONBLOCK) };
            if fd >= 0 { unsafe { libc::close(fd); } }
        }
        assert_eq!(result.unwrap(), true, "restamp must consult only cached rotation state");
        worker.join().unwrap();
        test_set_running(uid, false);
    }

    #[test]
    fn scan_limit_keeps_fence_and_alerts_owner_and_manager() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-scan-limit";
        let old = dir.path().join("old-id.jsonl");
        let fork = dir.path().join("new-id.jsonl");
        std::fs::write(&fork, format!("{{\"type\":\"custom-title\",\"text\":\"{}\"}}\n", "x".repeat(100))).unwrap();
        let mut daemon = DaemonState::new();
        daemon.messaging_root = dir.path().join("messaging");
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut session = idle_session(uid, 0);
        session.managed_by_uid = Some("manager".into());
        session.transcript_path = Some(fork.to_string_lossy().into_owned());
        let pid = session.pid;
        daemon.sessions.insert(uid.into(), session);
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_id":"old-id","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old-id".into(), from_bytes:0 };
        inflight_put(&daemon, uid, &snap).unwrap();
        persist_fork_before_launch(&daemon, uid, &snap, &fork, None).unwrap();
        let root = daemon.messaging_root.clone();
        crate::rotation_wake::begin(&root, uid, "old-id", now(), Some("manager".into()), pid - 1, None).unwrap();
        crate::rotation_wake::activate(&root, uid).unwrap();
        let state = Arc::new(Mutex::new(daemon));
        test_set_rotating(uid, "old-id", "verifying");
        alert_rotation(&state, uid, &snap, false, MESSAGE_SCAN_BYTES);
        leave_unconfirmed_with_limit(&state, uid, &snap, &[fork.clone()], "test", 64);
        let deadline = Instant::now() + Duration::from_secs(3);
        while status(uid).is_none_or(|r| !r["outcome"].as_str().is_some_and(|s| s.contains("scan stopped"))) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        assert!(in_progress(uid));
        assert!(inflight_uids(&state.lock().unwrap()).contains(uid));
        let deadline = Instant::now() + Duration::from_secs(3);
        while !crate::notifications::snapshot_strict(&root, "manager").unwrap().0.iter().any(|e| e["text"].as_str().is_some_and(|t| t.contains("scan stopped"))) && Instant::now() < deadline {
            crate::rotation_wake::forced_pass(&state);
            std::thread::sleep(Duration::from_millis(20));
        }
        let manager_events = crate::notifications::snapshot_strict(&root, "manager").unwrap().0;
        assert_eq!(manager_events.len(), 2, "cap and scan use distinct IDs");
        assert!(manager_events.iter().any(|e| e["text"].as_str().unwrap().contains("scan stopped")));
        assert!(manager_events.iter().any(|e| e["text"].as_str().is_some_and(|s| s.contains("byte limit 64"))));
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        assert_eq!(alerts.len(), 2);
        assert!(alerts.values().any(|a| a.message.contains("scan stopped")));
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    #[test]
    fn fork_identity_is_durable_before_launch_and_failure_fences_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-pin-before-launch";
        let old = dir.path().join("old.jsonl");
        let fork = dir.path().join("new.jsonl");
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old".into(), from_bytes:0 };
        let mut daemon = DaemonState::new();
        std::fs::write(dir.path().join("blocked"), "not a directory").unwrap();
        daemon.daemon_sessions_path = Some(dir.path().join("blocked").join("sessions.json"));
        let state = Arc::new(Mutex::new(daemon));
        let called = std::cell::Cell::new(false);
        let result = launch_with_persisted_fork(&state, uid, &snap, &fork, None, || { called.set(true); Ok(json!({})) });
        assert!(result.is_err());
        assert!(!called.get(), "an unpersisted fork must never launch");
        state.lock().unwrap().daemon_sessions_path = Some(dir.path().join("sessions.json"));
        inflight_put(&state.lock().unwrap(), uid, &snap).unwrap();
        launch_with_persisted_fork(&state, uid, &snap, &fork, None, || {
            let marker = inflight_read(&dir.path().join("rotations-inflight.json"));
            assert_eq!(marker[uid]["fork_path"], json!(fork));
            Ok(json!({"launched":true}))
        }).unwrap();
    }

    #[test]
    fn a_live_unconfirmed_fork_is_completed_after_a_restart() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old-id.jsonl");
        let fork = dir.path().join("new-id.jsonl");
        std::fs::write(&old, "{\"type\":\"user\",\"parentUuid\":null}\n").unwrap();
        std::fs::write(&fork, "{\"type\":\"user\",\"parentUuid\":null}\n").unwrap();
        let mut state = DaemonState::new();
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut sp = crate::session::SpawnParams::new("ts-recover-0", "r", "/bin/sleep");
        sp.args = vec!["30".into()];
        sp.session_type = "claude-code".into();
        let mut sess = crate::session::DaemonSession::spawn(sp).unwrap();
        sess.transcript_path = Some(fork.to_string_lossy().into_owned());
        state.sessions.insert("ts-recover-0".into(), sess);
        let entry: crate::manifest::ManifestEntry = serde_json::from_value(json!({
            "uid": "ts-recover-0", "label": "r", "session_type": "claude-code",
            "transcript_id": "old-id", "transcript_path": old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id: "ws".into(), worktree: dir.path().into(),
                              from_path: old.clone(), from_id: "old-id".into(), from_bytes: 0 };
        inflight_put(&state, "ts-recover-0", &snap).unwrap();
        let marker_path = dir.path().join("rotations-inflight.json");
        let mut legacy = inflight_read(&marker_path);
        legacy.get_mut("ts-recover-0").unwrap().as_object_mut().unwrap().remove("op_id");
        std::fs::write(&marker_path, Value::Object(legacy).to_string()).unwrap();
        let state = Arc::new(Mutex::new(state));
        assert_eq!(recover_inflight(&state), 0, "nothing resumed: the fork is live");
        let deadline = Instant::now() + Duration::from_secs(10);
        while (status("ts-recover-0").is_none_or(|r| r["finished_at"].is_null()) || inflight_uids(&state.lock().unwrap()).contains("ts-recover-0")) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let r = status("ts-recover-0").expect("recorded");
        assert_eq!(r["phase"], "done", "{r}");
        let archive = std::fs::read_to_string(dir.path().join("daemon-resume-identities.json")).unwrap();
        assert!(archive.contains("\"old-id\": \"new-id\""), "{archive}");
        assert!(!dir.path().join("rotations-inflight.json").exists(), "the marker is cleared once done");
        for s in state.lock().unwrap().sessions.values_mut() {
            let _ = s.kill();
        }
    }

    #[test]
    fn failed_legacy_upgrade_still_fences_all_live_forks_and_retries() {
        use std::os::unix::fs::PermissionsExt;
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        daemon.messaging_root = dir.path().join("messaging");
        let mut forks = Vec::new();
        for (uid, pin) in [("ts-upgrade-a", "b910079c-b751-4ebd-966c-0c87754dd251"), ("ts-upgrade-b", "b910079c-b751-4ebd-966c-0c87754dd252")] {
            let old = dir.path().join(format!("{uid}-old.jsonl"));
            let fork = dir.path().join(format!("{pin}.jsonl"));
            std::fs::write(&fork, "{\"type\":\"file-history-snapshot\",\"messageId\":\"m\"}\n").unwrap();
            let mut sp = crate::session::SpawnParams::new(uid, uid, "/bin/sh");
            sp.args = vec!["-c".into(), "sleep 30; :".into(), "--fork-session".into(), "--session-id".into(), pin.into()];
            sp.session_type = "claude-code".into();
            let mut session = crate::session::DaemonSession::spawn(sp).unwrap();
            session.transcript_path = Some(old.to_string_lossy().into_owned());
            let deadline = Instant::now() + Duration::from_secs(3);
            while !process_has_fork_pin(session.pid, pin) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(10)); }
            assert!(process_has_fork_pin(session.pid, pin));
            daemon.sessions.insert(uid.into(), session);
            let entry = serde_json::from_value(json!({"uid":uid,"label":uid,"session_type":"claude-code","transcript_id":format!("{uid}-old"),"transcript_path":old})).unwrap();
            let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:format!("{uid}-old"), from_bytes:0 };
            inflight_put(&daemon, uid, &snap).unwrap();
            persist_fork_before_launch(&daemon, uid, &snap, &fork, None).unwrap();
            forks.push((uid, fork));
        }
        let path = dir.path().join("rotations-inflight.json");
        let mut legacy = inflight_read(&path);
        for marker in legacy.values_mut() { marker.as_object_mut().unwrap().remove("op_id"); }
        std::fs::write(&path, Value::Object(legacy).to_string()).unwrap();
        let state = Arc::new(Mutex::new(daemon));
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        recover_inflight(&state);
        for (uid, fork) in &forks {
            assert!(in_progress(uid), "{uid} must be fenced despite a failed migration");
            assert!(refuses_restamp(uid, fork.to_str().unwrap()));
            let deadline = Instant::now() + Duration::from_secs(5);
            while status(uid).is_none_or(|r| r["phase"] != "loading") && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
            assert_eq!(status(uid).unwrap()["phase"], "loading");
        }
        assert!(inflight_read(&path).values().all(|m| m["op_id"].is_null()));
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        retry_pending_alerts(&state);
        let upgraded = inflight_read(&path);
        for (uid, _) in &forks { assert!(upgraded[*uid]["op_id"].as_str().is_some_and(|s| !s.is_empty())); }
        for (uid, fork) in &forks {
            use std::io::Write;
            writeln!(std::fs::OpenOptions::new().append(true).open(fork).unwrap(), "{{\"type\":\"user\",\"parentUuid\":null}}").unwrap();
            let deadline = Instant::now() + Duration::from_secs(8);
            while in_progress(uid) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
            if let Some(mut session) = state.lock().unwrap().sessions.remove(*uid) { let _ = session.kill(); }
            test_set_running(uid, false);
        }
    }

    #[test]
    fn legacy_upgrade_retry_does_not_replace_a_new_operation() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-upgrade-superseded";
        let path = dir.path().join("rotations-inflight.json");
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let original = json!({"at":123.0,"from_id":"old"});
        legacy_upgrades().lock().unwrap().insert((uid.into(), "old-operation".into()), original);
        let replacement = json!({"op_id":"new-operation","at":124.0,"from_id":"new"});
        std::fs::write(&path, json!({(uid):replacement}).to_string()).unwrap();
        retry_legacy_upgrades(&daemon);
        assert_eq!(inflight_read(&path)[uid]["op_id"], "new-operation");
        assert!(!legacy_upgrades().lock().unwrap().contains_key(&(uid.into(), "old-operation".into())));
    }

    #[test]
    fn legacy_pending_alert_moves_to_recovered_identity() {
        let _serial = test_registry_lock();
        let uid = "ts-legacy-pending-rekey";
        queue_alert_condition(uid, "", true, 64, json!({"rotation_started":123.0}));
        rekey_legacy_pending(uid, "recovered");
        let mut pending = pending_alerts().lock().unwrap();
        assert!(!pending.contains_key(&(uid.into(), String::new())));
        let condition = pending.remove(&(uid.into(), "recovered".into())).unwrap();
        assert!(condition.scan);
        assert_eq!(condition.marker["op_id"], "recovered");
    }

    #[test]
    fn recovery_uses_pinned_process_even_when_live_binding_is_original() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-recover-pinned";
        let pin = "b910079c-b751-4ebd-966c-0c87754dd251";
        let old = dir.path().join("old-id.jsonl");
        let fork = dir.path().join(format!("{pin}.jsonl"));
        std::fs::write(&old, "{\"type\":\"user\",\"parentUuid\":null}\n").unwrap();
        std::fs::write(&fork, "{\"type\":\"file-history-snapshot\",\"messageId\":\"m\"}\n").unwrap();
        let mut state = DaemonState::new();
        state.messaging_root = dir.path().join("messaging");
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut sp = crate::session::SpawnParams::new(uid, "r", "/bin/sh");
        sp.args = vec!["-c".into(), "sleep 30; :".into(), "--fork-session".into(), "--session-id".into(), pin.into()];
        sp.session_type = "claude-code".into();
        let mut session = crate::session::DaemonSession::spawn(sp).unwrap();
        session.transcript_path = Some(old.to_string_lossy().into_owned());
        *session.last_operator_input_at.lock().unwrap() = Some(Instant::now());
        let deadline = Instant::now() + Duration::from_secs(3);
        while !process_has_fork_pin(session.pid, pin) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(10)); }
        assert!(process_has_fork_pin(session.pid, pin));
        state.sessions.insert(uid.into(), session);
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code", "transcript_id":"old-id", "transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old-id".into(), from_bytes:0 };
        inflight_put(&state, uid, &snap).unwrap();
        persist_fork_before_launch(&state, uid, &snap, &fork, None).unwrap();
        let state = Arc::new(Mutex::new(state));
        recover_inflight(&state);
        let deadline = Instant::now() + Duration::from_secs(5);
        while status(uid).is_none_or(|r| r["phase"] != "loading") && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        assert!(in_progress(uid), "an unconfirmed surviving fork must remain fenced");
        assert!(refuses_restamp(uid, fork.to_str().unwrap()), "metadata is not a verified turn");
        assert!(inflight_uids(&state.lock().unwrap()).contains(uid));
        use std::io::Write;
        writeln!(std::fs::OpenOptions::new().append(true).open(&fork).unwrap(), "{{\"type\":\"user\",\"parentUuid\":null}}").unwrap();
        let deadline = Instant::now() + Duration::from_secs(8);
        while (status(uid).is_none_or(|r| r["phase"] != "done") || inflight_uids(&state.lock().unwrap()).contains(uid)) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        assert_eq!(status(uid).unwrap()["phase"], "done");
        assert!(!inflight_uids(&state.lock().unwrap()).contains(uid));
        assert_eq!(state.lock().unwrap().sessions[uid].transcript_path.as_deref(), fork.to_str());
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    #[test]
    fn recovery_clears_stale_marker_for_a_verified_source_resume() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-stale-fallback";
        let old = dir.path().join("old-id.jsonl");
        let fork = dir.path().join("b910079c-b751-4ebd-966c-0c87754dd251.jsonl");
        let mut daemon = DaemonState::new();
        daemon.messaging_root = dir.path().join("messaging");
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut sp = crate::session::SpawnParams::new(uid, "r", "/bin/sh");
        sp.args = vec!["-c".into(), "sleep 30; :".into(), "--resume".into(), "old-id".into()];
        sp.session_type = "claude-code".into();
        let mut session = crate::session::DaemonSession::spawn(sp).unwrap();
        session.transcript_path = Some(old.to_string_lossy().into_owned());
        let deadline = Instant::now() + Duration::from_secs(3);
        while !process_is_source_resume(session.pid, "old-id", "b910079c-b751-4ebd-966c-0c87754dd251") && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(10)); }
        assert!(process_is_source_resume(session.pid, "old-id", "b910079c-b751-4ebd-966c-0c87754dd251"));
        let pid = session.pid;
        daemon.sessions.insert(uid.into(), session);
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_id":"old-id","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old-id".into(), from_bytes:0 };
        inflight_put(&daemon, uid, &snap).unwrap();
        persist_fork_before_launch(&daemon, uid, &snap, &fork, None).unwrap();
        let state = Arc::new(Mutex::new(daemon));
        test_set_rotating(uid, "old-id", "reconciling");
        update(uid, |r| r.to_id = crate::session::transcript_id_from_path(&fork.to_string_lossy()));
        recover_inflight(&state);
        assert!(!inflight_uids(&state.lock().unwrap()).contains(uid));
        assert!(!in_progress(uid));
        assert_eq!(state.lock().unwrap().sessions[uid].pid, pid);
        std::fs::remove_file(dir.path().join("daemon-sessions.json")).unwrap();
        std::fs::create_dir(dir.path().join("daemon-sessions.json")).unwrap();
        inflight_put(&state.lock().unwrap(), uid, &snap).unwrap();
        persist_fork_before_launch(&state.lock().unwrap(), uid, &snap, &fork, None).unwrap();
        test_set_rotating(uid, "old-id", "reconciling");
        update(uid, |r| r.to_id = crate::session::transcript_id_from_path(&fork.to_string_lossy()));
        recover_inflight(&state);
        assert!(inflight_uids(&state.lock().unwrap()).contains(uid), "failed durable binding keeps the marker");
        assert!(in_progress(uid), "failed durable binding remains fenced");
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    #[test]
    fn failed_fork_resume_retains_marker_and_restart_fence() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-recovery-failed-resume";
        let old = dir.path().join("old-id.jsonl");
        let fork = dir.path().join("new-id.jsonl");
        std::fs::write(&fork, "{\"type\":\"user\",\"parentUuid\":null}\n").unwrap();
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_id":"old-id","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"missing-workspace".into(), worktree:dir.path().join("missing-worktree"), from_path:old, from_id:"old-id".into(), from_bytes:0 };
        let mut daemon = DaemonState::new();
        daemon.messaging_root = dir.path().join("messaging");
        daemon.daemon_sessions_path = Some(dir.path().join("sessions.json"));
        inflight_put(&daemon, uid, &snap).unwrap();
        persist_fork_before_launch(&daemon, uid, &snap, &fork, None).unwrap();
        let state = Arc::new(Mutex::new(daemon));
        test_set_rotating(uid, "old-id", "verifying");
        keep_fork(&state, uid, &snap, &fork, "test");
        assert!(in_progress(uid), "failed resume must keep restart fenced");
        assert!(inflight_uids(&state.lock().unwrap()).contains(uid), "fork identity must survive failure");
        assert!(status(uid).unwrap()["outcome"].as_str().unwrap().contains("failed"));
        test_set_running(uid, false);
    }

    #[test]
    fn failed_binding_persistence_keeps_recovery_marker_and_fence() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-recovery-bind-failed";
        let old = dir.path().join("old-id.jsonl");
        let fork = dir.path().join("new-id.jsonl");
        std::fs::write(&fork, "{\"type\":\"user\",\"parentUuid\":null}\n").unwrap();
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_id":"old-id","transcript_path":old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old-id".into(), from_bytes:0 };
        let mut daemon = DaemonState::new();
        daemon.messaging_root = dir.path().join("messaging");
        daemon.daemon_sessions_path = Some(dir.path().join("sessions.json"));
        std::fs::create_dir(dir.path().join("sessions.json")).unwrap();
        let mut session = idle_session(uid, 0);
        session.transcript_path = Some(snap.from_path.to_string_lossy().into_owned());
        daemon.sessions.insert(uid.into(), session);
        inflight_put(&daemon, uid, &snap).unwrap();
        persist_fork_before_launch(&daemon, uid, &snap, &fork, None).unwrap();
        let state = Arc::new(Mutex::new(daemon));
        test_set_rotating(uid, "old-id", "verifying");
        keep_fork(&state, uid, &snap, &fork, "test");
        assert!(in_progress(uid), "failed durable binding remains fenced");
        assert!(inflight_uids(&state.lock().unwrap()).contains(uid));
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    /// An idle claude-code session (a sleeping process) with a transcript.
    fn idle_session(uid: &str, idle_secs: u64) -> crate::session::DaemonSession {
        let mut sp = crate::session::SpawnParams::new(uid, "r", "/bin/sleep");
        sp.args = vec!["30".into()];
        sp.session_type = "claude-code".into();
        let mut s = crate::session::DaemonSession::spawn(sp).unwrap();
        s.transcript_path = Some("/tmp/never-read.jsonl".into());
        let ago = |secs: u64| Instant::now().checked_sub(Duration::from_secs(secs));
        *s.last_input_at.lock().unwrap() = ago(idle_secs + 100);
        *s.last_activity_at.lock().unwrap() = ago(idle_secs);
        *s.last_turn_end_at.lock().unwrap() = ago(idle_secs);
        s
    }

    /// #24 (urgent): at a turn end, queued wakes and stale receipts do not
    /// block (they are held for the new process); a wake being submitted
    /// right now does. An exited background job does not count.
    #[test]
    fn turn_end_checks_ignore_queued_wakes_and_exited_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = DaemonState::new();
        st.messaging_root = dir.path().to_path_buf();
        st.sessions.insert("ts-te-0".into(), idle_session("ts-te-0", 3));
        let at_end = Checks { idle: Duration::ZERO, owner_quiet: Duration::ZERO, draft: false, at_turn_end: true, crons_block: false };
        let polled = Checks { idle: Duration::ZERO, owner_quiet: Duration::ZERO, draft: false, at_turn_end: false, crons_block: false };
        let engines = ["claude-code"];
        assert_eq!(boundary_checked(&st, "ts-te-0", &engines, at_end), Ok(()));
        crate::notifications::publish(dir.path(), "ts-te-0", "chat-1", "chat", "[m1] hi", "[m1]").unwrap();
        assert!(boundary_checked(&st, "ts-te-0", &engines, polled).unwrap_err().contains("not yet delivered"));
        assert_eq!(boundary_checked(&st, "ts-te-0", &engines, at_end), Ok(()), "queued: held, not blocking");
        // A stale receipt (submitted long ago, never observed) does not block.
        let file = crate::notifications::directory(dir.path(), "ts-te-0");
        let set_status = |status: &str, updated_at: f64| {
            for e in std::fs::read_dir(&file).unwrap().flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "json") && !p.ends_with("transport.json") {
                    let mut v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
                    v["status"] = json!(status);
                    v["updated_at"] = json!(updated_at);
                    std::fs::write(&p, v.to_string()).unwrap();
                }
            }
        };
        set_status("uncertain", now() - 3600.0);
        assert_eq!(boundary_checked(&st, "ts-te-0", &engines, at_end), Ok(()));
        assert_eq!(boundary_checked(&st, "ts-te-0", &engines, polled), Ok(()), "a stale receipt never blocks");
        set_status("submitted", now());
        assert!(boundary_checked(&st, "ts-te-0", &engines, at_end).unwrap_err().contains("being delivered"));
        // Accepted by the old process minutes ago and still not seen in its
        // transcript: a kill could lose it, so it still blocks.
        set_status("uncertain", now() - 120.0);
        assert!(boundary_checked(&st, "ts-te-0", &engines, at_end).unwrap_err().contains("being delivered"));
        set_status("observed", now());
        // A job whose process is gone has exited; a live one still blocks.
        let job = |pid: u32| crate::agent_state::Job {
            id: "bd3axlkpv".into(), kind: crate::agent_state::JobKind::Shell, label: "b".into(), pid: Some(pid), cpu: None, first_seen_at: 1.0, wakes_agent: true,
        };
        st.sessions["ts-te-0"].agent_state.lock().unwrap().inputs.background.jobs.push(job(u32::MAX - 7));
        assert_eq!(boundary_checked(&st, "ts-te-0", &engines, at_end), Ok(()), "exited job ignored");
        st.sessions["ts-te-0"].agent_state.lock().unwrap().inputs.background.jobs.push(job(std::process::id()));
        assert!(boundary_checked(&st, "ts-te-0", &engines, at_end).unwrap_err().contains("background job"));
        for s in st.sessions.values_mut() {
            let _ = s.kill();
        }
    }

    /// #24 (11:47Z SEJD): a wake recorded in the fork before the
    /// after-notice still proves the fork took.
    #[test]
    fn a_fork_that_recorded_any_turn_counts() {
        let dir = tempfile::tempdir().unwrap();
        let claude = dir.path().join("c.jsonl");
        std::fs::write(&claude, "{\"type\":\"user\",\"parentUuid\":null,\"message\":{\"content\":\"chat wake\"}}\n").unwrap();
        assert!(fork_took(&claude, "[cm-rotation abc]", true, 0), "a Claude fork's file means a turn was recorded");
        let codex = dir.path().join("x.jsonl");
        std::fs::write(&codex, "{\"type\":\"response_item\",\"payload\":{\"role\":\"user\"}}\n").unwrap();
        let copied = std::fs::metadata(&codex).unwrap().len();
        assert!(!fork_took(&codex, "[cm-rotation abc]", false, copied), "copied history alone is not a new turn");
        use std::io::Write;
        writeln!(std::fs::OpenOptions::new().append(true).open(&codex).unwrap(),
                 "{{\"type\":\"response_item\",\"payload\":{{\"role\":\"user\",\"content\":\"chat wake\"}}}}").unwrap();
        assert!(fork_took(&codex, "[cm-rotation abc]", false, copied));
    }

    /// A rotation whose fork is still over the threshold is not repeated.
    #[test]
    fn a_rotation_that_did_not_shrink_is_not_repeated() {
        let _serial = test_registry_lock();
        let mut r = test_rotation_record("old-x");
        r.phase = "done";
        r.to_id = Some("new-x".into());
        r.to_bytes = Some(500_000);
        r.finished_at = Some(now());
        registry().lock().unwrap().insert("ts-shrink-0".into(), r);
        assert!(rotation_did_not_shrink("ts-shrink-0", Path::new("/p/new-x.jsonl"), 300_000));
        assert!(!rotation_did_not_shrink("ts-shrink-0", Path::new("/p/later-y.jsonl"), 300_000), "a newer transcript may rotate");
        assert!(!rotation_did_not_shrink("ts-shrink-0", Path::new("/p/new-x.jsonl"), 800_000), "it did get under");
        registry().lock().unwrap().remove("ts-shrink-0");
    }

    /// #24 review: each feature lifts only its own hold, a running
    /// rotation's or handoff's hold is never replaced by a due one, and a due
    /// episode's hold is capped.
    #[test]
    fn holds_are_owned_and_a_due_hold_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = DaemonState::new();
        st.messaging_root = dir.path().to_path_buf();
        let held = || crate::notifications::held(dir.path(), "ts-own-0", now());
        assert!(hold(&st, "ts-own-0", HoldOwner::Handoff) && held());
        assert!(hold(&st, "ts-own-0", HoldOwner::Due), "already held (by the handoff)");
        assert_eq!(hold_owner("ts-own-0"), Some(HoldOwner::Handoff), "a due hold never replaces it");
        unhold("ts-own-0", HoldOwner::Due);
        unhold("ts-own-0", HoldOwner::Rotation);
        assert!(held(), "only the handoff lifts its hold");
        unhold("ts-own-0", HoldOwner::Handoff);
        assert!(!held() && hold_owner("ts-own-0").is_none());
        // A due hold, upgraded by the rotation that starts, lifted by it.
        assert!(hold(&st, "ts-own-0", HoldOwner::Due));
        assert!(hold(&st, "ts-own-0", HoldOwner::Rotation));
        unhold("ts-own-0", HoldOwner::Due);
        assert!(held(), "a turn-end attempt never lifts a running rotation's hold");
        unhold("ts-own-0", HoldOwner::Rotation);
        assert!(!held());
        // A due episode that has held 10 minutes is not renewed.
        holds().lock().unwrap().insert("ts-own-0".into(), Hold {
            root: dir.path().to_path_buf(), owner: HoldOwner::Due, episode_start: now() - DUE_HOLD_CAP_SECS - 1.0, due_arm: None, due_policy: true,
        });
        assert!(!hold(&st, "ts-own-0", HoldOwner::Due), "spent: wakes flow");
        assert!(!held());
        unhold("ts-own-0", HoldOwner::Due);
        assert_eq!(hold_owner("ts-own-0"), Some(HoldOwner::Due), "the spent episode is remembered");
        // A fresh due hold expires within the cap, not 30 minutes.
        holds().lock().unwrap().remove("ts-own-0");
        assert!(hold(&st, "ts-own-0", HoldOwner::Due));
        assert!(!crate::notifications::held(dir.path(), "ts-own-0", now() + DUE_HOLD_CAP_SECS + 1.0));
        let first = holds().lock().unwrap().get("ts-own-0").unwrap().episode_start;
        unhold("ts-own-0", HoldOwner::Due);
        assert!(!held(), "early refusal releases wakes");
        assert!(hold(&st, "ts-own-0", HoldOwner::Due));
        assert_eq!(holds().lock().unwrap().get("ts-own-0").unwrap().episode_start, first, "retry must not reset the episode");
        // An exit ends the episode.
        on_session_exit("ts-own-0");
        assert!(!held() && hold_owner("ts-own-0").is_none());
        // After a restart nothing in memory owns a leftover hold: it is lifted.
        crate::notifications::set_hold(dir.path(), "ts-own-1", now() + 600.0).unwrap();
        let _ = messaging_root().set(dir.path().to_path_buf());
        if messaging_root().get() == Some(&dir.path().to_path_buf()) {
            unhold("ts-own-1", HoldOwner::Rotation);
            assert!(!crate::notifications::held(dir.path(), "ts-own-1", now()));
        }
        crate::notifications::set_hold(dir.path(), "ts-own-2", now() + 600.0).unwrap();
        assert!(crate::notifications::clear_all_holds(dir.path()) >= 1, "brain start clears leftovers");
        assert!(!crate::notifications::held(dir.path(), "ts-own-2", now()));
        assert!(!crate::notifications::held(dir.path(), "ts-own-1", now()));
    }

    #[test]
    fn cancellation_removes_only_the_arm_and_due_hold() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = DaemonState::new();
        st.messaging_root = dir.path().to_path_buf();
        let state = Arc::new(Mutex::new(st));
        let uid = "ts-cancel-test";
        arm_insert(uid, Arm { reason: "test".into(), origin: Origin::Operator, armed_at: 12.0, requested_by: None });
        assert!(hold_for_arm(&state.lock().unwrap(), uid, HoldOwner::Due, Some(12.0)));
        let result = cancel(&state, uid).unwrap();
        assert_eq!(result["cancelled"], true);
        assert!(!armed(uid));
        assert!(!crate::notifications::held(dir.path(), uid, now()));
        assert_eq!(cancel(&state, uid).unwrap()["cancelled"], false);
        assert!(hold(&state.lock().unwrap(), uid, HoldOwner::Handoff));
        cancel(&state, uid).unwrap();
        assert!(crate::notifications::held(dir.path(), uid, now()), "unrelated hold survives");
        unhold(uid, HoldOwner::Handoff);
        let checks = Checks { idle: Duration::ZERO, owner_quiet: Duration::ZERO, draft: false, at_turn_end: true, crons_block: false };
        let error = start_with_arm(&state, uid, "test", Origin::Operator, checks, Some(12.0)).unwrap_err();
        assert!(error.1.contains("cancelled or replaced"), "a stale retry cannot start");
    }

    #[test]
    fn cancellation_preserves_a_policy_due_hold_without_an_arm() {
        let dir = tempfile::tempdir().unwrap();
        let mut st = DaemonState::new();
        st.messaging_root = dir.path().to_path_buf();
        let state = Arc::new(Mutex::new(st));
        let uid = "ts-cancel-policy-hold";
        assert!(hold(&state.lock().unwrap(), uid, HoldOwner::Due));
        assert_eq!(cancel(&state, uid).unwrap()["due_hold_removed"], false);
        assert!(crate::notifications::held(dir.path(), uid, now()));
        // A later arm does not acquire an already policy-owned hold.
        arm_insert(uid, Arm { reason: "test".into(), origin: Origin::Operator, armed_at: 13.0, requested_by: None });
        assert!(hold_for_arm(&state.lock().unwrap(), uid, HoldOwner::Due, Some(13.0)));
        assert_eq!(cancel(&state, uid).unwrap()["due_hold_removed"], false);
        assert!(crate::notifications::held(dir.path(), uid, now()));
        forget_due_hold(uid);
        arm_insert(uid, Arm { reason: "test".into(), origin: Origin::Operator, armed_at: 14.0, requested_by: None });
        assert!(hold_for_arm(&state.lock().unwrap(), uid, HoldOwner::Due, Some(14.0)));
        assert!(hold(&state.lock().unwrap(), uid, HoldOwner::Due));
        assert_eq!(cancel(&state, uid).unwrap()["due_hold_removed"], false);
        assert!(crate::notifications::held(dir.path(), uid, now()), "a later policy demand owns the hold too");
        forget_due_hold(uid);
    }

    /// A forced request while a rotation of that session runs is refused,
    /// not armed as a second rotation.
    #[test]
    fn a_force_during_a_running_rotation_is_refused() {
        let _serial = test_registry_lock();
        let state = Arc::new(Mutex::new(DaemonState::new()));
        test_set_running("ts-dup-0", true);
        let r = start(&state, "ts-dup-0", "again", Origin::Operator, true);
        test_set_running("ts-dup-0", false);
        let why = r.unwrap_err().1;
        assert!(why.starts_with(BUSY) && why.contains("starting the fork") && why.contains("comes straight back"), "{why}");
        assert!(!armed("ts-dup-0"));
    }

    /// A rotation that leaves the session down tells viewers it is not
    /// coming back (they would otherwise wait out the respawn gap).
    #[test]
    fn a_failure_that_leaves_it_down_announces_it() {
        let state = Arc::new(Mutex::new(DaemonState::new()));
        let (rx, _guard) = state.lock().unwrap().manifest_watcher.subscribe();
        fail(&state, "ts-down-0", "resume failed".into());
        match rx.try_recv().expect("an Exited diff") {
            crate::manifest::ManifestDiff::Exited { uid, last_exit } => {
                assert_eq!(uid, "ts-down-0");
                assert_eq!(last_exit.killed_by.as_deref(), Some(KILLED_BY_FAILED));
            }
            other => panic!("unexpected {other:?}"),
        }
        failures().lock().unwrap().remove("ts-down-0");
    }

    /// Arms survive a brain restart.
    #[test]
    fn arms_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rotation-arms.json");
        std::fs::write(&path, r#"{"ts-arm-p":{"reason":"agent asked","origin":"agent","armed_at":1e18}}"#).unwrap();
        load_arms(&path);
        assert!(armed("ts-arm-p"));
        assert_eq!(arms().lock().unwrap()["ts-arm-p"].origin, Origin::Agent);
        if arms_path().get() == Some(&path) {
            arm_remove("ts-arm-p");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "{}");
        } else {
            arm_remove("ts-arm-p");
        }
    }

    #[test]
    fn refusals_are_classified() {
        assert!(permanent_refusal("not at a safe boundary: workflow participant (its run drives it)"));
        assert!(permanent_refusal("bash sessions cannot do this (only claude-code)"));
        assert!(!permanent_refusal("not at a safe boundary: not idle (working)"));
        assert!(hold_worthy("not idle (working)") && hold_worthy("1 notification(s) being delivered (not yet confirmed)"));
        assert!(!hold_worthy("Owner typed in it 3s ago") && !hold_worthy("1 scheduled wakeup(s) pending"));
        // These can last for hours: never worth holding wakes for.
        assert!(!hold_worthy("not idle (working-background)") && !hold_worthy("2 background job(s) running"));
        assert!(!hold_worthy("not idle (waiting-on-human)"));
    }

    /// A forced request that meets a turn in progress is armed for the next
    /// turn end (and holds new wakes) instead of being refused.
    #[test]
    fn a_forced_rotation_mid_turn_is_armed_and_holds_wakes() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let mut st = DaemonState::new();
        st.messaging_root = dir.path().to_path_buf();
        let mut sp = crate::session::SpawnParams::new("ts-arm-0", "r", "/bin/sleep");
        sp.args = vec!["30".into()];
        sp.session_type = "claude-code".into();
        let mut busy = crate::session::DaemonSession::spawn(sp).unwrap();
        busy.transcript_path = Some("/tmp/never-read.jsonl".into());
        st.sessions.insert("ts-arm-0".into(), busy);
        let state = Arc::new(Mutex::new(st));
        let v = start(&state, "ts-arm-0", "Owner asked", Origin::Operator, true).expect("armed, not refused");
        assert_eq!(v["armed"], true, "{v}");
        assert!(armed("ts-arm-0"));
        assert!(crate::notifications::held(dir.path(), "ts-arm-0", now()), "wakes held for the new process");
        assert!(start(&state, "ts-arm-0", "x", Origin::Operator, false).is_err(), "unforced still refuses");
        // A permanent refusal is not armed.
        state.lock().unwrap().sessions.get_mut("ts-arm-0").unwrap().workflow_run_id = Some("wf".into());
        assert!(start(&state, "ts-arm-0", "x", Origin::Operator, true).is_err());
        arm_remove("ts-arm-0");
        unhold("ts-arm-0", HoldOwner::Due);
        assert!(!crate::notifications::held(dir.path(), "ts-arm-0", now()));
        for s in state.lock().unwrap().sessions.values_mut() {
            let _ = s.kill();
        }
    }

    #[test]
    fn failure_counts_persist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rotation-failures.json");
        std::fs::write(&path, r#"{"ts-persist-f":{"count":3,"at":1e18}}"#).unwrap();
        load_failures(&path);
        assert!(recently_failed("ts-persist-f"), "a deploy keeps the backoff");
        assert_eq!(failures().lock().unwrap()["ts-persist-f"].0, 3);
    }

    #[test]
    fn failures_count_until_a_success() {
        finish("ts-fail-x", "failed", "a".into());
        finish("ts-fail-x", "failed", "b".into());
        assert_eq!(failures().lock().unwrap().get("ts-fail-x").map(|e| e.0), Some(2));
        assert!(recently_failed("ts-fail-x"));
        finish("ts-fail-x", "done", "ok".into());
        assert!(!recently_failed("ts-fail-x"));
    }

    #[test]
    fn an_interrupted_rotation_marker_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = DaemonState::new();
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let entry: crate::manifest::ManifestEntry =
            serde_json::from_value(json!({"uid": "ts-m-0", "label": "m", "session_type": "claude-code",
                                          "transcript_id": "old"})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(),
            entry,
            workspace_id: "ws".into(),
            worktree: dir.path().to_path_buf(),
            from_path: dir.path().join("old.jsonl"),
            from_id: "old".into(),
            from_bytes: 1,
        };
        inflight_put(&state, "ts-m-0", &snap).unwrap();
        let all = inflight_read(&inflight_path(&state).unwrap());
        assert_eq!(all["ts-m-0"]["entry"]["transcript_id"], "old");
        inflight_remove(&state, "ts-m-0", &snap.op_id);
        assert!(!inflight_path(&state).unwrap().exists(), "the last marker removes the file");
    }

    #[test]
    fn finished_rotation_cannot_delete_or_merge_a_new_handoff_marker() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-marker-interleave";
        let old = dir.path().join("old.jsonl");
        let entry = serde_json::from_value(json!({"uid":uid,"label":"r","session_type":"claude-code","transcript_path":old})).unwrap();
        let old_snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id:"ws".into(), worktree:dir.path().into(), from_path:old, from_id:"old".into(), from_bytes:0 };
        let mut state = DaemonState::new();
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        test_set_rotating(uid, "old", "verifying");
        inflight_put(&state, uid, &old_snap).unwrap();
        inflight_put_with(&state, uid, &old_snap, json!({"fork_path":"old-fork"})).unwrap();
        finish(uid, "done", "bound".into());
        let mut new_snap = old_snap.clone();
        new_snap.op_id = uuid::Uuid::new_v4().to_string();
        inflight_begin_with(&state, uid, &new_snap, json!({"kind":"handoff"})).unwrap();
        inflight_remove(&state, uid, &old_snap.op_id);
        let all = inflight_read(&inflight_path(&state).unwrap());
        assert_eq!(all[uid]["op_id"], new_snap.op_id);
        assert_eq!(all[uid]["kind"], "handoff");
        assert!(all[uid].get("fork_path").is_none(), "new operations do not merge old fork state");
        assert!(inflight_put_with(&state, uid, &old_snap, json!({"fork_path":"late-old"})).is_err());
        let started = all[uid]["rotation_started"].as_f64().unwrap();
        assert!(current_alert_marker(&state, uid, &old_snap.op_id, started).unwrap().is_none());
        assert!(!record_alert_delivery_locked(&state, uid, &old_snap.op_id, started, "cap_alerted_owner", None).unwrap());
        inflight_put_with(&state, uid, &new_snap, json!({"file":"handoff.txt"})).unwrap();
        inflight_remove(&state, uid, &new_snap.op_id);
        assert!(!inflight_path(&state).unwrap().exists());
        test_set_running(uid, false);
    }

    #[test]
    fn compactions_are_counted_incrementally() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, "{\"type\":\"user\"}\n{\"type\":\"system\",\"subtype\":\"compact_boundary\"}\n").unwrap();
        assert_eq!(compactions(&path), 1);
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        write!(f, "{{\"subtype\":\"compact_boundary\"}}\n{{\"subtype\":\"compact_bou").unwrap();
        assert_eq!(compactions(&path), 2, "the partial line waits");
        writeln!(f, "ndary\"}}").unwrap();
        assert_eq!(compactions(&path), 3);
        std::fs::write(&path, "{\"subtype\":\"compact_boundary\"}\n").unwrap();
        assert_eq!(compactions(&path), 1, "a rewritten (shorter) file is recounted");
    }

    #[test]
    fn notices_carry_what_the_agent_must_do() {
        let after = after_notice(1_670_000_000);
        assert!(after.contains("1670 MB") && after.contains("board items") && after.contains("standing rules"));
        assert_eq!(mb(323_505), "323 KB");
        assert_eq!(mb(9_121_310), "9.1 MB");
        assert!(before_notice("transcript is 400 MB").contains("next turn ends"));
    }

    /// EP's fork (2026-11-07): metadata and four 34 KB file-history
    /// snapshots put its first message past 256 KB, so the old head check
    /// never saw it and a working fork was rolled back.
    /// A report naming the transcript a rotation is moving the session off
    /// is ignored while its fork starts or is verified (#114).
    #[test]
    fn a_rotating_session_is_never_restamped_to_its_source() {
        let _serial = test_registry_lock();
        let old = "/p/650fb958-1e42-4428-b4aa-33e4f7061ba5.jsonl";
        let fork = "/p/9f6089a3-30f8-40ab-8194-05333e583b84.jsonl";
        for phase in ["forking", "loading", "notifying", "verifying"] {
            test_set_rotating("ts-restamp-0", "650fb958-1e42-4428-b4aa-33e4f7061ba5", phase);
            assert!(refuses_restamp("ts-restamp-0", old), "{phase}");
            assert!(!refuses_restamp("ts-restamp-0", fork), "{phase}: the fork itself is fine");
            assert!(!refuses_restamp("ts-other-0", old), "{phase}: only that session");
        }
        // The fallback resumes the original: that is not a re-stamp.
        test_set_rotating("ts-restamp-0", "650fb958-1e42-4428-b4aa-33e4f7061ba5", "falling back");
        assert!(!refuses_restamp("ts-restamp-0", old));
        test_set_rotating("ts-restamp-0", "650fb958-1e42-4428-b4aa-33e4f7061ba5", "verifying");
        test_finish("ts-restamp-0");
        assert!(!refuses_restamp("ts-restamp-0", old), "a finished rotation guards nothing");
        test_set_running("ts-restamp-0", false);
    }

    /// The verifier gave up while the fork it should have accepted was
    /// live and held Owner's turns (#114). A fork with turns is kept: the
    /// process is not stopped, the lineage is recorded, nothing is resumed.
    #[test]
    fn a_fork_with_turns_is_never_rolled_back() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old-id.jsonl");
        let fork = dir.path().join("new-id.jsonl");
        std::fs::write(&old, format!("{}\n", json!({"type":"user","parentUuid":null}))).unwrap();
        std::fs::write(&fork, format!("{}\n{}\n",
            json!({"type":"file-history-snapshot","messageId":"m"}),
            json!({"type":"user","parentUuid":"p","message":{"role":"user","content":"rotation done"}}))).unwrap();
        let mut state = DaemonState::new();
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut sess = idle_session("ts-keep-0", 0);
        // The live fork has turns, but the row still names the old binding.
        sess.transcript_path = Some(old.to_string_lossy().into_owned());
        let pid = sess.pid;
        state.sessions.insert("ts-keep-0".into(), sess);
        let entry: crate::manifest::ManifestEntry = serde_json::from_value(json!({
            "uid": "ts-keep-0", "label": "r", "session_type": "claude-code",
            "transcript_id": "old-id", "transcript_path": old})).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id: "ws".into(), worktree: dir.path().into(),
                              from_path: old.clone(), from_id: "old-id".into(), from_bytes: 0 };
        let state = Arc::new(Mutex::new(state));
        test_set_rotating("ts-keep-0", "old-id", "verifying");
        resume_old(&state, "ts-keep-0", &snap, "the fork wrote no transcript in time", Some(&fork));
        let deadline = Instant::now() + Duration::from_secs(3);
        while in_progress("ts-keep-0") && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        let r = status("ts-keep-0").expect("recorded");
        assert_eq!(r["phase"], "done", "{r}");
        assert_eq!(r["to_transcript_id"], "new-id", "{r}");
        assert!(r["outcome"].as_str().unwrap().contains("kept the fork"), "{r}");
        {
            let st = state.lock().unwrap();
            let s = st.sessions.get("ts-keep-0").expect("the fork was not stopped");
            assert_eq!(s.pid, pid);
            assert_eq!(s.transcript_path.as_deref(), Some(fork.to_string_lossy().as_ref()));
        }
        let archive = std::fs::read_to_string(dir.path().join("daemon-resume-identities.json")).unwrap();
        assert!(archive.contains("\"old-id\": \"new-id\""), "{archive}");
        test_set_running("ts-keep-0", false);
        for s in state.lock().unwrap().sessions.values_mut() {
            let _ = s.kill();
        }
    }

    #[test]
    fn unconfirmed_live_fork_keeps_binding_fenced_until_stop_hook_writes() {
        let _env = crate::test_support::env_lock();
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        // The real stop hook validates the transcript against HOME's project
        // directory. The crate-wide env lock protects this test fixture.
        struct RestoreHome(Option<std::ffi::OsString>);
        impl Drop for RestoreHome {
            fn drop(&mut self) {
                if let Some(old) = &self.0 { std::env::set_var("HOME", old); }
                else { std::env::remove_var("HOME"); }
            }
        }
        let _home = RestoreHome(std::env::var_os("HOME"));
        std::env::set_var("HOME", dir.path());
        let worktree = dir.path().join("workspace");
        std::fs::create_dir_all(&worktree).unwrap();
        let transcript_dir = crate::transcript_detect::claude_transcript_dir_for(&worktree).unwrap();
        std::fs::create_dir_all(&transcript_dir).unwrap();
        let old = transcript_dir.join("old-id.jsonl");
        let fork = transcript_dir.join("new-id.jsonl");
        std::fs::write(&old, "{\"type\":\"user\",\"parentUuid\":null}\n").unwrap();
        std::fs::write(&fork, "{\"type\":\"file-history-snapshot\",\"messageId\":\"m\"}\n").unwrap();
        let uid = "ts-unconfirmed-binding";
        let mut state = DaemonState::new();
        state.messaging_root = dir.path().join("messaging");
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut ws = crate::manifest::ManifestWorkspace::default();
        ws.id = "ws-unconfirmed".into();
        ws.worktree_path = Some(worktree.clone());
        state.workspaces.insert(ws.id.clone(), ws);
        let mut session = idle_session(uid, 0);
        session.workspace_id = "ws-unconfirmed".into();
        session.transcript_path = Some(fork.to_string_lossy().into_owned());
        let pid = session.pid;
        state.sessions.insert(uid.into(), session);
        let entry: crate::manifest::ManifestEntry = serde_json::from_value(json!({
            "uid": uid, "label": "r", "session_type": "claude-code",
            "transcript_id": "old-id", "transcript_path": old })).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id: "ws-unconfirmed".into(), worktree,
            from_path: old.clone(), from_id: "old-id".into(), from_bytes: 100 };
        let state = Arc::new(Mutex::new(state));
        let (rx, _guard) = state.lock().unwrap().manifest_watcher.subscribe();
        test_set_rotating(uid, "old-id", "verifying");
        leave_unconfirmed_live(&state, uid, &snap, &[fork.clone()], "verification deadline");
        {
            let st = state.lock().unwrap();
            let sess = st.sessions.get(uid).unwrap();
            assert_eq!(sess.pid, pid, "the live fork was not stopped");
            assert_eq!(sess.transcript_path.as_deref(), fork.to_str());
            assert_eq!(crate::control::methods::transcript_updated_entry(sess)["transcript_id"], "new-id");
        }
        let persisted: crate::manifest::Manifest = serde_json::from_slice(&std::fs::read(dir.path().join("daemon-sessions.json")).unwrap()).unwrap();
        let row = persisted.workspaces["ws-unconfirmed"].sessions.iter().find(|s| s.uid == uid).unwrap();
        assert_eq!(row.transcript_id.as_deref(), Some("new-id"));
        match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
            crate::manifest::ManifestDiff::Updated { entry, .. } => assert_eq!(entry["transcript_id"], "new-id"),
            other => panic!("expected fork binding broadcast, got {other:?}"),
        }
        let stale = crate::control::methods::set_transcript_path(&state,
            &json!({"session_uid": uid, "transcript_path": fork.to_string_lossy()})).unwrap();
        assert!(stale["ignored"].is_string(), "unwritten fork cannot be re-stamped");
        let stale = crate::control::methods::set_transcript_path(&state,
            &json!({"session_uid": uid, "transcript_path": fork.to_string_lossy()})).unwrap();
        assert!(stale["ignored"].is_string(), "metadata alone cannot release the fork fence");
        assert_eq!(state.lock().unwrap().sessions[uid].transcript_path.as_deref(), fork.to_str());
        use std::io::Write;
        writeln!(std::fs::OpenOptions::new().append(true).open(&fork).unwrap(), "{{\"type\":\"user\",\"parentUuid\":null}}").unwrap();
        crate::control::methods::session_turn_ended(&state,
            &json!({"session_uid": uid, "transcript_path": fork.to_string_lossy()}), None).unwrap();
        let st = state.lock().unwrap();
        let sess = st.sessions.get(uid).unwrap();
        assert_eq!(sess.transcript_path.as_deref(), fork.to_str());
        assert_eq!(crate::control::methods::transcript_updated_entry(sess)["transcript_id"], "new-id");
        drop(st);
        let persisted: crate::manifest::Manifest = serde_json::from_slice(&std::fs::read(dir.path().join("daemon-sessions.json")).unwrap()).unwrap();
        let row = persisted.workspaces["ws-unconfirmed"].sessions.iter().find(|s| s.uid == uid).unwrap();
        assert_eq!(row.transcript_id.as_deref(), Some("new-id"));
        let deadline = Instant::now() + Duration::from_secs(3);
        while in_progress(uid) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        assert!(!in_progress(uid), "the reconciler settles after binding the fork");
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
        failures().lock().unwrap().remove(uid);
    }

    #[test]
    fn a_written_fork_wins_a_race_with_unconfirmed_cleanup() {
        let _serial = test_registry_lock();
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old-id.jsonl");
        let fork = dir.path().join("new-id.jsonl");
        std::fs::write(&fork, "{\"type\":\"user\",\"parentUuid\":null}\n").unwrap();
        let uid = "ts-unconfirmed-race";
        let mut state = DaemonState::new();
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut session = idle_session(uid, 0);
        session.transcript_path = Some(old.to_string_lossy().into_owned());
        state.sessions.insert(uid.into(), session);
        let entry: crate::manifest::ManifestEntry = serde_json::from_value(json!({
            "uid": uid, "label": "r", "session_type": "claude-code",
            "transcript_id": "old-id", "transcript_path": old })).unwrap();
        let snap = Snapshot { op_id: uuid::Uuid::new_v4().to_string(), entry, workspace_id: "ws".into(), worktree: dir.path().into(),
            from_path: old, from_id: "old-id".into(), from_bytes: 100 };
        let state = Arc::new(Mutex::new(state));
        test_set_rotating(uid, "old-id", "verifying");
        leave_unconfirmed_live(&state, uid, &snap, &[fork.clone()], "verification deadline");
        assert_eq!(state.lock().unwrap().sessions[uid].transcript_path.as_deref(), fork.to_str());
        let deadline = Instant::now() + Duration::from_secs(3);
        while in_progress(uid) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        assert_eq!(status(uid).unwrap()["phase"], "done");
        if let Some(mut session) = state.lock().unwrap().sessions.remove(uid) { let _ = session.kill(); }
        test_set_running(uid, false);
    }

    /// A focus/legacy activity stamp alone cannot claim an empty fork was
    /// kept. Only actual input delivered to its PTY or a nonempty file can.
    /// A fallback re-sends the restored binding, so a viewer told about the
    /// fork follows the session back (#114: the A-e picker still marked the
    /// rolled-back fork "this").
    #[test]
    fn a_fallback_rebroadcasts_the_restored_binding() {
        let mut state = DaemonState::new();
        let mut sess = idle_session("ts-rebind-0", 0);
        sess.transcript_path = Some("/p/650fb958-1e42-4428-b4aa-33e4f7061ba5.jsonl".into());
        state.sessions.insert("ts-rebind-0".into(), sess);
        let (rx, _guard) = state.manifest_watcher.subscribe();
        let state = Arc::new(Mutex::new(state));
        rebroadcast_binding(&state, "ts-rebind-0");
        match rx.recv_timeout(Duration::from_millis(500)).expect("a fallback must broadcast") {
            crate::manifest::ManifestDiff::Updated { uid, entry } => {
                assert_eq!(uid, "ts-rebind-0");
                assert_eq!(entry["transcript_id"], "650fb958-1e42-4428-b4aa-33e4f7061ba5");
            }
            other => panic!("expected Updated, got {other:?}"),
        }
        for s in state.lock().unwrap().sessions.values_mut() {
            let _ = s.kill();
        }
    }

    /// A restart request during a rotation names the phase and a bound.
    #[test]
    fn a_busy_message_names_phase_and_time_left() {
        let _serial = test_registry_lock();
        test_set_rotating("ts-busy-0", "old", "notifying");
        set_phase("ts-busy-0", "notifying", Some(Duration::from_secs(300)));
        let m = busy_message("ts-busy-0").unwrap();
        assert!(m.starts_with(BUSY) && m.contains("delivering the fork's first message"), "{m}");
        assert!(m.contains("left") && m.contains("comes straight back"), "{m}");
        test_finish("ts-busy-0");
        assert_eq!(busy_message("ts-busy-0"), None);
        test_set_running("ts-busy-0", false);
    }
}
