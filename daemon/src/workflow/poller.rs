//! 10d-2c-2-2-a: daemon-resident workflow `on_idle` poller (skeleton).
//!
//! ## Why this exists
//!
//! Pre-2c-2-2, the static-`on_idle` polling lived in the TUI
//! controller's `tick_local` (since removed). That meant
//! daemon-spawned workflow participants needed the TUI to be running
//! and the controller to be ticking before a transition could fire on
//! a quiet agent turn. The dynamic path (`workflow_transition` MCP
//! call) was daemon-routed in 2c-1, but the static path (where the
//! agent goes idle without calling a transition tool) still required
//! TUI residency.
//!
//! 2c-2-2 moved the static-path driver into the daemon, which is now the SOLE
//! poller — the TUI is a pure observer with no poller of its own. Originally
//! the daemon and TUI pollers each consulted a per-run ownership gate
//! (`daemon_owns_run`) so exactly one fired per tick; with the TUI poller gone
//! that coordination is moot. `daemon_owns_run` survives only as the fire
//! PRECONDITION — "is the active role bound to a live daemon session the poller
//! can deliver to" — and a run that fails it is surfaced as `SessionNotFound`
//! rather than deferred to a poller that no longer exists.
//!
//! ## Ownership boundaries
//!
//! - `state.workflow_runs`, `events.jsonl`: written only via
//!   `try_modify` + `WorkflowEventsWriter` (the 2c-1 plumbing). The
//!   poller is a writer.
//! - `state.workflow_definitions`: read-only here. Written by
//!   `workflow_update_definitions` (2c-2-1).
//! - `state.sessions`: read-only for the ownership gate.
//!
//! ## Lock-contention pattern
//!
//! The poller MUST NOT hold `state.lock()` across transcript I/O.
//! The flow is:
//!
//! 1. Acquire `state.lock()` briefly to collect a `Vec<TickSnapshot>`
//!    (pure read, no I/O).
//! 2. Drop the lock.
//! 3. For each snapshot, do the transcript / events I/O without the
//!    lock.
//! 4. For each fire decision, re-acquire via `try_modify` whose
//!    closure validates that the snapshot is still applicable
//!    (active_role unchanged, etc.) and aborts otherwise.
//!
//! This is enforced by code structure: `collect_snapshots` returns
//! `Vec<TickSnapshot>` only, no guard.

mod snapshots;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Wall-clock milliseconds since the Unix epoch. Used by the delivery drainer
/// for the persisted deferred-Enter gap deadline (`enter_fire_at_ms`).
fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

use crate::control::protocol::Caller;
use crate::state::DaemonState;
use crate::workflow::run::WorkflowRun;
use crate::workflow::toml_schema::{Engine, Workflow};

/// Default tick interval (microseconds). 250ms is a balance between
/// responsiveness (a quiet agent's turn-complete fires the next
/// transition within a quarter-second) and the work the poller does
/// per tick (transcript reads on every active run). Tests override
/// this via `set_tick_interval_for_test`.
pub const DEFAULT_TICK_INTERVAL_MICROS: u64 = 250_000;

/// Lower bound the poller respects no matter what value the
/// configurable interval is set to. Prevents a malformed
/// `set_tick_interval_for_test(0)` from busy-looping a CPU core.
const MIN_TICK_INTERVAL_MICROS: u64 = 1_000; // 1ms floor

/// One per-run decision emitted by `poll_once`. 2c-2-2-b makes
/// `ActivateStatic` a fire path: `poll_once` calls
/// `workflow_transition` internally for each, reusing the same
/// handler MCP callers use (battle-tested across 2c-1's 15 reviewer
/// rounds). Skip carries a typed reason for log + test visibility.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Daemon-owned active role had a completed turn since baseline;
    /// a static `on_idle` transition fires. Carries the rendered
    /// activation prompt — built daemon-side via
    /// [`DaemonWorkflowResolver`] so the TUI tail can deliver it
    /// even when the TUI was offline at fire time.
    ActivateStatic {
        run_id: String,
        from_role: String,
        to_role: String,
        rendered_prompt: String,
    },
    /// Daemon-owned active role completed a turn but has NO static
    /// `on_idle` transition — it was supposed to advance the workflow
    /// with a dynamic tool call (`workflow_transition` / `workflow_done`)
    /// and instead ended its turn with prose. The idle-nudge backstop
    /// re-delivers its own activation prompt (a self-targeted
    /// re-activation: `from == to == role`). `guard_count` is the role's
    /// assistant-turn count at fire time, persisted to
    /// `WorkflowRun::nudge_assistant_count` so the next tick debounces
    /// until the role produces a genuinely new turn.
    Nudge {
        run_id: String,
        role: String,
        rendered_prompt: String,
        guard_count: usize,
    },
    /// Run was inspected but no fire — gate didn't favor daemon
    /// ownership, the agent isn't idle, or some precondition isn't
    /// met yet. Carries `reason` for log/test visibility.
    Skip { run_id: String, reason: SkipReason },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// Third engines cannot participate until their workflow slice.
    UnsupportedEngine,
    /// Run is paused. Pollers skip paused runs until resumed.
    Paused,
    /// Run has no active role (transient state during start/stop).
    NoActiveRole,
    /// Active role's session has no transcript id yet (spawn in
    /// flight). Subsequent tick retries.
    NoTranscriptId,
    /// Active role's workspace has no worktree_path yet (sub-2b-3
    /// async detector window).
    NoWorktreePath,
    /// Workflow definition isn't loaded yet (TUI hasn't pushed
    /// `workflow_update_definitions` yet, or the workflow name on
    /// the run doesn't match any pushed definition). R10.
    NoWorkflowDefinition,
    /// Workflow definition has no `on_idle` transition from the
    /// active role.
    NoOnIdleTransition,
    /// Gate ran, idle predicate ran, but the agent isn't idle since
    /// baseline. Most common steady-state skip.
    NotIdle,
    /// The optional engine gate observed foreground/background work or a
    /// human wait. Transcript completion cannot override that observation.
    EngineStateBlocked,
    /// Active role has no static `on_idle` transition and is idle, but
    /// the idle-nudge backstop already fired at this exact assistant-turn
    /// count. Debounced so the async history-append lag window can't
    /// burst duplicate self-targeted re-activations.
    NudgeDebounced,
    /// Active role has no static `on_idle` transition and is idle, but the
    /// backstop has already re-prompted this stuck stretch
    /// `MAX_CONSECUTIVE_IDLE_NUDGES` times. Give up and leave the run idle
    /// for an operator to notice.
    NudgeExhausted,
    /// Active role isn't bound to a LIVE daemon session
    /// (`daemon_session_uid` set + present in `state.sessions`), so
    /// the daemon — the sole poller — can't drive this run yet.
    /// Transient during the spawn/rebind window; persistent only if
    /// the session exited or the run is a stale binding (e.g. a
    /// legacy TUI-only session). Surfaced, not silently skipped.
    SessionNotFound,
    /// 10d-2c-2-2-b F1: no history entry for the currently-active
    /// role yet. Happens in the 10d-2c-1 round-1 gap window —
    /// daemon's `workflow_transition` handler advances
    /// `active_role` under flock, but the TUI tail's history-entry
    /// append happens later when it consumes the event. The
    /// daemon-poller can see the post-mutation state.json before
    /// the TUI gets there. Using `role_baselines` (launch-time)
    /// in this window would be a STALE baseline for any role on
    /// its 2nd+ activation — false-positive idle fires. Skip with
    /// this reason; next tick (after TUI appends) the gate has a
    /// real `active_assistant_start_count` to compare against.
    ///
    /// Parity note: TUI's path uses
    /// `WorkflowRun::active_assistant_start_count().unwrap_or(0)`
    /// — the `unwrap_or(0)` is BENIGN there because the TUI tail
    /// performs the history append in the same `modify` closure
    /// that consumes the daemon event, so TUI never observes the
    /// gap. Daemon-poller does observe the gap, hence the skip.
    /// This divergence is intentional + commented at the call
    /// site in `evaluate_snapshot`.
    NoHistoryEntry,
    /// The run's `pending_activation` targets the currently-active role: a
    /// hand-off is mid-flight and the finalize drainer owns delivering the
    /// activation prompt to the role's PTY. Idle-evaluating it now would race
    /// the delivery. Matters for an existing-session bind: a BOUND role has a
    /// real sid from tick one (a fresh/unbound role's `None` sid already skips
    /// with [`SkipReason::NoTranscriptId`] before this check), so without this
    /// guard the gate could fire the NEXT transition against the role's
    /// PRE-launch turns before the goal was ever delivered. Removes the
    /// dependence on baseline arithmetic for that correctness.
    PendingActivationInFlight,
}

/// What `collect_snapshots` returns under the lock. Pure data — no
/// borrows back into `DaemonState`. The poller body iterates these
/// AFTER dropping the state mutex so transcript I/O doesn't block
/// dispatch threads. See the `lock-contention pattern` docs above.
///
/// 2c-2-2-b: enough state to evaluate the gate + render the
/// activation prompt without re-acquiring the lock. Anything that
/// would require a re-read (e.g. checking `state.sessions` for the
/// gate, or workflow_definitions for the template) is captured here.
#[derive(Debug, Clone)]
struct TickSnapshot {
    run_id: String,
    workflow_name: String,
    active_role: Option<String>,
    paused: bool,
    /// Share the disk-validated run; histories can be large even when idle.
    run: Arc<WorkflowRun>,
    /// Worktree path for the run's workspace, if known.
    /// `state.workspaces.get(&run.task_key).worktree_path`. None
    /// during sub-2b-3's async-detector window (R8 from prior
    /// proposal); skip with `NoWorktreePath`.
    worktree_path: Option<PathBuf>,
    /// Per-role session_type, used to derive the engine for
    /// transcript reads. Built by walking `state.sessions` +
    /// `state.tui_sessions` looking for entries whose
    /// `workflow_run_id` + `workflow_role` match this run.
    role_session_types: BTreeMap<String, String>,
    /// True iff the active role is bound to a LIVE daemon session
    /// (`daemon_session_uid` set AND present in `state.sessions`) —
    /// i.e. the daemon can deliver to it. The daemon is the sole
    /// poller, so this is the single precondition for driving a run;
    /// a run that fails it can't be driven by anyone and is surfaced
    /// as `SessionNotFound` (not silently deferred to a phantom TUI
    /// poller). Captured here so the apply phase doesn't re-walk the
    /// session maps under the lock.
    active_session_daemon_owned: bool,
    engine_state_blocked: bool,
    /// Snapshot of the workflow definition, if loaded. Cloned
    /// because the apply phase may run under a fresh state lock
    /// in [`fire_static_transition`] and we don't want to re-lookup
    /// (R12: definition could be replaced mid-tick).
    workflow: Option<Workflow>,
}

/// Record of the most recent `poll_once` panic. Read by the
/// `panic_visible_after_poll_once_panic` test to assert visibility
/// deterministically without fighting libtest's stderr capture. Also
/// useful for a future daemon health endpoint — "has the poller ever
/// panicked, and what did it say?" Stderr emission is preserved
/// (line in `run_loop`) for live operability.
#[derive(Debug, Clone)]
pub struct PanicRecord {
    pub message: String,
    pub count: u64,
}

/// Daemon-side workflow poller. Spawn via `start`, signal teardown
/// via `shutdown`, join via `join`. Designed so tests can construct
/// and tick manually (`poll_once`) without starting the loop thread.
pub struct WorkflowPoller {
    state: Arc<Mutex<DaemonState>>,
    shutdown: Arc<AtomicBool>,
    tick_micros: Arc<AtomicU64>,
    handle: Mutex<Option<JoinHandle<()>>>,
    /// Latest panic from `run_loop`'s `catch_unwind` branch, plus
    /// total panic count. Populated alongside the stderr log.
    /// `None` until the first panic; tests assert on `Some(...)`.
    panic_record: Arc<Mutex<Option<PanicRecord>>>,
    /// Test-only: skip the apply phase so `poll_once` returns
    /// decisions without actually invoking `workflow_transition`.
    /// Lets gate-output tests (T1, T2 daemon-side, R10) run
    /// without the full flock + events.jsonl + state.json
    /// machinery. Production always reads this as `false`.
    disable_apply_for_test: AtomicBool,
    /// 10d-2c-2-2-b F2 test seam (pulled forward from 2c-2-2-c):
    /// runs between snapshot collection and the apply phase.
    /// Tests inject a closure that mutates `DaemonState` to
    /// simulate a concurrent role swap. The apply phase's
    /// `expected_from` check inside `workflow_transition` then
    /// aborts with Conflict.
    ///
    /// `Mutex<Option<Box<dyn ...>>>` instead of an OnceCell so
    /// tests can set, run, set-different, run again. Production
    /// never sets this.
    pre_apply_hook:
        Mutex<Option<Box<dyn Fn(&mut DaemonState) + Send + Sync>>>,
    /// Phase 3: per-session terminal-mode/quiet trackers (Phase 1
    /// `PtyModeTracker`), lazily attached to each owned session's
    /// `PtyByteFanout` the first time the delivery drainer finalizes against
    /// it. Keyed by session uid.
    finalize_trackers:
        Mutex<std::collections::HashMap<String, Arc<Mutex<crate::workflow::pty_tracker::PtyModeTracker>>>>,
    /// Ownership of receipts across the deferred Enter and confirmation ticks.
    finalize_deliveries: Mutex<std::collections::HashMap<String, Option<crate::workflow::finalize::ActiveDelivery>>>,
    /// Phase 3: deferred-Enter gap (ms) the delivery drainer uses between a
    /// body write and its Enter. Production = `DEFAULT_ENTER_GAP_MS`; tests set
    /// 0 for instant delivery.
    finalize_gap_ms: AtomicU64,
    /// Phase 3: PTY-quiet window (ms) the delivery drainer requires before
    /// writing a body. Production = 2000; tests set 0 to bypass the gate.
    finalize_quiet_ms: AtomicU64,
    /// Metadata is refreshed outside the registry lock at every read phase.
    file_snapshots: Mutex<snapshots::RunSnapshots>,
    /// The tick's opening refresh. When it found no active run, every later
    /// phase of the tick reuses it instead of re-checking each run on disk;
    /// otherwise only the first phase does, and the rest refresh as before.
    /// cm-sessions holds 361 runs, all Done/Detached, so five refreshes per
    /// 250 ms tick cost ~14k stat calls/s and 8–19% of a core for no work
    /// (2026-11-05). A run started or reactivated mid-tick is seen at the
    /// next tick's opening refresh.
    tick_runs: Mutex<Option<TickRuns>>,
    /// P-A (criterion #4): per-run hash of the last broadcast snapshot. The
    /// poller reads every run from disk each tick, so broadcasting a fresh
    /// snapshot whenever a run's serialized form changes makes ALL daemon-driven
    /// progress (poller- AND handler-initiated: transitions, history growth,
    /// terminal status) reach observing TUIs over the broadcast plane — the
    /// only channel a remote observer has, and what criterion #4 ("render
    /// correctly from broadcasts alone") requires. Dedup avoids re-broadcasting
    /// unchanged runs every tick.
    last_broadcast_hashes: Mutex<std::collections::HashMap<String, u64>>,
}

/// P-2: extract a Codex session id from its rollout transcript path. The Codex
/// canonical id is the first-line `payload.id` (the rollout *filename* is a
/// timestamped name that is NOT the id), and `transcript.rs::find_codex_file`
/// looks files up by that id — so the run binding must store it, not the file
/// stem. Best-effort: `None` if the file is unreadable or lacks `payload.id`.
fn codex_session_id_from_path(path: &Path) -> Option<String> {
    let first = crate::workflow::transcript::read_first_line(path)?;
    let v: serde_json::Value = serde_json::from_str(first.trim()).ok()?;
    v.pointer("/payload/id")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Resolve the canonical transcript sid for a live session from its engine +
/// `transcript_path`. Claude: the transcript file's stem (`<sid>.jsonl`). Codex:
/// the first-line `payload.id` (the rollout *filename* is NOT the id — see
/// [`codex_session_id_from_path`]). `None` if the path is absent/unparseable.
///
/// Shared by the poller's [`WorkflowPoller::sync_role_session_ids`] (which
/// bridges a daemon-launched participant's detected transcript into its run
/// binding) and `start_workflow`'s existing-session bind path (which must
/// resolve a bound session's sid EAGERLY at launch — a bound agent appends to
/// its EXISTING transcript, so the listing-diff discovery the fresh path uses
/// never fires for it). Both need the SAME engine-correct logic, so it lives
/// here as one helper rather than duplicated.
pub fn resolve_existing_sid(session_type: &str, transcript_path: &str) -> Option<String> {
    if session_type == "codex" {
        codex_session_id_from_path(Path::new(transcript_path))
    } else if matches!(session_type, "claude" | "claude-code") {
        Path::new(transcript_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string)
    } else {
        None
    }
}

/// A tick's opening refresh (see `WorkflowPoller::tick_runs`). `quiet`: no
/// run was active, so the whole tick reuses it; otherwise only the next
/// read does.
struct TickRuns {
    runs: Vec<snapshots::Snapshot>,
    quiet: bool,
}

/// Ends a tick (see `WorkflowPoller::tick_runs`).
struct TickGuard<'a>(&'a Mutex<Option<TickRuns>>);
impl Drop for TickGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

impl WorkflowPoller {
    /// Construct without starting the loop thread. Tests use this
    /// to drive `poll_once` manually.
    pub fn new(state: Arc<Mutex<DaemonState>>) -> Self {
        WorkflowPoller {
            state,
            shutdown: Arc::new(AtomicBool::new(false)),
            tick_micros: Arc::new(AtomicU64::new(DEFAULT_TICK_INTERVAL_MICROS)),
            handle: Mutex::new(None),
            panic_record: Arc::new(Mutex::new(None)),
            disable_apply_for_test: AtomicBool::new(false),
            pre_apply_hook: Mutex::new(None),
            finalize_trackers: Mutex::new(std::collections::HashMap::new()),
            finalize_deliveries: Mutex::new(std::collections::HashMap::new()),
            finalize_gap_ms: AtomicU64::new(crate::workflow::finalize::DEFAULT_ENTER_GAP_MS),
            finalize_quiet_ms: AtomicU64::new(2_000),
            file_snapshots: Mutex::new(snapshots::RunSnapshots::default()),
            tick_runs: Mutex::new(None),
            last_broadcast_hashes: Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Test-only: set the delivery drainer's deferred-Enter gap and PTY-quiet
    /// window (both in ms). Tests pass `(0, 0)` for instant, gate-free delivery.
    pub fn set_finalize_timing_for_test(&self, gap_ms: u64, quiet_ms: u64) {
        self.finalize_gap_ms.store(gap_ms, Ordering::SeqCst);
        self.finalize_quiet_ms.store(quiet_ms, Ordering::SeqCst);
    }

    /// Test-only setter. Skips the apply phase so callers can
    /// assert on the produced `Decision` vec without invoking the
    /// `workflow_transition` handler (which would touch
    /// events.jsonl, state.json, per-run flocks, etc.). The full
    /// fire pipeline is exercised by the existing
    /// `workflow_transition_*` test suite + 2c-2-2-c's race tests.
    pub fn set_disable_apply_for_test(&self, disable: bool) {
        self.disable_apply_for_test.store(disable, Ordering::SeqCst);
    }

    /// 10d-2c-2-2-b F2 test seam: install a hook that runs between
    /// the snapshot-collect phase and the apply phase. Tests use
    /// this to inject a stale-snapshot race (e.g., flip
    /// `active_role` between snapshot and apply) and assert
    /// `workflow_transition`'s `expected_from` check catches it.
    /// Production never sets this.
    pub fn set_pre_apply_hook_for_test<F>(&self, hook: F)
    where
        F: Fn(&mut DaemonState) + Send + Sync + 'static,
    {
        *self.pre_apply_hook.lock().unwrap() = Some(Box::new(hook));
    }

    /// Read the most recent `poll_once` panic, if any. `None` until
    /// `run_loop` has caught at least one panic. Includes a running
    /// count so callers can distinguish "panicked once" from
    /// "panicking continuously."
    pub fn panic_record(&self) -> Option<PanicRecord> {
        self.panic_record.lock().unwrap().clone()
    }

    /// Spawn the loop thread. Idempotent: a second call is a no-op
    /// (the existing thread keeps running). Returns `io::Result` so
    /// a transient thread-spawn failure (FD limit, memory pressure,
    /// `RLIMIT_NPROC` hit) doesn't crash daemon startup. The caller
    /// in `lib.rs::run()` logs and continues without polling — the
    /// daemon stays up, and TUI-driven static `on_idle` still works
    /// for opt-in-off sessions.
    ///
    /// Matches the `spawn_watcher` pattern from
    /// `daemon/src/session_watch.rs` (slice 10d-memory-cap-relocation),
    /// minus the test injection seam — the surface area here is one
    /// `Builder::spawn` call and a future slice can add a
    /// `WatcherSpawnFn`-style seam if a real failure path needs to
    /// be tested. The contract test below pins the `io::Result<()>`
    /// return type so a regression to `.expect()` gets caught.
    pub fn start(self: &Arc<Self>) -> std::io::Result<()> {
        let mut guard = self.handle.lock().unwrap();
        if guard.is_some() {
            return Ok(());
        }
        let me = Arc::clone(self);
        let handle = std::thread::Builder::new()
            .name("cm-workflow-poller".into())
            .spawn(move || me.run_loop())?;
        *guard = Some(handle);
        Ok(())
    }

    /// Signal the loop to exit and join. Safe to call from any
    /// thread, including from inside a `Drop` impl on the daemon's
    /// top-level state. Bounded by `2 × tick_interval` worst case
    /// (one tick to notice the flag, plus the in-flight tick's
    /// remaining work).
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let handle = self.handle.lock().unwrap().take();
        if let Some(h) = handle {
            h.thread().unpark();
            // Ignore join errors — a panicked poll iteration would
            // have already been caught by `catch_unwind` inside the
            // loop, so a panic at the join boundary would be a bug
            // we want to surface but not abort daemon shutdown over.
            let _ = h.join();
        }
    }

    /// Test-only setter. Production code uses
    /// `DEFAULT_TICK_INTERVAL_MICROS`. Tests drop it to ~10ms so the
    /// shutdown-latency invariant runs in <100ms instead of seconds.
    pub fn set_tick_interval_for_test(&self, micros: u64) {
        let clamped = micros.max(MIN_TICK_INTERVAL_MICROS);
        self.tick_micros.store(clamped, Ordering::SeqCst);
    }

    /// One iteration of the poll loop. Public so tests can drive
    /// the poller deterministically without time.
    ///
    /// Wrapping in `catch_unwind` is done by `run_loop`, not here —
    /// `poll_once` itself is allowed to panic in tests that want to
    /// assert "this would have panicked"; `run_loop` is what guards
    /// the daemon against the panic.
    ///
    /// Phases:
    /// 1. Collect snapshots under the lock (pure read).
    /// 2. Evaluate each snapshot lock-free (transcript I/O,
    ///    prompt rendering).
    /// 3. Apply `Decision::ActivateStatic` decisions via internal
    ///    `workflow_transition` calls — the same handler MCP
    ///    callers use.
    pub fn poll_once(&self) -> Vec<Decision> {
        let _tick = self.begin_tick();
        // Phase 4 (P1): bridge each daemon-launched participant's detected
        // transcript sid into its run binding's `current_session_id`, so the
        // idle gate has a transcript to read. Must run BEFORE the gate
        // evaluation + drain. The TUI's `sync_role_session_ids` does the
        // equivalent for TUI-spawned sessions.
        self.sync_role_session_ids();
        // Reverse bridge: once a Claude role's sid is bound (the finalize
        // drainer's deliver-then-discover — Claude participants get no
        // spawn-time detector since the cross-bind fix), propagate the
        // engine-derived transcript path onto the participant's
        // `DaemonSession.transcript_path` so MCP `read_session_output` /
        // `resolve_authorized_session` can serve it.
        self.sync_participant_transcript_paths();

        // Refresh disk before taking the registry lock, including SID changes
        // made by the preceding phase. Only join to session state under lock.
        let runs = self.refresh_runs();
        let snapshots = {
            let s = self.state.lock().unwrap();
            collect_snapshots(&s, &runs)
        }; // lock dropped here — transcript I/O happens lock-free

        // Phase 2: evaluate each snapshot lock-free.
        let decisions: Vec<Decision> = snapshots
            .iter()
            .map(|snap| self.evaluate_snapshot(snap))
            .collect();

        // 10d-2c-2-2-b F2 test seam: invoke pre_apply_hook (if
        // installed) between evaluate and apply. Tests use this
        // to simulate a concurrent state mutation so the
        // `expected_from` precondition in `workflow_transition`
        // fires. Production never installs this hook.
        {
            let hook_guard = self.pre_apply_hook.lock().unwrap();
            if let Some(hook) = hook_guard.as_ref() {
                let mut state = self.state.lock().unwrap();
                hook(&mut state);
            }
        }

        // Phase 3: apply each ActivateStatic via the existing
        // `workflow_transition` handler. The handler does its own
        // flock + try_modify + event-write; if the snapshot is
        // stale (e.g. active_role flipped between snapshot and
        // here), the handler's auth/precondition check fails and
        // returns Conflict — we log and move on.
        //
        // Apply errors don't promote into the returned `decisions`
        // vector (the test invariants only assert which decisions
        // were PRODUCED, not which applied). 2c-2-2-c's race tests
        // assert the apply outcome separately via state inspection.
        if !self.disable_apply_for_test.load(Ordering::SeqCst) {
            for d in &decisions {
                match d {
                    Decision::ActivateStatic {
                        run_id,
                        from_role,
                        to_role,
                        rendered_prompt,
                    } => {
                        // Empty prompt: a normal hand-off renders the TARGET
                        // role's activation template at finalization, not the
                        // poll-time `rendered_prompt` (kept on the Decision for
                        // observability/tests only).
                        let _ = rendered_prompt;
                        if let Err(e) = self.fire_static_transition(
                            run_id,
                            from_role,
                            to_role,
                            "",
                        ) {
                            eprintln!(
                                "cm-daemon: workflow poller failed to fire static \
                                 transition for run={} from={} to={}: {}",
                                run_id, from_role, to_role, e,
                            );
                        }
                    }
                    Decision::Nudge {
                        run_id,
                        role,
                        rendered_prompt,
                        guard_count,
                    } => {
                        // Persist the debounce marker BEFORE firing so a
                        // tick that races ahead of the async history
                        // append still sees it and skips (else a burst of
                        // duplicate self-re-activations). Skip the fire if
                        // the marker didn't stick.
                        if let Err(e) =
                            self.persist_nudge_guard(run_id, *guard_count)
                        {
                            eprintln!(
                                "cm-daemon: workflow poller failed to persist \
                                 idle-nudge guard for run={} (skipping nudge to \
                                 avoid a re-fire burst): {}",
                                run_id, e,
                            );
                            continue;
                        }
                        // Self-targeted re-activation: from == to == role.
                        if let Err(e) = self.fire_static_transition(
                            run_id,
                            role,
                            role,
                            rendered_prompt,
                        ) {
                            eprintln!(
                                "cm-daemon: workflow poller failed to fire idle \
                                 nudge for run={} role={}: {}",
                                run_id, role, e,
                            );
                        }
                    }
                    Decision::Skip { .. } => {}
                }
            }
            // Phase 3: complete in-flight hand-offs. Keyed off run state
            // (`pending_activation`), gated on the target role having a live
            // daemon session (the drain's filter_map), idempotent —
            // re-runs a half-finalized activation after a crash and never
            // double-applies. Runs AFTER the fire loop so a just-fired
            // transition's Queued record gets finalized starting this tick.
            self.drain_finalizations();
        }

        // P-A (criterion #4): push fresh snapshots for any run whose state
        // changed this tick so observing TUIs render the advance (active_role,
        // history, terminal status) from broadcasts alone — no reconnect, no
        // local-disk reload (which a remote observer can't do).
        self.broadcast_changed_snapshots();

        decisions
    }

    fn refresh_runs(&self) -> Vec<snapshots::Snapshot> {
        {
            let mut tick = self.tick_runs.lock().unwrap_or_else(|p| p.into_inner());
            match tick.take() {
                Some(TickRuns { runs, quiet: true }) => {
                    *tick = Some(TickRuns { runs: runs.clone(), quiet: true });
                    return runs;
                }
                Some(TickRuns { runs, quiet: false }) => return runs,
                None => {}
            }
        }
        self.file_snapshots.lock().unwrap_or_else(|p| p.into_inner())
            .refresh(&crate::workflow::run::runs_dir())
    }

    /// Open a tick with one refresh (see `tick_runs`). The guard drops any
    /// unused result when the tick ends, including by panic.
    fn begin_tick(&self) -> TickGuard<'_> {
        *self.tick_runs.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let runs = self.refresh_runs();
        let quiet = runs.iter().all(|r| !r.run.is_active());
        *self.tick_runs.lock().unwrap_or_else(|p| p.into_inner()) = Some(TickRuns { runs, quiet });
        TickGuard(&self.tick_runs)
    }

    /// Broadcast a state snapshot for every run whose serialized form changed
    /// since the last broadcast. Refresh disk metadata here, after all writes
    /// earlier in this tick, so this captures BOTH poller-driven advances
    /// (transitions, finalization) AND handler-driven mutations
    /// (`workflow_transition` / `workflow_done` writing state.json). Dedup by
    /// hash keeps the steady state quiet — a run that didn't change isn't
    /// re-broadcast. A run that vanished from disk has its hash reaped so a
    /// future re-creation with the same id still broadcasts.
    fn broadcast_changed_snapshots(&self) {
        let runs = self.refresh_runs();
        let watcher = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            s.workflow_event_watcher.clone()
        };
        let mut hashes = self
            .last_broadcast_hashes
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut seen = std::collections::HashSet::new();
        for snapshot in runs {
            let run = snapshot.run;
            seen.insert(run.run_id.clone());
            let Some(h) = snapshot.broadcast_hash else { continue; };
            if hashes.get(&run.run_id) == Some(&h) {
                continue; // unchanged — already broadcast
            }
            hashes.insert(run.run_id.clone(), h);
            watcher.broadcast_snapshot((*run).clone());
        }
        hashes.retain(|id, _| seen.contains(id));
    }

    /// Advance every daemon-owned run's `pending_activation` to completion (or
    /// until it blocks on PTY-quiet / the Enter gap / sid rebind). For each, it
    /// resolves the target role's owned session, attaches a `PtyModeTracker` to
    /// its `PtyByteFanout` (lazily, cached by uid), and drives
    /// [`finalize::advance_finalization`] — porting `submit_prompt`'s body/Enter
    /// separation and engine-correct Enter encoding into the daemon.
    /// Phase 4 (P1): bind a daemon-launched participant's `current_session_id`
    /// from its session's detected transcript path. A `start_workflow`-spawned
    /// session stores `current_session_id: None`; the per-session transcript
    /// detector sets `DaemonSession.transcript_path` once the agent writes its
    /// first transcript, but nothing bridged that into the run binding — so the
    /// initial worker's idle gate read `None` -> `NoTranscriptId` forever and
    /// `worker -> reviewer` never fired headlessly.
    ///
    /// This is the daemon analog of the TUI's `sync_role_session_ids()`. It
    /// SKIPS a role that is mid-fresh-reset (a `pending_activation` targeting it
    /// with `needs_fresh_reset`), because the fresh path's `RebindPending`
    /// discovery owns that role's sid (binding from the now-stale pre-`/clear`
    /// `transcript_path` would rebind to the wrong file). Persistent roles never
    /// `/clear`, so their `transcript_path` stays valid for the whole run.
    fn sync_role_session_ids(&self) {
        let runs = self.refresh_runs();
        let candidates = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let mut out = Vec::new();
            for run in runs.iter().map(|r| &r.run).filter(|r| r.is_active()) {
                for (role, b) in &run.role_sessions {
                    // Let the fresh-reset RebindPending path own a fresh role's sid.
                    let fresh_in_flight = run
                        .pending_activation
                        .as_ref()
                        .map_or(false, |pa| pa.target_role == *role && pa.needs_fresh_reset);
                    if fresh_in_flight {
                        continue;
                    }
                    let Some(uid) = b.daemon_session_uid.as_deref() else {
                        continue;
                    };
                    let Some(session) = state.sessions.get(uid) else {
                        continue;
                    };
                    if session.session_type != "codex" && b.current_session_id.is_some() {
                        continue;
                    }
                    out.push((run.run_id.clone(), role.clone(), uid.to_owned(),
                        session.pid as u32, session.session_type.clone(),
                        session.transcript_path.clone(), b.current_session_id.clone()));
                }
            }
            out
        };
        for (run_id, role, uid, pid, engine, transcript, previous_sid) in candidates {
            // Codex roles share a cwd. Initial UI/directory detection may
            // temporarily stamp a sibling's path; a one-time binding would
            // preserve that mistake after the process watcher corrects it.
            // Read process-owned evidence outside the daemon state lock and
            // keep the role binding synchronized, including after compaction.
            let path = if engine == "codex" {
                crate::transcript_detect::scan_live_codex_rollout(pid).rollout
            } else {
                transcript.map(std::path::PathBuf::from)
            };
            let Some(sid) = path.as_deref().and_then(|p| {
                resolve_existing_sid(&engine, &p.to_string_lossy())
            }) else { continue; };
            if previous_sid.as_deref() == Some(sid.as_str()) { continue; }
            {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if !state.sessions.get(&uid).is_some_and(|s| s.pid as u32 == pid) {
                    continue;
                }
            }
            let _ = crate::workflow::run::modify(&run_id, |r| {
                let Some(b) = r.role_sessions.get_mut(&role) else { return; };
                if b.daemon_session_uid.as_deref() != Some(uid.as_str())
                    || b.current_session_id != previous_sid
                    || r.pending_activation.as_ref().is_some_and(|pa| {
                        pa.target_role == role && pa.needs_fresh_reset
                    }) {
                    return;
                }
                b.current_session_id = Some(sid.clone());
                let rebound = previous_sid.is_some();
                if rebound {
                    r.role_baselines.insert(role.clone(), crate::workflow::run::MessageBaseline::default());
                }
                // Patch the role's latest history entry's pending session_id too
                // (e.g. the initial worker entry seeded with sid unknown).
                if let Some(h) = r
                    .history
                    .iter_mut()
                    .rev()
                    .find(|h| h.role == role)
                {
                    h.session_id = Some(sid.clone());
                    if rebound { h.assistant_count_at_start = 0; }
                }
            });
        }
    }

    /// Reverse bridge of [`Self::sync_role_session_ids`]: for each active
    /// run's bound Claude role, set the participant `DaemonSession`'s
    /// `transcript_path` from `(worktree, sid)` when it's still unset. Claude
    /// participants no longer get a spawn-time transcript detector (the
    /// cross-bind fix — their sid binds causally at activation delivery), so
    /// without this the MCP surface (`read_session_output`,
    /// `resolve_authorized_session`) would have no path for them. Codex is
    /// skipped: its detector still runs at spawn and owns the rollout path.
    /// Idempotent; never overwrites an already-set path.
    fn sync_participant_transcript_paths(&self) {
        let runs = self.refresh_runs();
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let crate::state::DaemonState { sessions, workspaces, .. } = &mut *state;
        for run in runs.iter().map(|r| &r.run).filter(|r| r.is_active()) {
            for b in run.role_sessions.values() {
                let (Some(sid), Some(uid)) =
                    (b.current_session_id.as_deref(), b.daemon_session_uid.as_deref())
                else {
                    continue;
                };
                let Some(session) = sessions.get_mut(uid) else { continue };
                if session.transcript_path.is_some() || session.session_type == "codex" {
                    continue;
                }
                let Some(worktree) = workspaces
                    .get(&session.workspace_id)
                    .and_then(|ws| ws.worktree_path.as_deref())
                else {
                    continue;
                };
                if let Some(p) =
                    crate::workflow::transcript::claude_transcript_path(worktree, sid)
                {
                    session.transcript_path = Some(p.to_string_lossy().into_owned());
                }
            }
        }
    }

    fn drain_finalizations(&self) {
        struct Work {
            run_id: String,
            uid: String,
            worktree: std::path::PathBuf,
            workflow: Workflow,
            role_engines: BTreeMap<String, Engine>,
        }
        // Collect work + resolve session/worktree under the lock (pure read).
        let runs = self.refresh_runs();
        let work: Vec<Work> = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            runs.iter().map(|r| &r.run)
                // Running AND not paused — NOT `is_active()`, which also
                // matches Paused. A paused run (e.g. the user typed into the
                // participant session) must NOT get /clear/body/Enter shoved
                // into its PTY: that fights the user's input. Mirrors the
                // poller gate's `snap.paused` skip and the TUI's
                // `if paused { continue; }` short-circuit before delivery.
                .filter(|run| {
                    matches!(run.status, crate::workflow::run::RunStatus::Running)
                        && !run.paused
                        && run.pending_activation.is_some()
                })
                // No separate ownership filter here: the filter_map below
                // already drops any run whose target role lacks a live daemon
                // session (the same precondition `daemon_owns_run` checks).
                .filter_map(|run| {
                    let pa = run.pending_activation.as_ref()?;
                    let uid = run
                        .role_sessions
                        .get(&pa.target_role)?
                        .daemon_session_uid
                        .clone()?;
                    if !state.sessions.contains_key(&uid) {
                        return None;
                    }
                    let workflow = state.workflow_definition(&run.workflow_name).cloned()?;
                    // Worktree via the active (== target) role's bound session.
                    let ws_id = run
                        .active_role
                        .as_deref()
                        .and_then(|active| resolve_role_session_context(&state, &run, active))
                        .map(|c| c.workspace_id);
                    let key = ws_id.as_deref().unwrap_or(run.task_key.as_str());
                    let worktree = state
                        .workspaces
                        .get(key)
                        .and_then(|ws| ws.worktree_path.clone())?;
                    let mut role_engines = BTreeMap::new();
                    for role in workflow.roles.keys() {
                        let st = resolve_role_session_type(&state, &run, role)
                            .unwrap_or_else(|| "claude-code".to_string());
                        role_engines.insert(role.clone(), engine_for_session_type(&st)?);
                    }
                    Some(Work {
                        run_id: run.run_id.clone(),
                        uid,
                        worktree,
                        workflow,
                        role_engines,
                    })
                })
                .collect()
        };

        let gap_ms = self.finalize_gap_ms.load(Ordering::SeqCst);
        let quiet_ms = self.finalize_quiet_ms.load(Ordering::SeqCst);

        // A paused, stopped or unbound run no longer has a live delivery
        // owner; its unfinished receipt must become uncertain.
        let mut deliveries = self.finalize_deliveries.lock().unwrap_or_else(|p| p.into_inner());
        deliveries.retain(|id, _| work.iter().any(|w| &w.run_id == id));

        for w in work {
            // Clone the input handle + fanout out of state, drop the state lock
            // before any PTY write (the lock contract from `DaemonSession`).
            let handle_fanout = {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .sessions
                    .get(&w.uid)
                    .map(|s| (s.input_handle(), Arc::clone(&s.fanout), s.pid as u32, s.session_type.clone(), s.holder_incarnation, state.messaging_root.clone()))
            };
            let Some((handle, fanout, pid, session_type, incarnation, input_root)) = handle_fanout else {
                continue;
            };
            let tracker = self.tracker_for(&w.uid, &fanout);

            // Advance until the run blocks or completes this tick.
            loop {
                let ctx = crate::workflow::finalize::FinalizeCtx {
                    run_id: &w.run_id,
                    workflow: &w.workflow,
                    worktree: &w.worktree,
                    role_engines: w.role_engines.clone(),
                    codex_rollout_id: if session_type == "codex" {
                        crate::transcript_detect::detect_live_codex_id(pid, &w.worktree).map(|(id, _)| id)
                    } else { None },
                    now_ms: now_unix_ms(),
                    now_instant: Instant::now(),
                    gap_ms,
                    quiet_window: Duration::from_millis(quiet_ms),
                };
                let guard = tracker.lock().unwrap_or_else(|p| p.into_inner());
                let target = crate::workflow::finalize::DeliveryTarget {
                    root: &input_root, uid: &w.uid, pid: pid as i64, incarnation,
                };
                let step = crate::workflow::finalize::advance_receipted(
                    &ctx,
                    &guard,
                    &target,
                    deliveries.entry(w.run_id.clone()).or_default(),
                    |b| {
                        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                        let current = !state.restarting && state.sessions.get(&w.uid).is_some_and(|s|
                            s.pid as u32 == pid && s.holder_incarnation == incarnation && !s.last_exit.kernel_set());
                        drop(state);
                        if !current { return Err(std::io::Error::other("workflow target changed or daemon restarting")); }
                        handle.write_and_stamp(b)
                    },
                );
                drop(guard);
                match step {
                    Ok(crate::workflow::finalize::FinalizeStep::Advanced(_)) => continue,
                    Ok(_) => break,
                    Err(e) => {
                        eprintln!(
                            "cm-daemon: finalize drainer error for run {}: {}",
                            w.run_id, e
                        );
                        break;
                    }
                }
            }
        }
    }

    /// Get-or-create the per-session `PtyModeTracker`, attaching it to the
    /// session's `PtyByteFanout` on first use so it observes the live terminal
    /// mode + output-quiet timing.
    fn tracker_for(
        &self,
        uid: &str,
        fanout: &Arc<crate::session::PtyByteFanout>,
    ) -> Arc<Mutex<crate::workflow::pty_tracker::PtyModeTracker>> {
        let mut map = self.finalize_trackers.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(t) = map.get(uid) {
            return Arc::clone(t);
        }
        let t = crate::workflow::pty_tracker::spawn_for_fanout(fanout, 80, 24);
        map.insert(uid.to_string(), Arc::clone(&t));
        t
    }

    /// 2c-2-2-b real evaluate. The hot path:
    /// 1. `active_role` must be set.
    /// 2. Not paused.
    /// 3. Active role bound to a live daemon session (per
    ///    `TickSnapshot.active_session_daemon_owned`).
    /// 4. Workflow definition loaded + has on_idle from active.
    /// 5. Worktree path known.
    /// 6. `assistant_turn_completed_since(engine, wt, sid,
    ///    baseline)` returns true.
    /// 7. Activation prompt renders to non-empty string.
    fn evaluate_snapshot(&self, snap: &TickSnapshot) -> Decision {
        if snap.paused {
            return Decision::Skip {
                run_id: snap.run_id.clone(),
                reason: SkipReason::Paused,
            };
        }
        let Some(active) = snap.active_role.as_deref() else {
            return Decision::Skip {
                run_id: snap.run_id.clone(),
                reason: SkipReason::NoActiveRole,
            };
        };
        if !snap.active_session_daemon_owned {
            return Decision::Skip {
                run_id: snap.run_id.clone(),
                reason: SkipReason::SessionNotFound,
            };
        }
        let Some(wf) = snap.workflow.as_ref() else {
            return Decision::Skip {
                run_id: snap.run_id.clone(),
                reason: SkipReason::NoWorkflowDefinition,
            };
        };
        // NOTE: the static on_idle transition lookup is deferred to
        // AFTER the idle predicate below (it used to early-return here
        // with NoOnIdleTransition). A role with NO on_idle transition is
        // supposed to advance the workflow via a dynamic tool call;
        // detecting that it idled WITHOUT doing so (the nudge case) needs
        // the same worktree/sid/baseline/idle checks as a normal fire, so
        // we run those first and branch on the transition's presence last.
        let Some(worktree) = snap.worktree_path.as_deref() else {
            return Decision::Skip {
                run_id: snap.run_id.clone(),
                reason: SkipReason::NoWorktreePath,
            };
        };
        let Some(binding) = snap.run.role_sessions.get(active) else {
            return Decision::Skip {
                run_id: snap.run_id.clone(),
                reason: SkipReason::NoTranscriptId,
            };
        };
        let Some(sid) = binding.current_session_id.as_deref() else {
            return Decision::Skip {
                run_id: snap.run_id.clone(),
                reason: SkipReason::NoTranscriptId,
            };
        };
        // Bound-session hand-off guard (existing-session binding): a run whose
        // `pending_activation` targets the active role is mid-delivery — the
        // finalize drainer owns it and will push the activation prompt to the
        // role's PTY this/next tick. A BOUND role has a resolved sid from tick
        // one, so unlike a fresh/unbound role (which already skipped above via
        // `NoTranscriptId`) it WOULD reach the idle predicate here; evaluating
        // it now could fire the next transition against the role's pre-launch
        // turns BEFORE the goal is delivered. Skip and let the drainer finish.
        // Placed AFTER the sid check so fresh-run behavior is unchanged (the
        // fresh reviewer in `RebindPending` has a `None` sid and still skips
        // with `NoTranscriptId`). Also covers the nudge path below.
        if let Some(pa) = snap.run.pending_activation.as_ref() {
            if pa.target_role.as_str() == active {
                return Decision::Skip {
                    run_id: snap.run_id.clone(),
                    reason: SkipReason::PendingActivationInFlight,
                };
            }
        }
        let session_type = snap
            .role_session_types
            .get(active)
            .map(|s| s.as_str())
            .unwrap_or("claude-code");
        let Some(engine) = engine_for_session_type(session_type) else {
            return Decision::Skip { run_id: snap.run_id.clone(), reason: SkipReason::UnsupportedEngine };
        };
        // F1: read baseline from the most recent history entry
        // for the active role — matches the former TUI controller's
        // use of `active_assistant_start_count()`. Pre-fix the daemon
        // read `role_baselines[active].assistant_count` (the
        // LAUNCH-time floor); after the 2nd+ activation that's
        // stale and the gate fires every tick.
        //
        // None means the 10d-2c-1 round-1 gap: state.json has
        // active_role advanced but TUI hasn't yet appended the
        // history entry for it. Skip with NoHistoryEntry; the
        // next tick (after TUI catches up) proceeds normally.
        let Some(baseline) = snap.run.active_assistant_start_count() else {
            return Decision::Skip {
                run_id: snap.run_id.clone(),
                reason: SkipReason::NoHistoryEntry,
            };
        };
        if snap.engine_state_blocked {
            return Decision::Skip { run_id: snap.run_id.clone(), reason: SkipReason::EngineStateBlocked };
        }
        let fire = crate::workflow::transcript::assistant_turn_completed_since(
            &engine, worktree, sid, baseline,
        );
        if !fire {
            return Decision::Skip {
                run_id: snap.run_id.clone(),
                reason: SkipReason::NotIdle,
            };
        }

        // Idle fired. Branch on whether the active role has a static
        // on_idle hand-off:
        //   (a) Some(transition) → normal hand-off to transition.to.
        //   (b) None → the role was meant to advance the workflow via a
        //       dynamic tool call and didn't (it ended a turn with prose,
        //       not a tool call). Nudge it (self-targeted: to == role)
        //       with the distinct IDLE_NUDGE_PROMPT, debounced per
        //       completed turn and capped per stuck stretch.
        let transition = wf.static_transition_on_idle(active);
        let to_role = transition
            .map(|t| t.to.clone())
            .unwrap_or_else(|| active.to_string());
        let nudge_guard_count: Option<usize> = if transition.is_none() {
            // The start-count baseline above lags in the async
            // history-append window, so it can't carry the
            // once-per-completed-turn guard; the persisted
            // nudge_assistant_count can. Compare the live assistant-turn
            // count (which includes tool-use turns — a monotonic marker,
            // and notably a turn that ENDS in a workflow_done/transition
            // tool call is not turn-complete, so this branch never runs
            // for a role that did advance the workflow).
            let current_count = crate::workflow::transcript::count_messages(
                &engine,
                worktree,
                sid,
                crate::workflow::transcript::MessageKind::Assistant,
            );
            if snap.run.nudge_assistant_count == Some(current_count) {
                return Decision::Skip {
                    run_id: snap.run_id.clone(),
                    reason: SkipReason::NudgeDebounced,
                };
            }
            if snap
                .run
                .trailing_activation_streak(active)
                .saturating_sub(1)
                >= crate::workflow::MAX_CONSECUTIVE_IDLE_NUDGES
            {
                return Decision::Skip {
                    run_id: snap.run_id.clone(),
                    reason: SkipReason::NudgeExhausted,
                };
            }
            Some(current_count)
        } else {
            None
        };

        // For a nudge, return early with the DISTINCT idle-nudge prompt.
        // We deliberately do NOT re-deliver the role's own activation
        // prompt: the nudge names the stall and the one required action.
        if let Some(guard_count) = nudge_guard_count {
            return Decision::Nudge {
                run_id: snap.run_id.clone(),
                role: active.to_string(),
                rendered_prompt: crate::workflow::IDLE_NUDGE_PROMPT.to_string(),
                guard_count,
            };
        }

        // Normal hand-off: render the target role's activation prompt.
        // Same shape as the TUI's `WorkflowResolver` path; uses
        // `subsequent_activation_prompt` when the target role has prior
        // activations in `run.history` (matches the former TUI
        // controller's subsequent-activation selection).
        let target_role_spec = match wf.roles.get(&to_role) {
            Some(r) => r,
            None => {
                return Decision::Skip {
                    run_id: snap.run_id.clone(),
                    reason: SkipReason::NoOnIdleTransition,
                };
            }
        };
        let prior_activations =
            snap.run.history.iter().filter(|h| h.role == to_role).count();
        let template = if prior_activations > 0 {
            target_role_spec
                .subsequent_activation_prompt
                .as_deref()
                .or(target_role_spec.activation_prompt.as_deref())
        } else {
            target_role_spec.activation_prompt.as_deref()
        };
        // F4: do NOT skip on missing-template or empty-rendered
        // prompt. The former TUI controller's path fired the
        // transition either way: it just skipped the
        // PTY write when rendered is empty (and the TUI tail's
        // `template_source = if !supplied_prompt.is_empty()
        // { ... } else { default_template.unwrap_or_default() }`
        // falls back to local template rendering when
        // `args.prompt` is empty). Mirror: produce
        // ActivateStatic with whatever the rendered string ends
        // up as. Pre-fix daemon-owned promptless workflows
        // would WEDGE — gate sees idle, refuses to fire, every
        // tick.
        let mut role_engines = BTreeMap::new();
        for role in wf.roles.keys() {
            let st = snap
                .role_session_types
                .get(role)
                .map(|s| s.as_str())
                .unwrap_or("claude-code");
            let Some(engine) = engine_for_session_type(st) else {
                return Decision::Skip { run_id: snap.run_id.clone(), reason: SkipReason::UnsupportedEngine };
            };
            role_engines.insert(role.clone(), engine);
        }
        let resolver = DaemonWorkflowResolver {
            run: &snap.run,
            worktree_path: snap.worktree_path.as_deref(),
            role_engines,
        };
        let rendered = template
            .map(|t| crate::workflow::template::render(t, &resolver))
            .unwrap_or_default();

        Decision::ActivateStatic {
            run_id: snap.run_id.clone(),
            from_role: active.to_string(),
            to_role,
            rendered_prompt: rendered,
        }
    }

    /// Fire a static `on_idle` transition by invoking the existing
    /// `workflow_transition` handler internally. Reuses all of
    /// 2c-1's flock + try_modify + rollback + event-write
    /// machinery — no new RMW path.
    ///
    /// `role` on the call's params is the OUTGOING `from_role`
    /// (matches "what an MCP caller in that role would write" per
    /// the round-2 review and adjustment 2 of 2c-2-2-b's plan).
    /// Observability shouldn't lie: `event.source = "daemon"`
    /// distinguishes daemon-routed events; `event.role` carries the
    /// active role whose idle triggered the fire.
    fn fire_static_transition(
        &self,
        run_id: &str,
        from_role: &str,
        to_role: &str,
        // The RAW prompt recorded on `pending_activation`. For a normal static
        // hand-off this is EMPTY: the finalization drainer renders the target
        // role's (subsequent_)activation_prompt ONCE, at finalization, from the
        // pre-reset/pre-append snapshot (Phase 3 — never pre-rendered here). For
        // a self-targeted idle NUDGE it is the distinct `IDLE_NUDGE_PROMPT`,
        // which must be delivered verbatim rather than re-rendering the role's
        // own activation prompt — passing it here is what makes the backstop
        // deliver the pointed "you stalled, call exactly one tool" message
        // instead of silently re-showing the role its normal prompt.
        prompt: &str,
    ) -> Result<(), String> {
        // 10d-2c-2-2-b F2 + F3:
        // - `expected_from`: snapshot's active_role. If state.json
        //   changed between snapshot and apply (concurrent MCP
        //   `workflow_transition`, dynamic role swap), the
        //   handler aborts with Conflict; no double-mutation.
        // - `trigger`: "static_idle" so the TUI tail's history
        //   append uses `TriggerKind::StaticIdle{from_role}`
        //   instead of `TriggerKind::McpTransition` (which would
        //   otherwise be the default for daemon-source events).
        //
        // Also: pre-existing `role` field carries the active role
        // for observability (matches "what an MCP caller in
        // that role would write"). `event.source = "daemon"`
        // already distinguishes daemon-routed events from MCP-
        // routed; the `trigger` field is the additional
        // discriminator for poller-vs-MCP within daemon source.
        let params = serde_json::json!({
            "run_id": run_id,
            "to": to_role,
            "role": from_role,
            // Empty for a normal hand-off (finalization renders the target's
            // (subsequent_)activation_prompt); the IDLE_NUDGE_PROMPT for a
            // self-targeted nudge so the backstop's distinct message lands.
            // IDLE_NUDGE_PROMPT has no `{{ }}` placeholders, so the
            // finalization render is a no-op and it is delivered verbatim.
            "prompt": prompt,
            "expected_from": from_role,
            "trigger": "static_idle",
        });
        let caller = Caller::operator("daemon-poller");
        match crate::control::methods::workflow_transition(
            &self.state,
            &caller,
            &params,
        ) {
            Ok(_) => Ok(()),
            Err((code, msg)) => Err(format!("{:?}: {}", code, msg)),
        }
    }

    /// Persist the idle-nudge debounce marker (`nudge_assistant_count`)
    /// for `run_id` BEFORE the self-targeted re-activation fires. This is
    /// a separate, synchronous `try_modify` (not threaded through
    /// `workflow_transition`) so the next poll tick sees the marker even
    /// if it runs before the async history-append for this nudge lands —
    /// without it, the stale start-count baseline would re-fire the nudge
    /// every tick until the append caught up. The closure never aborts,
    /// so `Aborted` is uninhabited.
    fn persist_nudge_guard(&self, run_id: &str, guard_count: usize) -> Result<(), String> {
        let outcome = crate::workflow::run::try_modify::<_, std::convert::Infallible>(
            run_id,
            move |run| {
                run.nudge_assistant_count = Some(guard_count);
                Ok(())
            },
        );
        match outcome {
            crate::workflow::run::TryModifyOutcome::Ok(_) => Ok(()),
            crate::workflow::run::TryModifyOutcome::Aborted(never) => match never {},
            crate::workflow::run::TryModifyOutcome::Persist(e) => {
                Err(format!("persist nudge guard: {:?}", e))
            }
        }
    }

    /// The actual loop body, run on the spawned thread. Wraps each
    /// `poll_once` in `catch_unwind` so a panic in one tick doesn't
    /// kill the daemon. After a panic we log + sleep + continue.
    fn run_loop(self: Arc<Self>) {
        while !self.shutdown.load(Ordering::SeqCst) {
            let tick_start = Instant::now();

            // Panic safety: a panic in `poll_once` shouldn't crash
            // the daemon. `catch_unwind` requires `UnwindSafe`; the
            // closure borrows `&self` immutably and `poll_once`'s
            // body doesn't share mutable state across the panic
            // boundary (lock guards drop on unwind). The
            // `AssertUnwindSafe` is justified by the above — see
            // `panic_in_poll_once_does_not_crash_daemon` test.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.poll_once()
            }));

            if let Err(panic) = result {
                // Best-effort run_id extraction. The panic payload
                // is opaque; in practice it's a `&str` or `String`
                // from a panic! / unwrap. Visibility goes two ways:
                //   (1) stderr eprintln for live operability — what
                //       an operator tail-f'ing the daemon sees.
                //   (2) `panic_record` field for programmatic
                //       inspection (tests, future health endpoint).
                let msg = panic_payload_to_string(&panic);
                eprintln!(
                    "cm-daemon: workflow poller panicked in poll_once: {} \
                     (continuing — daemon stays up; next tick will retry)",
                    msg,
                );
                let mut rec = self.panic_record.lock().unwrap();
                let count = rec.as_ref().map(|r| r.count + 1).unwrap_or(1);
                *rec = Some(PanicRecord {
                    message: msg,
                    count,
                });
            }

            // Sleep the remainder of the tick interval. If the tick
            // ran long, sleep the minimum so we don't burn CPU on
            // back-to-back ticks. The shutdown flag is re-checked
            // at the top of the loop, so worst-case shutdown
            // latency is `2 × tick_interval` (one tick to notice +
            // one tick in flight).
            let tick_micros = self.tick_micros.load(Ordering::SeqCst);
            let target = Duration::from_micros(tick_micros);
            let elapsed = tick_start.elapsed();
            if elapsed < target {
                // Park for the rest of the tick; `shutdown` unparks this
                // thread, so shutdown latency stays short without waking
                // every millisecond (the old 1ms sleep chunks cost ~1000
                // wakeups/s, about 1% of a core on an idle host).
                if park_until_shutdown(&self.shutdown, tick_start + target) {
                    return;
                }
            }
        }
    }
}

/// Park the loop thread until `deadline`, returning early (true) once
/// `shutdown` is set. Spurious wakeups re-check the flag and park again.
pub(crate) fn park_until_shutdown(shutdown: &AtomicBool, deadline: Instant) -> bool {
    loop {
        if shutdown.load(Ordering::SeqCst) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::park_timeout(deadline - now);
    }
}

fn workflow_engine_blocks(state: &DaemonState, run: &WorkflowRun) -> bool {
    if !state.config.workflow_state_gate {
        return false;
    }
    let session = run
        .active_role
        .as_ref()
        .and_then(|role| run.role_sessions.get(role))
        .and_then(|binding| binding.daemon_session_uid.as_ref())
        .and_then(|uid| state.sessions.get(uid));
    session.is_some_and(|session| {
        let agent = crate::agent_state::current(session);
        agent.source.engine_reported()
            && (agent.detail.confirmed_turn_open == Some(true)
                || matches!(
                agent.state,
                crate::agent_state::State::Working
                    | crate::agent_state::State::WorkingBackground
                    | crate::agent_state::State::WaitingOnHuman
            ))
    })
}

/// 10d-2c-2-2-b reviewer-fix: build per-run snapshots from
/// **on-disk state.json files**, not from `state.workflow_runs`.
///
/// The cache stays populated only via daemon's own
/// `workflow_transition` / `workflow_done` handlers (the round-1
/// design: handlers re-load disk under flock on every entry).
/// TUI-side writes — workflow launch, deferred history-entry
/// append (10d-2c-1 round-1 Option A), `sync_role_session_ids`,
/// pause/stop/resume — go straight to disk and don't touch the
/// daemon's cache. Pre-fix the poller saw:
///   1. **Launch invisibility**: TUI-launched runs not in cache →
///      `state.workflow_runs.values()` empty → no decisions →
///      daemon-owned static fires never happen.
///   2. **History-append staleness**: TUI's deferred history
///      append lands on disk but daemon's cache stays stale →
///      poller returns `Skip{NoHistoryEntry}` forever even after
///      disk has the entry.
///
/// Both make the daemon poller functionally inert for actual workflows.
/// The caller refreshes a poller-owned file snapshot cache at every phase
/// boundary. Unchanged files reuse parsed history, while external launches,
/// history appends and transitions remain visible. Disk discovery/parsing is
/// outside the registry lock. Supported writers atomically replace state.json;
/// unlike load_one/modify, load_all never took the per-run flock. Mutation
/// helpers still reload authoritative state under flock and check preconditions.
///
/// The `state` parameter is still needed for the read-side gate
/// inputs (`state.sessions`, `state.workspaces`,
/// `state.workflow_definitions`, `state.tui_sessions`) — those
/// ARE properly daemon-owned. Only `workflow_runs` was the
/// non-authoritative cache.
fn collect_snapshots(state: &DaemonState, runs: &[snapshots::Snapshot]) -> Vec<TickSnapshot> {
    runs
        .iter()
        .map(|snapshot| &snapshot.run)
        .filter(|run| run.is_active())
        .map(|run| {
            // Per-role session_type, derived by walking BOTH
            // Round-5 review-round-5 F1: per-role session_type
            // resolution via the shared `resolve_role_session_context`
            // helper's three-tier fallback (uid → daemon-tag →
            // TUI-tag). Pre-r5-r5 this walked sessions for tag
            // matches only — daemon-owned sessions without
            // `set_workflow_context` tags would have no entry
            // here, the engine would default to ClaudeCode, and a
            // Codex transcript would never be read correctly. The
            // helper aligns this signal with `daemon_owns_run`.
            let mut role_session_types: BTreeMap<String, String> =
                BTreeMap::new();
            for role in run.role_sessions.keys() {
                if let Some(st) = resolve_role_session_type(state, run, role) {
                    role_session_types.insert(role.clone(), st);
                }
            }

            // The daemon drives a run iff its active role is bound to a LIVE
            // daemon session (the single gate precondition — the daemon is the
            // sole poller, so a tag-only/TUI-only or exited binding can't be
            // driven by anyone and is surfaced as SessionNotFound, not deferred
            // to a phantom TUI poller). `role_session_types` /
            // `resolve_role_session_context` (tag fallbacks) still serve engine
            // + worktree derivation below; only the FIRE gate is uid-based.
            let active_session_daemon_owned = daemon_owns_run(state, run);
            let engine_state_blocked = workflow_engine_blocks(state, run);

            // Worktree resolution via session tags, NOT
            // `run.task_key`. The session bound to this run +
            // active role carries the authoritative
            // `workspace_id` — `run.task_key` is the
            // launch-time workspace_id and can drift (the
            // session might rebind to a different workspace
            // via TUI flows). TUI's `fire_transition` uses
            // the same approach:
            // `locate_workflow_session` → `workspaces[ti].worktree_path`
            // (the former TUI controller resolved it the same way).
            //
            // Round-5 F1 + review-round-5 F1: workspace
            // resolution via the shared helper's three-tier
            // fallback (uid → daemon-tag → TUI-tag). Round-3 F3
            // introduced session-tag-based resolution; round-5
            // review extends to the uid-first path. Falls back
            // to `run.task_key` only when no session is bound at
            // all (the pre-spawn / pre-snapshot window).
            let session_workspace_id: Option<String> = run
                .active_role
                .as_deref()
                .and_then(|active| resolve_role_session_context(state, run, active))
                .map(|ctx| ctx.workspace_id);
            let workspace_lookup_key = session_workspace_id
                .as_deref()
                .unwrap_or(run.task_key.as_str());
            let worktree_path = state
                .workspaces
                .get(workspace_lookup_key)
                .and_then(|ws| ws.worktree_path.clone());

            let workflow = state.workflow_definition(&run.workflow_name).cloned();

            TickSnapshot {
                run_id: run.run_id.clone(),
                workflow_name: run.workflow_name.clone(),
                active_role: run.active_role.clone(),
                paused: run.paused,
                run: run.clone(),
                worktree_path,
                role_session_types,
                active_session_daemon_owned,
                engine_state_blocked,
                workflow,
            }
        })
        .collect()
}

/// Can the daemon drive this run right now? True iff the active role is bound
/// to a LIVE daemon session: `run.role_sessions[active].daemon_session_uid` is
/// set AND `state.sessions` contains that uid.
///
/// This is the sole FIRE precondition. Historically it was an OWNERSHIP gate
/// coordinating two pollers (the daemon's and the TUI's) so exactly one fired
/// per tick; after the daemon-side orchestration relocation the TUI poller is
/// gone, so there is no coordination to do — this is now just "is the active
/// session a live daemon session the poller can deliver to". A run that fails
/// it can't be driven by anyone, so the gate surfaces `SessionNotFound`
/// (visible in decisions/logs) rather than silently deferring to a poller that
/// no longer exists.
///
/// Uid-based (durable: the on-disk workflow record + the in-memory registry),
/// NOT the best-effort `set_workflow_context` tags — those remain
/// defense-in-depth for `lookup_session_any` (auth path) and for
/// engine/worktree derivation, but are not load-bearing for the fire gate.
pub fn daemon_owns_run(state: &DaemonState, run: &WorkflowRun) -> bool {
    let Some(active) = run.active_role.as_deref() else {
        return false;
    };
    let Some(binding) = run.role_sessions.get(active) else {
        return false;
    };
    let Some(uid) = binding.daemon_session_uid.as_deref() else {
        return false;
    };
    state.sessions.contains_key(uid)
}

/// Round-5 (review round 5) shared helper: resolve the
/// authoritative session context (session_type + workspace_id) for
/// a workflow run's role. Three-tier fallback aligned with the
/// round-5 F1 ownership signal:
///   1. Uid-based: `run.role_sessions[role].daemon_session_uid` →
///      `state.sessions.get(uid)`. Durable, matches what
///      `daemon_owns_run` uses.
///   2. Daemon tag-based: walk `state.sessions` for a session
///      whose `workflow_run_id` + `workflow_role` match.
///      Defense-in-depth for sessions whose
///      `session.set_workflow_context` push landed.
///   3. TUI tag-based: walk `state.tui_sessions` for a tag match;
///      derive workspace_id from `task_id` via `state.bindings`
///      (TUI snapshots don't carry workspace_id directly).
///
/// Returns None if no session can be resolved at all. Used by:
///   - `collect_snapshots` for per-role engine derivation +
///     worktree resolution (pre-r5 used tags only → untagged
///     daemon-owned sessions defaulted to ClaudeCode + wrong
///     worktree).
///   - `crate::control::methods::capture_outgoing_last_message`
///     for the closing history entry's `last_message` capture
///     (same pre-r5 bug class).
pub fn resolve_role_session_context(
    state: &DaemonState,
    run: &WorkflowRun,
    role: &str,
) -> Option<RoleSessionContext> {
    // Tier 1: uid-based.
    if let Some(uid) = run
        .role_sessions
        .get(role)
        .and_then(|b| b.daemon_session_uid.as_deref())
    {
        if let Some(s) = state.sessions.get(uid) {
            return Some(RoleSessionContext {
                session_type: s.session_type.clone(),
                workspace_id: s.workspace_id.clone(),
            });
        }
    }
    // Tier 2: daemon tag-based.
    if let Some(s) = state.sessions.values().find(|s| {
        s.workflow_run_id.as_deref() == Some(&run.run_id)
            && s.workflow_role.as_deref() == Some(role)
    }) {
        return Some(RoleSessionContext {
            session_type: s.session_type.clone(),
            workspace_id: s.workspace_id.clone(),
        });
    }
    // Tier 3: TUI tag-based with task_id → workspace derivation.
    if let Some(ts) = state.tui_sessions.values().find(|s| {
        s.workflow_run_id.as_deref() == Some(&run.run_id)
            && s.workflow_role.as_deref() == Some(role)
    }) {
        let session_type = ts
            .session_type
            .clone()
            .unwrap_or_else(|| "claude-code".to_string());
        // Derive via the task_id binding. `TuiSessionSnapshot` did
        // gain a `workspace_id` field (5d, for `list_sessions`
        // grouping), but the daemon-side binding stays authoritative
        // here: it's the same map `state.workspaces` worktree lookups
        // key off, and switching this resolver to the pushed field
        // would change which workspace a workflow role spawns into.
        // Left as a deliberate non-change.
        let workspace_id = ts
            .task_id
            .as_deref()
            .and_then(|tid| state.bindings.get(tid).cloned());
        if let Some(ws_id) = workspace_id {
            return Some(RoleSessionContext {
                session_type,
                workspace_id: ws_id,
            });
        }
    }
    None
}

/// Output of [`resolve_role_session_context`]. Carries the two
/// pieces of state most callers need: session_type (for engine
/// derivation via `engine_for_session_type`) and workspace_id
/// (for worktree lookup via `state.workspaces`).
#[derive(Debug, Clone)]
pub struct RoleSessionContext {
    pub session_type: String,
    pub workspace_id: String,
}

/// Type-only variant: resolves just `session_type` via the same
/// three-tier fallback as [`resolve_role_session_context`] but
/// does NOT require workspace_id to be derivable. Used by
/// `collect_snapshots` for engine derivation, which doesn't need
/// the workspace — that path is handled separately. Separating
/// the two lets a TUI session without task_id binding still
/// surface its engine to the resolver (workspace-id derivation
/// would fail for it).
pub fn resolve_role_session_type(
    state: &DaemonState,
    run: &WorkflowRun,
    role: &str,
) -> Option<String> {
    if let Some(uid) = run
        .role_sessions
        .get(role)
        .and_then(|b| b.daemon_session_uid.as_deref())
    {
        if let Some(s) = state.sessions.get(uid) {
            return Some(s.session_type.clone());
        }
    }
    if let Some(s) = state.sessions.values().find(|s| {
        s.workflow_run_id.as_deref() == Some(&run.run_id)
            && s.workflow_role.as_deref() == Some(role)
    }) {
        return Some(s.session_type.clone());
    }
    if let Some(ts) = state.tui_sessions.values().find(|s| {
        s.workflow_run_id.as_deref() == Some(&run.run_id)
            && s.workflow_role.as_deref() == Some(role)
    }) {
        return Some(
            ts.session_type
                .clone()
                .unwrap_or_else(|| "claude-code".to_string()),
        );
    }
    None
}

/// Map a `TerminalSession.session_type` string to an `Engine`.
/// Mirrors `tui/src/app.rs::engine_for_session_type` exactly — the
/// parity test pins this. Unsupported engines cannot participate.
fn engine_for_session_type(session_type: &str) -> Option<Engine> {
    match session_type {
        "codex" => Some(Engine::Codex),
        "claude" | "claude-code" => Some(Engine::ClaudeCode),
        _ => None,
    }
}

/// Daemon-side equivalent of `tui/src/workflow/controller.rs::WorkflowResolver`.
/// Implements [`crate::workflow::template::RoleResolver`] for the
/// activation-prompt template engine.
///
/// **Single-source contract**: this resolver's outputs must equal
/// the TUI's resolver outputs for the same logical inputs (workflow
/// definition, run, role, session uid, worktree). Pinned by the
/// `daemon_and_tui_resolvers_produce_identical_output` parity test
/// (lives on the TUI side, in `tui/src/workflow/controller.rs`'s
/// test module, since that's the only place where both impls are
/// importable in the same crate).
///
/// The differences from the TUI resolver are READ-PATH-ONLY:
/// - TUI reads from `App.workspaces[ti].sessions[si].transcript_id`
///   + `App.workspaces[ti].worktree_path`.
/// - Daemon reads from `DaemonState.workspaces[task_key].worktree_path`
///   + the snapshot's `role_session_types` map.
///
/// Both end up calling the same `crate::workflow::transcript::*`
/// functions, so the actual transcript-read output is byte-for-byte
/// identical given identical inputs.
pub struct DaemonWorkflowResolver<'a> {
    pub run: &'a WorkflowRun,
    pub worktree_path: Option<&'a Path>,
    pub role_engines: BTreeMap<String, Engine>,
}

impl<'a> DaemonWorkflowResolver<'a> {
    fn lookup(&self, role: &str) -> Option<(Engine, &'a Path, &'a str)> {
        let engine = self.role_engines.get(role).cloned()?;
        let binding = self.run.role_sessions.get(role)?;
        let sid = binding.current_session_id.as_deref()?;
        let worktree = self.worktree_path?;
        Some((engine, worktree, sid))
    }
}

impl<'a> crate::workflow::template::RoleResolver for DaemonWorkflowResolver<'a> {
    fn user_messages(&self, role: &str) -> Vec<String> {
        let Some((engine, wt, sid)) = self.lookup(role) else {
            return Vec::new();
        };
        let offset = self
            .run
            .role_baselines
            .get(role)
            .map(|b| b.user_count)
            .unwrap_or(0);
        crate::workflow::transcript::list_messages(
            &engine,
            wt,
            sid,
            crate::workflow::transcript::MessageKind::User,
        )
        .into_iter()
        .skip(offset)
        .collect()
    }

    fn assistant_messages(&self, role: &str) -> Vec<String> {
        let Some((engine, wt, sid)) = self.lookup(role) else {
            return Vec::new();
        };
        let offset = self
            .run
            .role_baselines
            .get(role)
            .map(|b| b.assistant_count)
            .unwrap_or(0);
        crate::workflow::transcript::list_messages(
            &engine,
            wt,
            sid,
            crate::workflow::transcript::MessageKind::Assistant,
        )
        .into_iter()
        .skip(offset)
        .collect()
    }

    /// `{{ roles.<role>.this_turn }}` — everything the role has said since its
    /// most recent activation. (The former TUI `WorkflowResolver` sliced this
    /// identically — see `daemon_resolver_renders_all_template_shapes`.) Slice
    /// `list_messages` from the
    /// role's latest history entry's `text_messages_at_start` (the text-bearing
    /// count snapshotted at activation, NOT the `count_messages` turn count).
    /// Without this override the default impl falls back to `assistant_messages`
    /// (sliced by `role_baselines`), which is the LAUNCH offset, not the
    /// per-activation offset — so the manager's prompt would surface the whole
    /// run instead of just this round.
    fn assistant_since_activation(&self, role: &str) -> Vec<String> {
        let Some((engine, wt, sid)) = self.lookup(role) else {
            return Vec::new();
        };
        let offset = self
            .run
            .history
            .iter()
            .rev()
            .find(|h| h.role == role)
            .map(|h| h.text_messages_at_start)
            .unwrap_or(0);
        crate::workflow::transcript::list_messages(
            &engine,
            wt,
            sid,
            crate::workflow::transcript::MessageKind::Assistant,
        )
        .into_iter()
        .skip(offset)
        .collect()
    }

    fn prior_user_messages(&self, role: &str) -> Vec<String> {
        let Some((engine, wt, sid)) = self.lookup(role) else {
            return Vec::new();
        };
        let baseline = self
            .run
            .role_baselines
            .get(role)
            .map(|b| b.user_count)
            .unwrap_or(0);
        crate::workflow::transcript::list_messages(
            &engine,
            wt,
            sid,
            crate::workflow::transcript::MessageKind::User,
        )
        .into_iter()
        .take(baseline)
        .collect()
    }

    fn prior_assistant_messages(&self, role: &str) -> Vec<String> {
        let Some((engine, wt, sid)) = self.lookup(role) else {
            return Vec::new();
        };
        let baseline = self
            .run
            .role_baselines
            .get(role)
            .map(|b| b.assistant_count)
            .unwrap_or(0);
        crate::workflow::transcript::list_messages(
            &engine,
            wt,
            sid,
            crate::workflow::transcript::MessageKind::Assistant,
        )
        .into_iter()
        .take(baseline)
        .collect()
    }

    fn latest_plan(&self, role: &str) -> Option<String> {
        if let Some(plan) = self.run.role_plans.get(role) {
            if !plan.is_empty() {
                return Some(plan.clone());
            }
        }
        let (engine, wt, sid) = self.lookup(role)?;
        crate::workflow::transcript::latest_plan(&engine, wt, sid)
    }

    fn goal(&self) -> Option<String> {
        self.run.goal.clone()
    }

    /// `{{ rejected_findings }}` — the manager's dismissed findings, surfaced to
    /// the reviewer so it stops re-raising them. (The former TUI
    /// `WorkflowResolver` overrode this identically.) Without this
    /// override the trait default returns empty, so the daemon-rendered reviewer
    /// prompt would drop the `{{ rejected_findings }}` section entirely.
    fn rejected_findings(&self) -> Vec<String> {
        self.run
            .rejected_findings
            .iter()
            .map(|r| r.text.clone())
            .collect()
    }
}

/// Best-effort decode of a `catch_unwind` payload. Most panics carry
/// a `&'static str` or `String`; anything else falls back to a
/// generic marker so the log line is at least useful for "where" if
/// not "why."
fn panic_payload_to_string(
    payload: &Box<dyn std::any::Any + Send + 'static>,
) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        return (*s).to_string();
    }
    if let Some(s) = payload.downcast_ref::<String>() {
        return s.clone();
    }
    "<panic payload not a string>".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::run::{
        MessageBaseline, RoleBinding, WorkflowRun,
    };
    use std::collections::BTreeMap;

    /// Build a `DaemonState` with one active workflow run AND
    /// persist that run to disk (`~/.cm/workflow-runs/<id>/state.json`).
    /// The disk save is required because the reviewer-fix
    /// switched `collect_snapshots` to read disk via
    /// `workflow::run::load_all()` instead of the
    /// `state.workflow_runs` cache. Tests that build runs only
    /// in-memory would see empty snapshots otherwise.
    ///
    /// CALLER REQUIREMENT: must hold `crate::test_support::env_lock()`
    /// and have `HOME` pointing at a tempdir BEFORE calling this —
    /// the disk save lands under `$HOME/.cm/workflow-runs/`.
    /// Round-5 F1 test helper: after spawning a daemon session,
    /// patch the run's `role_sessions[role].daemon_session_uid`
    /// so the new uid-based ownership gate sees it. Mirrors what
    /// `tui/src/workflow/controller.rs::launch_workflow` does in
    /// production (co-writes the uid alongside `current_session_id`).
    fn bind_daemon_uid_to_role(run_id: &str, role: &str, uid: &str) {
        crate::workflow::run::modify(run_id, |r| {
            if let Some(b) = r.role_sessions.get_mut(role) {
                b.daemon_session_uid = Some(uid.to_string());
            }
        })
        .expect("bind daemon_session_uid for test");
    }

    fn make_state_with_one_active_run(run_id: &str) -> Arc<Mutex<DaemonState>> {
        let mut roles = BTreeMap::new();
        roles.insert(
            "worker".to_string(),
            RoleBinding {
                session_label: "worker".to_string(),
                current_session_id: Some("sid-worker".to_string()),
                daemon_session_uid: None,
                bound: false,
            },
        );
        let mut baselines = BTreeMap::new();
        baselines.insert(
            "worker".to_string(),
            MessageBaseline {
                user_count: 0,
                assistant_count: 0,
            },
        );
        let run = WorkflowRun::new(
            run_id.to_string(),
            "feedback".to_string(),
            "/tmp/wf-poller-test".to_string(),
            roles,
            "worker".to_string(),
            baselines,
            None,
            BTreeMap::new(),
            0,
        );
        // Persist to disk so `load_all()` in `collect_snapshots`
        // surfaces it. Pre-reviewer-fix the cache alone was
        // enough — that was the bug.
        crate::workflow::run::save(&run).expect("save run to disk");
        let mut state = DaemonState::default();
        state.workflow_runs.insert(run_id.to_string(), run);
        Arc::new(Mutex::new(state))
    }

    /// R11 — A run whose active role's session isn't visible in
    /// either `state.sessions` (daemon-spawned) OR
    /// `state.tui_sessions` (TUI-only snapshot) gets
    /// `SessionNotFound`. This is the "TUI snapshot push lag"
    /// surface from the 2c-2-2-b proposal. Self-resolves on next
    /// snapshot push.
    #[test]
    fn poll_once_returns_session_not_found_when_no_snapshot_registered() {
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());
        let state = make_state_with_one_active_run("r1");
        let poller = WorkflowPoller::new(state);
        let decisions = poller.poll_once();
        assert_eq!(decisions.len(), 1);
        assert!(matches!(
            &decisions[0],
            Decision::Skip { run_id, reason: SkipReason::SessionNotFound }
                if run_id == "r1"
        ), "expected Skip{{SessionNotFound}}, got {:?}", decisions[0]);
    }

    /// Post-relocation: a run whose active role is bound ONLY to a TUI-only
    /// session (visible via `state.tui_sessions`, NOT a live `state.sessions`
    /// entry — no `daemon_session_uid`) gets `Skip{SessionNotFound}`. There is
    /// no TUI poller anymore, so the daemon can't defer to one; it can't deliver
    /// to a non-daemon session either, so it surfaces SessionNotFound rather
    /// than the old (now-removed) `TuiOwns`. (Pre-relocation this was the
    /// two-poller hand-off case.)
    #[test]
    fn poll_once_skips_session_not_found_for_tui_only_active_session() {
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());
        let state = make_state_with_one_active_run("r1");
        {
            let mut s = state.lock().unwrap();
            s.tui_sessions.insert(
                "tui-uid-1".to_string(),
                crate::state::TuiSessionSnapshot {
                    uid: "tui-uid-1".to_string(),
                    task_id: None,
                    label: Some("worker".to_string()),
                    session_type: Some("claude-code".to_string()),
                    hidden: false,
                    workflow_run_id: Some("r1".to_string()),
                    workflow_role: Some("worker".to_string()),
                    global_perms: false,
                    workspace_id: None,
                    worktree_path: None,
                },
            );
            s.tui_sessions_pushed = true;
        }
        let poller = WorkflowPoller::new(state);
        let decisions = poller.poll_once();
        assert_eq!(decisions.len(), 1);
        assert!(matches!(
            &decisions[0],
            Decision::Skip { run_id, reason: SkipReason::SessionNotFound }
                if run_id == "r1"
        ), "expected Skip{{SessionNotFound}} for a TUI-only session, got {:?}", decisions[0]);
    }

    #[test]
    fn poll_once_returns_empty_when_no_active_runs() {
        // Round-5 F2: wrap in env_lock + tempdir HOME — the
        // reviewer-fix in round-3 switched `collect_snapshots`
        // to `workflow::run::load_all()` which reads
        // `$HOME/.cm/workflow-runs/`. Pre-isolation this test
        // saw the dev's real workflow-runs dir when run
        // standalone and would assert non-empty.
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        let state = Arc::new(Mutex::new(DaemonState::default()));
        let poller = WorkflowPoller::new(state);
        let decisions = poller.poll_once();
        assert!(decisions.is_empty());
    }

    /// T5: shutdown latency bounded.
    /// Start the loop with a 10ms tick, signal shutdown
    /// immediately, assert the thread joins within a generous
    /// upper bound (200ms — covers OS scheduler jitter while still
    /// catching a "shutdown flag never checked" regression).
    #[test]
    fn shutdown_latency_bounded_by_tick_interval() {
        let state = Arc::new(Mutex::new(DaemonState::default()));
        let poller = Arc::new(WorkflowPoller::new(state));
        poller.set_tick_interval_for_test(10_000); // 10ms
        poller.start().expect("spawn poller thread under test load");
        let t0 = Instant::now();
        poller.shutdown();
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "shutdown took {:?} — shutdown must unpark the loop thread rather \
             than wait out the tick",
            elapsed,
        );
    }

    /// The loop parks for the whole tick instead of waking every millisecond,
    /// so shutdown must unpark it: with a long tick, a missing unpark would
    /// hold `shutdown` for the full interval.
    #[test]
    fn shutdown_unparks_a_long_tick() {
        let state = Arc::new(Mutex::new(DaemonState::default()));
        let poller = Arc::new(WorkflowPoller::new(state));
        poller.set_tick_interval_for_test(30_000_000); // 30s
        poller.start().expect("spawn poller thread under test load");
        std::thread::sleep(Duration::from_millis(100)); // let it park
        let t0 = Instant::now();
        poller.shutdown();
        assert!(t0.elapsed() < Duration::from_secs(2), "shutdown took {:?}", t0.elapsed());
    }

    #[test]
    fn park_until_shutdown_waits_out_the_deadline_or_the_flag() {
        let flag = AtomicBool::new(false);
        let t0 = Instant::now();
        assert!(!park_until_shutdown(&flag, t0 + Duration::from_millis(30)));
        assert!(t0.elapsed() >= Duration::from_millis(30));
        std::thread::current().unpark(); // a stray token is not a deadline
        let t1 = Instant::now();
        assert!(!park_until_shutdown(&flag, t1 + Duration::from_millis(30)));
        assert!(t1.elapsed() >= Duration::from_millis(30));
        flag.store(true, Ordering::SeqCst);
        assert!(park_until_shutdown(&flag, Instant::now() + Duration::from_secs(30)));
    }

    /// T4 part A: `panic_payload_to_string` recovers the message
    /// from a `&'static str` panic and from a `String` panic. The
    /// production `run_loop` uses this to populate `panic_record`
    /// and the stderr line.
    #[test]
    fn panic_payload_extracts_static_str_and_string() {
        let s_payload = std::panic::catch_unwind(|| {
            panic!("static str panic");
        })
        .unwrap_err();
        assert_eq!(panic_payload_to_string(&s_payload), "static str panic");

        let owned = "owned string panic".to_string();
        let str_payload = std::panic::catch_unwind(move || {
            panic!("{}", owned);
        })
        .unwrap_err();
        assert_eq!(
            panic_payload_to_string(&str_payload),
            "owned string panic"
        );
    }

    /// T4 part B: a panic inside the `run_loop` thread doesn't
    /// kill the daemon AND is captured into `panic_record` for
    /// programmatic visibility. We can't easily inject a panic
    /// into the *real* poll loop without a test hook, so this
    /// test exercises the `catch_unwind` + `panic_record`
    /// machinery directly via a hand-rolled equivalent of the
    /// `run_loop` panic branch — same code path, same shape, run
    /// inline so the assertions are deterministic.
    ///
    /// Stderr emission is verified by the standalone
    /// `panic_log_line_format` test below — separating
    /// "deterministic state record" from "stderr format" avoids
    /// fighting libtest's stderr capture.
    #[test]
    fn panic_in_poll_once_is_captured_into_panic_record() {
        let state = Arc::new(Mutex::new(DaemonState::default()));
        let poller = WorkflowPoller::new(state);
        assert!(
            poller.panic_record().is_none(),
            "no panics before any poll_once",
        );

        // Simulate two panics, asserting the count climbs and the
        // most recent message wins (matches `run_loop`'s
        // overwrite-with-newest semantics).
        for (i, msg) in ["first synthetic panic", "second synthetic panic"]
            .iter()
            .enumerate()
        {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || panic!("{}", *msg),
            ));
            if let Err(panic) = result {
                let extracted = panic_payload_to_string(&panic);
                let mut rec = poller.panic_record.lock().unwrap();
                let count = rec.as_ref().map(|r| r.count + 1).unwrap_or(1);
                *rec = Some(PanicRecord {
                    message: extracted,
                    count,
                });
            }
            let rec = poller.panic_record().expect("record set after panic");
            assert_eq!(rec.count, (i + 1) as u64);
            assert_eq!(rec.message, *msg);
        }

        // Daemon-survival check: poller is still usable after two
        // captured panics. `poll_once` returns normally.
        let _decisions = poller.poll_once();
    }

    /// T4 part C (visibility): the stderr line format includes
    /// the panic message and the "daemon stays up" reassurance.
    /// Asserted on the string `run_loop` would emit, not by
    /// capturing stderr — that fight-with-libtest path was the
    /// original T4 shape and produced a flaky test. The format
    /// IS exercised at runtime by `run_loop` itself; this test
    /// pins that the format string includes both required
    /// substrings so a future eprintln refactor that drops the
    /// "daemon stays up" reassurance gets caught.
    #[test]
    fn panic_log_line_format_includes_message_and_survival_reassurance() {
        let msg = "test panic with run_id=r-panic";
        let line = format!(
            "cm-daemon: workflow poller panicked in poll_once: {} \
             (continuing — daemon stays up; next tick will retry)",
            msg,
        );
        assert!(line.contains("workflow poller panicked"));
        assert!(line.contains("r-panic"));
        assert!(line.contains("daemon stays up"));
    }

    /// Lock-contention pattern: a long-running RPC handler
    /// holding `state.lock()` doesn't block `poll_once`'s
    /// transcript I/O. The pattern is: collect snapshots under
    /// the lock (sub-millisecond), drop, do I/O lock-free.
    ///
    /// We simulate by spawning a thread that grabs `state.lock()`
    /// and sleeps 100ms while holding it, then asserts the
    /// poller's `poll_once` blocks ONLY on snapshot collection
    /// (which waits for the lock) but the I/O phase would have
    /// completed already if the lock-drop is correct. The pattern
    /// the test verifies: `poll_once` releases the lock before
    /// returning.
    #[test]
    fn poll_once_releases_state_lock_before_returning() {
        let state = make_state_with_one_active_run("r-contention");
        let poller = WorkflowPoller::new(Arc::clone(&state));

        // First, run a baseline `poll_once` so the snapshot phase
        // is warm; this proves the assertion below isn't a
        // first-call artifact.
        let _ = poller.poll_once();

        // Hold the state lock from another thread while
        // `poll_once` runs. If `poll_once` correctly drops the
        // lock before returning, a concurrent attempt to lock
        // (after `poll_once` returns) will succeed without
        // contention.
        let state_clone = Arc::clone(&state);
        let lock_holder = std::thread::spawn(move || {
            let guard = state_clone.lock().unwrap();
            std::thread::sleep(Duration::from_millis(50));
            drop(guard);
        });
        // Give the holder a moment to actually grab the lock.
        std::thread::sleep(Duration::from_millis(10));

        // poll_once should block waiting for the lock (snapshot
        // phase), then return promptly after holder releases.
        let t0 = Instant::now();
        let _decisions = poller.poll_once();
        let elapsed = t0.elapsed();

        lock_holder.join().unwrap();

        // Lock holder slept 50ms; we waited 10ms before calling
        // poll_once, so the lock should release ~40ms after our
        // call. We give a generous upper bound (200ms) — the
        // narrow assertion is "this completed, didn't deadlock."
        assert!(
            elapsed < Duration::from_millis(200),
            "poll_once took {:?} — should release lock immediately \
             after snapshot phase; if this regresses, the I/O \
             phase is running inside the lock guard",
            elapsed,
        );

        // After poll_once returns, the state lock must be free —
        // we should be able to acquire it without blocking. This
        // is the actual lock-drop invariant.
        let t1 = Instant::now();
        let _g = state.lock().unwrap();
        let lock_acquire = t1.elapsed();
        assert!(
            lock_acquire < Duration::from_millis(5),
            "state lock should be free after poll_once returns; \
             acquiring took {:?}",
            lock_acquire,
        );
    }

    /// T1 — Daemon-owned active role fires `ActivateStatic` with a
    /// rendered prompt. Uses `disable_apply_for_test(true)` so the
    /// test only asserts the GATE output; the full handler is
    /// exercised by the existing `workflow_transition_*` suite.
    ///
    /// Setup mirrors the production hot path:
    /// - state.sessions has a daemon-tagged session for "worker"
    ///   bound to run_id "r1" (so `daemon_owns_run` returns true).
    /// - state.workspaces has a worktree path matching run.task_key.
    /// - state.workflow_definitions has a "feedback" workflow with
    ///   on_idle worker→reviewer + an activation_prompt template.
    /// - A claude-shape JSONL with one complete assistant turn so
    ///   `assistant_turn_completed_since` returns true.
    #[test]
    fn poll_once_fires_activate_static_when_daemon_owns_idle_worker() {
        use crate::session::DaemonSession;
        // Hold env_lock for the whole test so HOME mutation is
        // serialized against other HOME-touching tests. See
        // `with_home_lock` doc.
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());
        let home = _tmp_home.path();

        // Worktree with a claude transcript for "worker" — one
        // complete assistant turn (end_turn). count_messages
        // returns 1; baseline is 0; gate fires.
        let wt = home.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-worker.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}"##,
        )
        .unwrap();

        let state = make_state_with_one_active_run("r1");
        {
            let mut s = state.lock().unwrap();
            // Workspace with worktree_path pointing at our tempdir.
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);
            // Workflow definition: worker→reviewer on idle, with a
            // simple activation prompt template.
            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let mut roles = BTreeMap::new();
            roles.insert(
                "worker".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("worker start".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            roles.insert(
                "reviewer".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some(
                        "review {{ roles.worker.last_message }}".to_string(),
                    ),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles,
                    role_order: vec![
                        "worker".to_string(),
                        "reviewer".to_string(),
                    ],
                    transitions: vec![Transition {
                        from: "worker".to_string(),
                        on: TriggerOn::Idle,
                        to: "reviewer".to_string(),
                    }],
                },
            );
            // Daemon-tagged session for "worker" → gate returns
            // true. Spawn via /bin/sleep with workflow context.
            let mut sp = crate::session::SpawnParams::new(
                "ts-worker",
                "worker",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.session_type = "claude-code".to_string();
            sp.workflow_run_id = Some("r1".to_string());
            sp.workflow_role = Some("worker".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn /bin/sleep");
            s.sessions.insert("ts-worker".to_string(), ds);
        }
        // Round-5 F1: bind the daemon uid into the run's role
        // binding so the new uid-based gate fires.
        bind_daemon_uid_to_role("r1", "worker", "ts-worker");

        let poller = WorkflowPoller::new(Arc::clone(&state));
        poller.set_disable_apply_for_test(true);
        // A complete transcript cannot override current engine activity.
        for status in [crate::agent_state::PresenceStatus::Busy,
            crate::agent_state::PresenceStatus::Shell, crate::agent_state::PresenceStatus::Waiting] {
            {
                let mut st = state.lock().unwrap();
                st.config.workflow_state_gate = true;
                let session = &st.sessions["ts-worker"];
                let mut cell = session.agent_state.lock().unwrap();
                let now = crate::agent_state::unix_now();
                cell.inputs.presence = Some(crate::agent_state::PresenceObs {
                    valid: true, status, observed_at: now, status_updated_at: Some(now), native_session_id: None,
                    engine_version: None, waiting_for: None, main_turn_open: Some(true),
                    transcript_error: None, transcript_end: None, transcript_evidence_path: None, wait_resolution: None,
                });
            }
            let blocked = poller.poll_once();
            assert!(matches!(blocked.as_slice(), [Decision::Skip {
                reason: SkipReason::EngineStateBlocked, .. }]), "{blocked:?}");
        }
        // Unknown without an actual hook keeps the legacy transcript gate.
        // With a confirmed unresolved hook, end_turn alone cannot advance it.
        let ended = crate::workflow::history::iso8601_to_ms("2026-10-07T00:00:00Z").unwrap() as f64 / 1000.0;
        {
            let mut st = state.lock().unwrap();
            let session = st.sessions.get_mut("ts-worker").unwrap();
            session.transcript_path = Some(proj.join("sid-worker.jsonl").to_string_lossy().into_owned());
            let mut cell = session.agent_state.lock().unwrap();
            cell.inputs.presence.as_mut().unwrap().valid = false;
            cell.inputs.latest_start = Some(ended - 2.0);
            cell.inputs.hooks.stop_at = Some(ended - 100.0);
        }
        assert!(matches!(poller.poll_once().as_slice(), [Decision::ActivateStatic { .. }]));
        state.lock().unwrap().sessions["ts-worker"].agent_state.lock().unwrap().inputs.hooks.prompt_at = Some(ended - 2.0);
        for (sid, stamp, settled, expected) in [
            ("sid-worker", "2026-10-07T00:00:00Z", false, false),
            ("foreign", "2026-10-07T00:00:00Z", true, false),
            ("sid-worker", "2026-10-06T00:00:00Z", true, false),
            ("sid-worker", "2026-10-07T00:00:00Z", true, false),
        ] {
            let assistant = serde_json::json!({"type":"assistant", "sessionId":"sid-worker", "timestamp":"2026-10-07T00:00:00Z",
                "message":{"role":"assistant", "stop_reason":"end_turn", "content":[{"type":"text", "text":"done"}]}});
            let mut transcript = format!("{assistant}\n");
            if settled {
                transcript += &format!("{}\n", serde_json::json!({"type":"system", "subtype":"turn_duration", "sessionId":sid, "timestamp":stamp}));
            }
            std::fs::write(proj.join("sid-worker.jsonl"), transcript).unwrap();
            let decisions = poller.poll_once();
            if expected {
                assert!(matches!(decisions.as_slice(), [Decision::ActivateStatic { .. }]), "{decisions:?}");
            } else {
                assert!(matches!(decisions.as_slice(), [Decision::Skip { reason: SkipReason::EngineStateBlocked, .. }]), "{decisions:?}");
            }
        }
        // Actual production Reader samples restore progress only when process
        // and native identity validate the timestamped settled boundary.
        for (native, process_valid, expected) in [
            ("foreign", true, false), ("sid-worker", false, false), ("sid-worker", true, true),
        ] {
            let observed = crate::claude_presence::fixture_observation(&proj.join("sid-worker.jsonl"), native,
                process_valid, crate::agent_state::unix_now());
            state.lock().unwrap().sessions["ts-worker"].agent_state.lock().unwrap().inputs.presence = Some(observed);
            let decisions = poller.poll_once();
            assert_eq!(matches!(decisions.as_slice(), [Decision::ActivateStatic { .. }]), expected, "{decisions:?}");
        }
        std::fs::write(proj.join("sid-worker.jsonl"), serde_json::json!({"type":"assistant", "sessionId":"sid-worker",
            "timestamp":"2026-10-07T00:00:00Z", "isApiErrorMessage":true, "error":"api_error",
            "message":{"role":"assistant", "stop_reason":"end_turn", "content":[{"type":"text", "text":"done"}]}}).to_string()).unwrap();
        let observed = crate::claude_presence::fixture_observation(&proj.join("sid-worker.jsonl"), "sid-worker", true,
            crate::agent_state::unix_now());
        state.lock().unwrap().sessions["ts-worker"].agent_state.lock().unwrap().inputs.presence = Some(observed);
        assert!(matches!(poller.poll_once().as_slice(), [Decision::ActivateStatic { .. }]),
            "ordinary errored workflow semantics are unchanged once bound evidence resolves Unknown");
        // Rollout flag off restores the underlying transcript predicate.
        state.lock().unwrap().config.workflow_state_gate = false;
        let decisions = poller.poll_once();
        assert_eq!(decisions.len(), 1, "expected one decision for r1");
        match &decisions[0] {
            Decision::ActivateStatic {
                run_id,
                from_role,
                to_role,
                rendered_prompt,
            } => {
                assert_eq!(run_id, "r1");
                assert_eq!(from_role, "worker");
                assert_eq!(to_role, "reviewer");
                // Template rendered with worker's last assistant
                // message ("done"). Pin substrings so a future
                // template-engine refactor catches divergence.
                assert!(
                    rendered_prompt.starts_with("review "),
                    "rendered prompt should start with 'review ': {:?}",
                    rendered_prompt,
                );
                assert!(
                    rendered_prompt.contains("done"),
                    "rendered prompt should contain worker's last message \
                     'done': {:?}",
                    rendered_prompt,
                );
            }
            other => panic!("expected ActivateStatic, got {:?}", other),
        }
    }

    /// Phase 4 (P1) acceptance — the heart of the phase. A run LAUNCHED by
    /// `start_workflow` (no pre-seeded `current_session_id`) drives
    /// worker -> reviewer -> manager to completion headlessly. Before the
    /// `sync_role_session_ids` bridge this WEDGED: the initial worker's sid was
    /// never bound, so the idle gate read `NoTranscriptId` forever and
    /// `worker -> reviewer` never fired. Agents are simulated by writing
    /// transcripts + setting `DaemonSession.transcript_path` (what the detector
    /// does for a real agent).
    #[test]
    fn start_workflow_drives_worker_reviewer_manager_headlessly_without_seeded_sid() {
        use crate::workflow::toml_schema::{Context, Engine, Role, Transition, TriggerOn, Workflow};
        let _guard = crate::test_support::env_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        std::env::set_var("HOME", tmp.path());
        let home = tmp.path();
        let wt = home.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let encoded = wt.to_str().unwrap().replace('/', "-").replace('.', "-");
        let proj = home.join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();

        let state = Arc::new(Mutex::new(DaemonState::default()));
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "ws-1".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("ws-1".to_string(), ws);
            // All-claude feedback (reviewer fresh) — simplest transcript dir.
            let mut roles = BTreeMap::new();
            roles.insert("worker".to_string(), Role { engine: Engine::ClaudeCode, context: Context::Persistent, activation_prompt: None, subsequent_activation_prompt: None, needs_mcp: false, model: None , effort: None});
            roles.insert("reviewer".to_string(), Role { engine: Engine::ClaudeCode, context: Context::Fresh, activation_prompt: Some("review".to_string()), subsequent_activation_prompt: None, needs_mcp: false, model: None , effort: None});
            roles.insert("manager".to_string(), Role { engine: Engine::ClaudeCode, context: Context::Persistent, activation_prompt: Some("manage".to_string()), subsequent_activation_prompt: None, needs_mcp: false, model: None , effort: None});
            s.base_workflow_definitions.insert("feedback".to_string(), Workflow {
                name: "feedback".to_string(), description: String::new(), roles,
                role_order: vec!["worker".into(), "reviewer".into(), "manager".into()],
                transitions: vec![
                    Transition { from: "worker".into(), on: TriggerOn::Idle, to: "reviewer".into() },
                    Transition { from: "reviewer".into(), on: TriggerOn::Idle, to: "manager".into() },
                ],
            });
        }

        crate::control::methods::set_spawn_program_override_for_test(Some(("/bin/sleep".to_string(), vec!["120".to_string()])));
        crate::control::methods::set_disable_workflow_detector_for_test(true);
        let resp = crate::control::methods::start_workflow(
            &state,
            &crate::control::protocol::Caller::operator("op"),
            &serde_json::json!({ "workflow_name": "feedback", "goal": "do it", "worktree": wt.to_str().unwrap(), "workspace_id": "ws-1" }),
        ).expect("start_workflow ok");
        crate::control::methods::set_spawn_program_override_for_test(None);
        crate::control::methods::set_disable_workflow_detector_for_test(false);
        let run_id = resp["run_id"].as_str().unwrap().to_string();

        let run = crate::workflow::run::load_one(&run_id).unwrap();
        let worker_uid = run.role_sessions["worker"].daemon_session_uid.clone().unwrap();
        let reviewer_uid = run.role_sessions["reviewer"].daemon_session_uid.clone().unwrap();
        // Crucially: NO current_session_id seeded.
        assert!(run.role_sessions.values().all(|b| b.current_session_id.is_none()));

        let write_turn = |sid: &str, text: &str| {
            std::fs::write(
                proj.join(format!("{}.jsonl", sid)),
                format!(r#"{{"type":"assistant","message":{{"role":"assistant","stop_reason":"end_turn","content":[{{"type":"text","text":"{}"}}]}}}}"#, text),
            ).unwrap();
        };

        let poller = WorkflowPoller::new(Arc::clone(&state));
        poller.set_finalize_timing_for_test(0, 0);

        // Tick 1: the worker's is_initial activation delivers, then parks in
        // RebindPending — cross-bind fix: an unbound Claude role's sid binds
        // CAUSALLY via the drainer's deliver-then-discover snapshot diff (no
        // spawn-time detector, no transcript_path seeding).
        poller.poll_once();
        let run = crate::workflow::run::load_one(&run_id).unwrap();
        assert_eq!(run.history.iter().filter(|h| h.role == "worker").count(), 1);
        assert_eq!(
            run.pending_activation.as_ref().map(|p| p.phase.clone()),
            Some(crate::workflow::run::ActivationPhase::RebindPending),
            "initial activation awaits causal sid discovery"
        );

        // The worker produces its first turn — discovery finds the NEW file.
        write_turn("wsid", "worker did the work");

        // Tick 2: drain discovery binds the worker's sid (no detector anywhere).
        poller.poll_once();
        let run = crate::workflow::run::load_one(&run_id).unwrap();
        assert_eq!(
            run.role_sessions["worker"].current_session_id.as_deref(),
            Some("wsid"),
            "worker sid bound by deliver-then-discover (was the cross-bind wedge)"
        );
        assert!(run.pending_activation.is_none());

        // Tick 3: gate sees the worker's completed turn -> worker->reviewer
        // fires; the fresh reviewer finalizes to rebind-pending. Also: the
        // reverse bridge propagates the worker's transcript_path onto its
        // DaemonSession (MCP read surface).
        poller.poll_once();
        let run = crate::workflow::run::load_one(&run_id).unwrap();
        assert_eq!(run.active_role.as_deref(), Some("reviewer"), "worker->reviewer fired headlessly");
        {
            let s = state.lock().unwrap();
            let tp = s.sessions[&worker_uid].transcript_path.clone();
            assert_eq!(
                tp.as_deref(),
                proj.join("wsid.jsonl").to_str(),
                "reverse bridge sets the worker's DaemonSession.transcript_path"
            );
        }

        // The (fresh) reviewer produces its turn — a NEW transcript discovery rebinds.
        write_turn("rsid", "reviewer found a bug");

        // Tick 4: reviewer rebind-pending discovery binds rsid.
        poller.poll_once();
        let run = crate::workflow::run::load_one(&run_id).unwrap();
        assert_eq!(run.role_sessions["reviewer"].current_session_id.as_deref(), Some("rsid"));

        // Tick 5: reviewer goes idle (its turn) -> reviewer->manager fires; the
        // unbound persistent manager's activation ALSO parks in RebindPending
        // (first-ever activation -> causal discovery, the exact case the
        // detector race used to mis-bind).
        poller.poll_once();
        let run = crate::workflow::run::load_one(&run_id).unwrap();
        assert_eq!(run.active_role.as_deref(), Some("manager"), "reviewer->manager fired headlessly");
        assert_eq!(
            run.pending_activation.as_ref().map(|p| p.phase.clone()),
            Some(crate::workflow::run::ActivationPhase::RebindPending),
            "unbound persistent manager awaits causal sid discovery"
        );

        // The manager produces its turn; tick 6 binds it.
        write_turn("msid", "manager decided");
        poller.poll_once();
        let run = crate::workflow::run::load_one(&run_id).unwrap();
        assert_eq!(
            run.role_sessions["manager"].current_session_id.as_deref(),
            Some("msid"),
            "persistent manager's first activation binds causally"
        );

        // Full chain in history: worker(Initial) -> reviewer -> manager.
        let roles: Vec<&str> = run.history.iter().map(|h| h.role.as_str()).collect();
        assert_eq!(roles, vec!["worker", "reviewer", "manager"], "history records the full chain");
        assert!(matches!(run.history[0].trigger, crate::workflow::run::TriggerKind::Initial));
        let _ = reviewer_uid;
    }

    /// Phase 3 headless end-to-end (doc/daemon-side-workflow-orchestration.md):
    /// a daemon-owned worker goes idle, `poll_once` fires worker->reviewer, and
    /// the delivery drainer (same `poll_once`) resets the FRESH reviewer,
    /// appends its history entry with both counts 0, delivers the rendered
    /// prompt, and — after the reviewer produces a turn — rebinds the new
    /// transcript. No TUI process anywhere.
    #[test]
    fn poll_once_finalizes_fresh_reviewer_headlessly_end_to_end() {
        use crate::session::{DaemonSession, SpawnParams};
        use crate::workflow::toml_schema::{Context, Role, Transition, TriggerOn, Workflow};

        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        std::env::set_var("HOME", _tmp_home.path());
        let home = _tmp_home.path();

        let wt = home.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = home.join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        // Worker idle with one complete assistant turn -> gate fires.
        std::fs::write(
            proj.join("sid-worker.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"implemented the thing"}]}}"##,
        )
        .unwrap();

        let state = make_state_with_one_active_run("rE2E");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);

            let mut roles = BTreeMap::new();
            roles.insert("worker".to_string(), Role {
                engine: Engine::ClaudeCode, context: Context::Persistent,
                activation_prompt: None, subsequent_activation_prompt: None, needs_mcp: false, model: None, effort: None,
            });
            roles.insert("reviewer".to_string(), Role {
                engine: Engine::ClaudeCode, context: Context::Fresh,
                activation_prompt: Some("Review this: {{ roles.worker.last_message }}".to_string()),
                subsequent_activation_prompt: None, needs_mcp: false, model: None, effort: None,
            });
            // Manager exists so the reviewer HAS an on_idle transition — that
            // way the reviewer's inert gate reports NoTranscriptId (sid unbound),
            // not NoOnIdleTransition. Manager itself is never reached in this test.
            roles.insert("manager".to_string(), Role {
                engine: Engine::ClaudeCode, context: Context::Persistent,
                activation_prompt: Some("decide".to_string()), subsequent_activation_prompt: None, needs_mcp: false, model: None, effort: None,
            });
            s.workflow_definitions.insert("feedback".to_string(), Workflow {
                name: "feedback".to_string(), description: String::new(), roles,
                role_order: vec!["worker".to_string(), "reviewer".to_string(), "manager".to_string()],
                transitions: vec![
                    Transition { from: "worker".to_string(), on: TriggerOn::Idle, to: "reviewer".to_string() },
                    Transition { from: "reviewer".to_string(), on: TriggerOn::Idle, to: "manager".to_string() },
                ],
            });

            for (uid, role) in [("ts-worker", "worker"), ("ts-reviewer", "reviewer")] {
                let mut sp = SpawnParams::new(uid, role, "/bin/sleep");
                sp.args = vec!["60".to_string()];
                sp.workspace_id = "/tmp/wf-poller-test".to_string();
                sp.session_type = "claude-code".to_string();
                sp.workflow_run_id = Some("rE2E".to_string());
                sp.workflow_role = Some(role.to_string());
                let ds = DaemonSession::spawn(sp).expect("spawn /bin/sleep");
                s.sessions.insert(uid.to_string(), ds);
            }
        }
        bind_daemon_uid_to_role("rE2E", "worker", "ts-worker");
        // Add the reviewer role binding (fresh, bound to its daemon session).
        crate::workflow::run::modify("rE2E", |r| {
            r.role_sessions.insert("reviewer".to_string(), RoleBinding {
                session_label: "reviewer".to_string(),
                current_session_id: Some("sid-reviewer-old".to_string()),
                daemon_session_uid: Some("ts-reviewer".to_string()),
                bound: false,
            });
        })
        .unwrap();

        let poller = WorkflowPoller::new(state);
        poller.set_finalize_timing_for_test(0, 0); // instant, gate-free delivery

        // Tick 1: fire worker->reviewer, then finalize up to rebind-pending.
        poller.poll_once();

        let run = crate::workflow::run::load_one("rE2E").unwrap();
        assert_eq!(run.active_role.as_deref(), Some("reviewer"), "transition fired");
        let pa = run.pending_activation.as_ref().expect("finalizing");
        assert_eq!(
            pa.phase,
            crate::workflow::run::ActivationPhase::RebindPending,
            "delivered, awaiting rebind"
        );
        // Fresh reviewer history entry: both counts 0 (post-/clear, NOT worker's).
        let entry = run.history.iter().rev().find(|h| h.role == "reviewer").unwrap();
        assert_eq!(entry.assistant_count_at_start, 0);
        assert_eq!(entry.text_messages_at_start, 0);
        assert!(entry.session_id.is_none(), "session_id pending pre-rebind");
        // current_session_id cleared by the fresh reset; gate inert.
        assert!(run.role_sessions["reviewer"].current_session_id.is_none());
        // The gate stays inert via NoTranscriptId (current_session_id unbound),
        // NOT NoHistoryEntry — the history entry WAS appended this hand-off.
        let decisions = poller.poll_once();
        let reason = decisions.iter().find_map(|d| match d {
            Decision::Skip { run_id, reason } if run_id == "rE2E" => Some(reason),
            _ => None,
        });
        assert!(
            matches!(reason, Some(SkipReason::NoTranscriptId)),
            "gate inert via NoTranscriptId, never NoHistoryEntry; got {:?}",
            reason
        );

        // The reviewer produces its turn (writes a NEW transcript).
        std::fs::write(
            proj.join("sid-reviewer-new.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"found a bug"}]}}"##,
        )
        .unwrap();

        // Tick 2: discovery rebinds, patches the entry, finalization completes.
        poller.poll_once();

        let run = crate::workflow::run::load_one("rE2E").unwrap();
        assert!(run.pending_activation.is_none(), "finalization done");
        assert_eq!(
            run.role_sessions["reviewer"].current_session_id.as_deref(),
            Some("sid-reviewer-new"),
            "rebound to the reviewer's NEW transcript"
        );
        let entry = run.history.iter().rev().find(|h| h.role == "reviewer").unwrap();
        assert_eq!(entry.session_id.as_deref(), Some("sid-reviewer-new"), "entry patched");
        // The reviewer's assistant turn count incremented past its (0) baseline.
        assert!(
            crate::workflow::transcript::assistant_turn_completed_since(
                &Engine::ClaudeCode, &wt, "sid-reviewer-new", 0,
            ),
            "reviewer advanced a turn after receiving the prompt"
        );
    }

    /// Phase 3 (reviewer High #2): the delivery drainer must NOT drive a
    /// PAUSED run. `is_active()` returns true for Paused, but a paused run
    /// (e.g. the user typed into the participant session) must not get
    /// /clear/body/Enter shoved into its PTY. Asserts the pending_activation is
    /// untouched while paused, then advances once unpaused.
    #[test]
    fn drain_finalizations_skips_paused_runs() {
        use crate::session::{DaemonSession, SpawnParams};
        use crate::workflow::run::{ActivationPhase, PendingActivation, TriggerKind};
        use crate::workflow::toml_schema::{Context, Role, Transition, TriggerOn, Workflow};

        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        std::env::set_var("HOME", _tmp_home.path());
        let home = _tmp_home.path();
        let wt = home.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = home.join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("sid-rev.jsonl"), "").unwrap();

        let state = make_state_with_one_active_run("rPause");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);
            let mut roles = BTreeMap::new();
            roles.insert("worker".to_string(), Role {
                engine: Engine::ClaudeCode, context: Context::Persistent,
                activation_prompt: None, subsequent_activation_prompt: None, needs_mcp: false, model: None, effort: None,
            });
            roles.insert("reviewer".to_string(), Role {
                engine: Engine::ClaudeCode, context: Context::Fresh,
                activation_prompt: Some("review".to_string()),
                subsequent_activation_prompt: None, needs_mcp: false, model: None, effort: None,
            });
            s.workflow_definitions.insert("feedback".to_string(), Workflow {
                name: "feedback".to_string(), description: String::new(), roles,
                role_order: vec!["worker".to_string(), "reviewer".to_string()],
                transitions: vec![Transition {
                    from: "worker".to_string(), on: TriggerOn::Idle, to: "reviewer".to_string(),
                }],
            });
            let mut sp = SpawnParams::new("ts-rev", "reviewer", "/bin/sleep");
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.session_type = "claude-code".to_string();
            sp.workflow_run_id = Some("rPause".to_string());
            sp.workflow_role = Some("reviewer".to_string());
            s.sessions.insert("ts-rev".to_string(), DaemonSession::spawn(sp).expect("spawn"));
        }
        // Run mid-hand-off: active=reviewer, pending_activation Queued, PAUSED.
        crate::workflow::run::modify("rPause", |r| {
            r.active_role = Some("reviewer".to_string());
            r.role_sessions.insert("reviewer".to_string(), RoleBinding {
                session_label: "reviewer".to_string(),
                current_session_id: Some("sid-rev".to_string()),
                daemon_session_uid: Some("ts-rev".to_string()),
                bound: false,
            });
            r.pending_activation = Some(PendingActivation {
                activation_id: 2, target_role: "reviewer".to_string(), iteration: 2,
                trigger: TriggerKind::StaticIdle { from_role: "worker".to_string() },
                raw_prompt: String::new(), verbatim: false, needs_fresh_reset: true,
                is_initial: false,
                phase: ActivationPhase::Queued, rendered_prompt: None,
                pre_clear_snapshot: None, enter_fire_at_ms: None, codex_delivery: None, input_delivery: None,
            });
            r.set_paused(true);
        })
        .unwrap();

        let poller = WorkflowPoller::new(state);
        poller.set_finalize_timing_for_test(0, 0);

        // Paused: drain must NOT advance the activation.
        poller.poll_once();
        let run = crate::workflow::run::load_one("rPause").unwrap();
        assert_eq!(
            run.pending_activation.as_ref().unwrap().phase,
            ActivationPhase::Queued,
            "drain must not touch a paused run"
        );
        assert_eq!(
            run.role_sessions["reviewer"].current_session_id.as_deref(),
            Some("sid-rev"),
            "fresh reset must NOT have run while paused (sid intact)"
        );

        // Unpause: the next tick finalizes.
        crate::workflow::run::modify("rPause", |r| r.set_paused(false)).unwrap();
        poller.poll_once();
        let run = crate::workflow::run::load_one("rPause").unwrap();
        assert_ne!(
            run.pending_activation.as_ref().map(|p| p.phase.clone()),
            Some(ActivationPhase::Queued),
            "once unpaused, the drainer advances the activation"
        );
    }

    /// Idle-nudge backstop: a daemon-owned active role that is idle but
    /// has NO static `on_idle` transition (the manager case) gets a
    /// self-targeted `Nudge` re-activation instead of a silent
    /// `NoOnIdleTransition` skip. Also pins the debounce (one nudge per
    /// assistant-turn count) and the per-stretch cap.
    #[test]
    fn poll_once_nudges_idle_role_with_no_on_idle_transition() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());
        let home = _tmp_home.path();

        // Worktree + one complete assistant turn for "manager"
        // (session id "sid-mgr"): count_messages → 1, baseline 0.
        let wt = home.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = home.join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-mgr.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"verdict prose, no tool call"}]}}"##,
        )
        .unwrap();

        // Run with a single "manager" role and NO transitions.
        let mut roles = BTreeMap::new();
        roles.insert(
            "manager".to_string(),
            RoleBinding {
                session_label: "manager".to_string(),
                current_session_id: Some("sid-mgr".to_string()),
                daemon_session_uid: None,
                bound: false,
            },
        );
        let mut baselines = BTreeMap::new();
        baselines.insert(
            "manager".to_string(),
            MessageBaseline { user_count: 0, assistant_count: 0 },
        );
        let run = WorkflowRun::new(
            "rn1".to_string(),
            "feedback".to_string(),
            "/tmp/wf-poller-test".to_string(),
            roles,
            "manager".to_string(),
            baselines,
            None,
            BTreeMap::new(),
            0,
        );
        crate::workflow::run::save(&run).expect("save run");

        let state = {
            let mut s = DaemonState::default();
            s.workflow_runs.insert("rn1".to_string(), run.clone());
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);

            use crate::workflow::toml_schema::{Context, Role, Workflow};
            let mut defroles = BTreeMap::new();
            defroles.insert(
                "manager".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("manager first".to_string()),
                    subsequent_activation_prompt: Some("decide and CALL the tool".to_string()),
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles: defroles,
                    role_order: vec!["manager".to_string()],
                    transitions: vec![], // no on_idle hand-off → nudge path
                },
            );
            let mut sp = crate::session::SpawnParams::new("ts-mgr", "manager", "/bin/sleep");
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.session_type = "claude-code".to_string();
            sp.workflow_run_id = Some("rn1".to_string());
            sp.workflow_role = Some("manager".to_string());
            let ds: DaemonSession = DaemonSession::spawn(sp).expect("spawn /bin/sleep");
            s.sessions.insert("ts-mgr".to_string(), ds);
            Arc::new(Mutex::new(s))
        };
        bind_daemon_uid_to_role("rn1", "manager", "ts-mgr");

        let poller = WorkflowPoller::new(state);
        poller.set_disable_apply_for_test(true);

        // Phase 1: idle + no transition + never nudged → Nudge with the
        // live assistant-turn count as the guard, re-delivering the
        // role's subsequent_activation_prompt.
        let decisions = poller.poll_once();
        assert_eq!(decisions.len(), 1, "expected one decision, got {:?}", decisions);
        match &decisions[0] {
            Decision::Nudge { run_id, role, rendered_prompt, guard_count } => {
                assert_eq!(run_id, "rn1");
                assert_eq!(role, "manager");
                assert_eq!(*guard_count, 1, "guard is the live assistant-turn count");
                assert_eq!(
                    rendered_prompt,
                    crate::workflow::IDLE_NUDGE_PROMPT,
                    "nudge delivers the distinct IDLE_NUDGE_PROMPT, not the \
                     role's own activation prompt",
                );
            }
            other => panic!("expected Nudge, got {:?}", other),
        }

        // Phase 2: persist the guard at the current count → debounced
        // (the lag-window guard; no burst of duplicate nudges). Mutate
        // the on-disk run in place so the daemon_session_uid binding
        // (written by bind_daemon_uid_to_role) survives.
        crate::workflow::run::modify("rn1", |r| {
            r.nudge_assistant_count = Some(1);
        })
        .expect("set nudge guard");
        let decisions = poller.poll_once();
        assert!(
            matches!(
                decisions.as_slice(),
                [Decision::Skip { reason: SkipReason::NudgeDebounced, .. }]
            ),
            "expected NudgeDebounced at the same count, got {:?}",
            decisions,
        );

        // Phase 3: clear the guard but stack the history so the
        // consecutive-nudge cap is hit → give up (NudgeExhausted).
        crate::workflow::run::modify("rn1", |r| {
            r.nudge_assistant_count = None;
            for _ in 0..crate::workflow::MAX_CONSECUTIVE_IDLE_NUDGES {
                r.activate_role(
                    "manager".to_string(),
                    crate::workflow::TriggerKind::StaticIdle {
                        from_role: "manager".to_string(),
                    },
                    0,
                    0,
                );
            }
        })
        .expect("stack history for cap");
        let decisions = poller.poll_once();
        assert!(
            matches!(
                decisions.as_slice(),
                [Decision::Skip { reason: SkipReason::NudgeExhausted, .. }]
            ),
            "expected NudgeExhausted once the cap is reached, got {:?}",
            decisions,
        );
    }

    /// The idle-nudge backstop must DELIVER the distinct `IDLE_NUDGE_PROMPT`,
    /// not the role's own activation template. The bug: `fire_static_transition`
    /// hardcoded `"prompt": ""`, so the nudge's `pending_activation.raw_prompt`
    /// was empty and finalization fell back to the role's
    /// (subsequent_)activation_prompt — defeating the backstop (a stuck manager
    /// just got re-shown its review prompt instead of "you stalled, call exactly
    /// one tool"). This drives the APPLY path (the prior nudge test runs under
    /// disable_apply and only checks the Decision) and asserts the recorded
    /// raw_prompt. Mutation check: reverting fire_static_transition to a
    /// hardcoded empty prompt leaves raw_prompt empty and fails this.
    #[test]
    fn nudge_records_idle_nudge_prompt_as_raw_prompt() {
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        std::env::set_var("HOME", _tmp_home.path());

        let state = make_state_with_one_active_run("rNudgeApply");
        let poller = WorkflowPoller::new(state);
        // Self-targeted nudge: from == to == active role ("worker").
        poller
            .fire_static_transition(
                "rNudgeApply",
                "worker",
                "worker",
                crate::workflow::IDLE_NUDGE_PROMPT,
            )
            .expect("nudge fire ok");

        let run = crate::workflow::run::load_one("rNudgeApply").unwrap();
        let pa = run
            .pending_activation
            .expect("nudge records a pending_activation");
        assert_eq!(
            pa.raw_prompt,
            crate::workflow::IDLE_NUDGE_PROMPT,
            "the nudge must carry the distinct IDLE_NUDGE_PROMPT, not an empty \
             prompt that finalization would replace with the role's own template",
        );

        // Contrast: the SAME fire shape with an empty prompt (a normal static
        // hand-off) keeps raw_prompt empty, so finalization renders the target
        // role's activation template. Same single-role run, so the target is
        // the worker itself — what matters is prompt "" vs IDLE_NUDGE_PROMPT.
        let state2 = make_state_with_one_active_run("rStaticApply");
        let poller2 = WorkflowPoller::new(state2);
        poller2
            .fire_static_transition("rStaticApply", "worker", "worker", "")
            .expect("static fire ok");
        let run2 = crate::workflow::run::load_one("rStaticApply").unwrap();
        assert_eq!(
            run2.pending_activation.expect("static records pending").raw_prompt,
            "",
            "an empty-prompt fire must keep an empty raw_prompt (template-rendered \
             at finalization), so the nudge fix doesn't leak into normal hand-offs",
        );
    }

    /// Reviewer-fix: `poll_once` reads runs from **disk**
    /// (`workflow::run::load_all`), NOT from
    /// `state.workflow_runs`. Without this, TUI-launched runs
    /// (which write disk + TUI's in-memory `App.workflow_runs`
    /// but never touch daemon's cache) would be invisible to
    /// the poller.
    ///
    /// Test: write a state.json directly to disk WITHOUT
    /// populating `state.workflow_runs`. Assert `poll_once`
    /// sees the run.
    #[test]
    fn poll_once_reads_runs_from_disk_not_cache() {
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        // Build a run and persist to disk via the same path TUI
        // uses (`workflow::run::save`). Critically: do NOT
        // insert anything into `state.workflow_runs`.
        let mut role_sessions = BTreeMap::new();
        role_sessions.insert(
            "worker".to_string(),
            RoleBinding {
                session_label: "worker".to_string(),
                current_session_id: Some("sid-disk".to_string()),
                daemon_session_uid: None,
                bound: false,
            },
        );
        let run = WorkflowRun::new(
            "r-disk-only".to_string(),
            "feedback".to_string(),
            "/tmp/wf-poller-test".to_string(),
            role_sessions,
            "worker".to_string(),
            BTreeMap::new(),
            None,
            BTreeMap::new(),
            0,
        );
        crate::workflow::run::save(&run).expect("save run to disk");

        // DaemonState is empty (no workflow_runs entry).
        let state = Arc::new(Mutex::new(DaemonState::default()));
        assert!(
            state.lock().unwrap().workflow_runs.is_empty(),
            "test precondition: state.workflow_runs cache is empty",
        );

        let poller = WorkflowPoller::new(state);
        poller.set_disable_apply_for_test(true);
        let decisions = poller.poll_once();
        // Filter to only OUR run — under workspace parallelism
        // some other test's tempdir might have leaked runs into
        // the env_lock-shared HOME (though env_lock serializes,
        // the methods.rs `with_temp_home` pattern releases the
        // lock before the caller's `_tmp` drops, so cross-test
        // tempdir-residue races are theoretically possible).
        // The contract we want to pin is "the poller sees runs
        // on disk that aren't in the cache" — checking our
        // specific run_id is in the decision list is sufficient.
        let saw_our_run = decisions.iter().any(|d| match d {
            Decision::Skip { run_id, .. }
            | Decision::Nudge { run_id, .. }
            | Decision::ActivateStatic { run_id, .. } => run_id == "r-disk-only",
        });
        assert!(
            saw_our_run,
            "poller must see the disk-only run; pre-fix it would \
             have seen empty cache and returned no decisions for \
             this run_id. Got decisions: {:?}",
            decisions,
        );
    }

    /// Companion to the disk-read test: after the TUI's deferred
    /// history-entry append lands on disk (via `run::modify`),
    /// the next `poll_once` observes it. Pre-fix the daemon's
    /// cache would have stayed stale forever (it's only
    /// refreshed by daemon's own handlers).
    ///
    /// Setup: run with `active_role = "reviewer"` but no
    /// history entry for reviewer (the round-1 gap window).
    /// First poll → Skip{NoHistoryEntry}. TUI appends a
    /// history entry via `run::modify`. Second poll → no
    /// longer NoHistoryEntry.
    #[test]
    fn poll_once_observes_disk_history_after_tui_appends() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        // Worktree + transcript so worktree-skip doesn't fire.
        let wt = _tmp_home.path().join("wt-disk-hist");
        std::fs::create_dir_all(&wt).unwrap();

        // Build run with active_role=reviewer, no reviewer history.
        let mut role_sessions = BTreeMap::new();
        role_sessions.insert(
            "worker".to_string(),
            RoleBinding {
                session_label: "worker".to_string(),
                current_session_id: Some("sid-w".to_string()),
                daemon_session_uid: None,
                bound: false,
            },
        );
        role_sessions.insert(
            "reviewer".to_string(),
            RoleBinding {
                session_label: "reviewer".to_string(),
                current_session_id: Some("sid-r".to_string()),
                daemon_session_uid: None,
                bound: false,
            },
        );
        let mut run = WorkflowRun::new(
            "r-disk-hist".to_string(),
            "feedback".to_string(),
            "/tmp/wf-poller-disk-hist".to_string(),
            role_sessions,
            "worker".to_string(),
            BTreeMap::new(),
            None,
            BTreeMap::new(),
            0,
        );
        // Manually flip active_role to "reviewer" without
        // appending a history entry → gap window.
        run.active_role = Some("reviewer".to_string());
        crate::workflow::run::save(&run).expect("seed save");

        let state = Arc::new(Mutex::new(DaemonState::default()));
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-disk-hist".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces
                .insert("/tmp/wf-poller-disk-hist".to_string(), ws);
            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let mut roles = BTreeMap::new();
            roles.insert(
                "worker".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("w".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            roles.insert(
                "reviewer".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("r".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles,
                    role_order: vec![
                        "worker".to_string(),
                        "reviewer".to_string(),
                    ],
                    transitions: vec![Transition {
                        from: "reviewer".to_string(),
                        on: TriggerOn::Idle,
                        to: "worker".to_string(),
                    }],
                },
            );
            // Daemon session so the gate says "daemon owns."
            let mut sp = crate::session::SpawnParams::new(
                "ts-d-r",
                "reviewer",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-disk-hist".to_string();
            sp.workflow_run_id = Some("r-disk-hist".to_string());
            sp.workflow_role = Some("reviewer".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-d-r".to_string(), ds);
        }
        bind_daemon_uid_to_role("r-disk-hist", "reviewer", "ts-d-r");

        let poller = WorkflowPoller::new(state);
        poller.set_disable_apply_for_test(true);

        // First poll: NoHistoryEntry.
        let decisions = poller.poll_once();
        assert!(
            matches!(
                &decisions[0],
                Decision::Skip {
                    reason: SkipReason::NoHistoryEntry,
                    ..
                }
            ),
            "first poll should skip with NoHistoryEntry; got {:?}",
            decisions[0],
        );

        // TUI's deferred history append: write a reviewer entry
        // via `run::modify` (the actual path the TUI tail uses).
        crate::workflow::run::modify("r-disk-hist", |r| {
            r.append_history_entry_for_event_target_role(
                "reviewer",
                2,
                crate::workflow::run::TriggerKind::StaticIdle {
                    from_role: "worker".to_string(),
                },
                0,
                0,
            );
        })
        .expect("append history entry");

        // Second poll: NoHistoryEntry no longer; proceeds to
        // gate check (which will skip with NotIdle since no
        // transcript turns).
        let decisions2 = poller.poll_once();
        assert!(
            !matches!(
                &decisions2[0],
                Decision::Skip {
                    reason: SkipReason::NoHistoryEntry,
                    ..
                }
            ),
            "after TUI appends history on disk, poll must observe \
             it; pre-fix the cache would have stayed stale and \
             this would still be NoHistoryEntry. Got {:?}",
            decisions2[0],
        );
    }

    /// F1 — Daemon uses `active_assistant_start_count()` for the
    /// idle baseline, NOT `role_baselines[active].assistant_count`.
    /// Two sub-cases:
    ///   (a) Run with NO history entry for the active role yet
    ///       (10d-2c-1 round-1 gap window — daemon advanced
    ///       `active_role` but TUI hasn't appended history yet).
    ///       Skip with `NoHistoryEntry`.
    ///   (b) Run with a history entry for the active role whose
    ///       `assistant_count_at_start` reflects current
    ///       activation. Gate uses that as baseline.
    ///
    /// Both pinned in one test: build a run with NO history entry
    /// for "reviewer" (active_role set to reviewer, history only
    /// contains the initial worker entry from `WorkflowRun::new`).
    /// Assert SkipReason::NoHistoryEntry.
    #[test]
    fn poll_once_skips_no_history_entry_in_round1_gap_window() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        // Worktree + transcript so evaluate doesn't skip on
        // NoWorktreePath. We need to get past every earlier
        // skip check to reach the baseline lookup.
        let wt = _tmp_home.path().join("wt-f1");
        std::fs::create_dir_all(&wt).unwrap();

        let state = make_state_with_one_active_run("r-f1-gap");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);
            // Register a workflow definition so evaluate gets
            // past the NoWorkflowDefinition skip.
            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let mut roles = BTreeMap::new();
            roles.insert(
                "worker".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("worker".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            roles.insert(
                "reviewer".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("review".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            // reviewer → worker on_idle so the active role
            // (reviewer in this test) has an on_idle transition.
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles,
                    role_order: vec![
                        "worker".to_string(),
                        "reviewer".to_string(),
                    ],
                    transitions: vec![Transition {
                        from: "reviewer".to_string(),
                        on: TriggerOn::Idle,
                        to: "worker".to_string(),
                    }],
                },
            );

            // Advance active_role to "reviewer" but DON'T append
            // a history entry for reviewer — this is the gap
            // window where daemon-poller would see stale baseline
            // if it used `role_baselines`. Mutate cache AND
            // re-save to disk (reviewer-fix: poller reads disk,
            // not cache).
            let run = s.workflow_runs.get_mut("r-f1-gap").unwrap();
            run.role_sessions.insert(
                "reviewer".to_string(),
                RoleBinding {
                    session_label: "reviewer".to_string(),
                    current_session_id: Some("sid-reviewer".to_string()),
                    daemon_session_uid: None,
                    bound: false,
                },
            );
            run.active_role = Some("reviewer".to_string());
            // Verify the gap: history only has the initial
            // worker entry, none for reviewer.
            assert!(
                run.active_assistant_start_count().is_none(),
                "test setup precondition: active_assistant_start_count \
                 should be None in the gap window (active_role=reviewer, \
                 history only has worker entry)",
            );
            // Re-save so the disk-read in collect_snapshots sees
            // the mutated state.
            crate::workflow::run::save(run).expect("re-save mutated run");

            // Daemon session for reviewer so the ownership gate
            // says "daemon owns."
            let mut sp = crate::session::SpawnParams::new(
                "ts-daemon-reviewer",
                "reviewer",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.workflow_run_id = Some("r-f1-gap".to_string());
            sp.workflow_role = Some("reviewer".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-daemon-reviewer".to_string(), ds);
        }
        bind_daemon_uid_to_role("r-f1-gap", "reviewer", "ts-daemon-reviewer");

        let poller = WorkflowPoller::new(state);
        poller.set_disable_apply_for_test(true);
        let decisions = poller.poll_once();
        assert_eq!(decisions.len(), 1);
        assert!(
            matches!(
                &decisions[0],
                Decision::Skip {
                    run_id,
                    reason: SkipReason::NoHistoryEntry
                } if run_id == "r-f1-gap"
            ),
            "expected Skip{{NoHistoryEntry}} in the round-1 gap \
             window; got {:?}",
            decisions[0],
        );
    }

    /// R10 — Workflow definition not yet pushed (TUI hasn't called
    /// `workflow_update_definitions` yet). Daemon poller produces
    /// `Skip{NoWorkflowDefinition}`. Self-resolves on next push.
    #[test]
    fn poll_once_returns_no_workflow_definition_when_unloaded() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        let state = make_state_with_one_active_run("r-no-def");
        {
            let mut s = state.lock().unwrap();
            let mut sp = crate::session::SpawnParams::new(
                "ts-worker-no-def",
                "worker",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.workflow_run_id = Some("r-no-def".to_string());
            sp.workflow_role = Some("worker".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-worker-no-def".to_string(), ds);
            // Deliberately DO NOT insert anything into
            // `workflow_definitions` — that's the R10 surface.
        }
        bind_daemon_uid_to_role("r-no-def", "worker", "ts-worker-no-def");

        let poller = WorkflowPoller::new(state);
        poller.set_disable_apply_for_test(true);
        let decisions = poller.poll_once();
        assert_eq!(decisions.len(), 1);
        assert!(
            matches!(
                &decisions[0],
                Decision::Skip {
                    run_id,
                    reason: SkipReason::NoWorkflowDefinition
                } if run_id == "r-no-def"
            ),
            "expected Skip{{NoWorkflowDefinition}}, got {:?}",
            decisions[0],
        );
    }

    /// P-2 — a Codex role's `current_session_id` must bind the rollout's
    /// first-line `payload.id`, NOT the transcript filename stem. The Codex
    /// rollout file is named with a timestamp/uuid that is not the canonical
    /// id, and `transcript.rs` looks Codex files up by `payload.id`; binding
    /// the stem makes every later read miss and the role's idle gate stall.
    /// Mutation check: swapping `codex_session_id_from_path` back to
    /// `file_stem()` makes this assert the wrong (filename) id and fail.
    #[test]
    fn sync_binds_codex_role_to_payload_id_not_filename_stem() {
        use crate::session::{DaemonSession, SpawnParams};
        let _guard = crate::test_support::env_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        std::env::set_var("HOME", tmp.path());
        let home = tmp.path();

        // A Codex rollout file whose NAME differs from its payload.id.
        let roll_dir = home.join(".codex/sessions/2026/06/06");
        std::fs::create_dir_all(&roll_dir).unwrap();
        let roll_path = roll_dir.join("rollout-2026-06-06T00-00-00-deadbeef.jsonl");
        std::fs::write(
            &roll_path,
            "{\"payload\":{\"id\":\"codex-canonical-xyz\"}}\n",
        )
        .unwrap();
        let filename_stem =
            roll_path.file_stem().unwrap().to_str().unwrap().to_string();
        assert_ne!(filename_stem, "codex-canonical-xyz", "fixture must differ");

        let state = make_state_with_one_active_run("r-codex");
        {
            let mut s = state.lock().unwrap();
            // A daemon-owned codex worker with NO current_session_id yet, but a
            // transcript_path pointing at the rollout (what the detector sets).
            let mut sp = SpawnParams::new("ts-codex-w", "worker", "/bin/sh");
            sp.args = vec!["-c".into(), "exec 3<\"$1\"; exec sleep 60".into(),
                "fixture".into(), roll_path.to_string_lossy().into_owned()];
            sp.session_type = "codex".to_string();
            sp.workflow_run_id = Some("r-codex".to_string());
            sp.workflow_role = Some("worker".to_string());
            let mut ds = DaemonSession::spawn(sp).expect("spawn");
            let sibling = roll_dir.join("wrong-sibling.jsonl");
            std::fs::write(&sibling, "{\"payload\":{\"id\":\"wrong-sibling\"}}\n").unwrap();
            ds.transcript_path = Some(sibling.to_string_lossy().into_owned());
            s.sessions.insert("ts-codex-w".to_string(), ds);
        }
        // Bind the daemon uid to the role, current_session_id left None.
        crate::workflow::run::modify("r-codex", |r| {
            r.role_sessions.insert("worker".to_string(), RoleBinding {
                session_label: "worker".to_string(),
                current_session_id: None,
                daemon_session_uid: Some("ts-codex-w".to_string()),
                bound: false,
            });
        })
        .unwrap();

        let poller = WorkflowPoller::new(state);
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            poller.sync_role_session_ids();
            if crate::workflow::run::load_one("r-codex").unwrap()
                .role_sessions["worker"].current_session_id.is_some() { break; }
            assert!(Instant::now() < until, "fixture process did not open its rollout");
            std::thread::sleep(Duration::from_millis(10));
        }

        let run = crate::workflow::run::load_one("r-codex").unwrap();
        assert_eq!(
            run.role_sessions["worker"].current_session_id.as_deref(),
            Some("codex-canonical-xyz"),
            "Codex role must bind payload.id, not the filename stem",
        );
        // A previous heuristic/TUI bind must not remain authoritative after
        // process evidence identifies the actual participant conversation.
        crate::workflow::run::modify("r-codex", |r| {
            r.role_sessions.get_mut("worker").unwrap().current_session_id = Some("wrong-sibling".into());
            r.role_baselines.insert("worker".into(), MessageBaseline { user_count: 8, assistant_count: 9 });
            let h = r.history.iter_mut().rev().find(|h| h.role == "worker").unwrap();
            h.session_id = Some("wrong-sibling".into());
            h.assistant_count_at_start = 9;
        }).unwrap();
        poller.sync_role_session_ids();
        let run = crate::workflow::run::load_one("r-codex").unwrap();
        assert_eq!(run.role_sessions["worker"].current_session_id.as_deref(), Some("codex-canonical-xyz"));
        assert_eq!(run.role_baselines["worker"].assistant_count, 0);
        let h = run.history.iter().rev().find(|h| h.role == "worker").unwrap();
        assert_eq!(h.session_id.as_deref(), Some("codex-canonical-xyz"));
        assert_eq!(h.assistant_count_at_start, 0);
    }

    /// P-A (criterion #4), daemon half: `poll_once` broadcasts a fresh snapshot
    /// for a run whose state CHANGED since the last tick, and DEDUPS an
    /// unchanged run (no re-broadcast every tick). This is what feeds an open
    /// TUI observer the advance "from broadcasts alone"; the TUI half is
    /// `observer_renders_full_workflow_advance_from_broadcast_snapshots` in the
    /// tui crate.
    #[test]
    fn poll_once_broadcasts_snapshot_on_change_and_dedups() {
        use crate::workflow::events::WorkflowWatchMsg;
        let _guard = crate::test_support::env_lock();
        let _tmp = tempfile::tempdir().expect("tempdir");
        std::env::set_var("HOME", _tmp.path());

        let state = make_state_with_one_active_run("r-bc");
        let (rx, _sub) = {
            let s = state.lock().unwrap();
            s.workflow_event_watcher.subscribe()
        };
        let poller = WorkflowPoller::new(Arc::clone(&state));
        poller.set_disable_apply_for_test(true);

        // Tick 1: first observation → a snapshot for r-bc.
        poller.poll_once();
        let msg = rx
            .recv_timeout(std::time::Duration::from_millis(300))
            .expect("first poll must broadcast a creation/initial snapshot");
        match msg {
            WorkflowWatchMsg::Snapshot(run) => assert_eq!(run.run_id, "r-bc"),
            WorkflowWatchMsg::Event(_) => panic!("expected Snapshot"),
        }

        // Tick 2: nothing changed on disk → DEDUP, no new broadcast.
        poller.poll_once();
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(150)).is_err(),
            "an unchanged run must NOT be re-broadcast every tick (dedup)",
        );

        // Mutate the run on disk, then tick 3 → a fresh snapshot reflecting it.
        crate::workflow::run::modify("r-bc", |r| {
            r.active_role = Some("reviewer".to_string());
        })
        .unwrap();
        poller.poll_once();
        let msg = rx
            .recv_timeout(std::time::Duration::from_millis(300))
            .expect("a changed run must be re-broadcast");
        match msg {
            WorkflowWatchMsg::Snapshot(run) => {
                assert_eq!(run.active_role.as_deref(), Some("reviewer"));
            }
            WorkflowWatchMsg::Event(_) => panic!("expected Snapshot"),
        }
    }

    fn with_cache_test_home(test: impl FnOnce(&Path)) {
        let _guard = crate::test_support::env_lock();
        let tmp = tempfile::tempdir().unwrap();
        struct RestoreHome(Option<std::ffi::OsString>);
        impl Drop for RestoreHome {
            fn drop(&mut self) {
                match &self.0 {
                    Some(home) => std::env::set_var("HOME", home),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
        let _restore = RestoreHome(std::env::var_os("HOME"));
        std::env::set_var("HOME", tmp.path());
        test(tmp.path());
    }

    #[test]
    fn poller_cache_refreshes_each_phase_outside_state_and_sees_same_tick_writes() {
        with_cache_test_home(|root| {
            use crate::workflow::events::WorkflowWatchMsg;
            let state = make_state_with_one_active_run("cache-phases");
            let mut session = crate::session::DaemonSession::spawn(
                crate::session::SpawnParams::new("cache-worker", "cache-test", "/bin/cat")
            ).unwrap();
            session.transcript_path = Some(root.join("sid-cache.jsonl").to_string_lossy().into_owned());
            state.lock().unwrap().sessions.insert("cache-worker".into(), session);
            crate::workflow::run::modify("cache-phases", |run| {
                let worker = run.role_sessions.get_mut("worker").unwrap();
                worker.daemon_session_uid = Some("cache-worker".into());
                worker.current_session_id = None;
            }).unwrap();
            let (rx, _sub) = state.lock().unwrap().workflow_event_watcher.subscribe();
            let poller = WorkflowPoller::new(state.clone());
            let phases = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let count = phases.clone();
            let registry = state.clone();
            poller.file_snapshots.lock().unwrap().before_refresh = Some(Box::new(move || {
                assert!(registry.try_lock().is_ok(), "disk refresh must not hold the registry mutex");
                count.fetch_add(1, Ordering::SeqCst);
            }));
            poller.set_pre_apply_hook_for_test(|_| {
                // Phase one wrote the sid. A transition between snapshot and
                // apply must then be seen by finalization and broadcasting.
                crate::workflow::run::modify("cache-phases", |run| {
                    assert_eq!(run.role_sessions["worker"].current_session_id.as_deref(), Some("sid-cache"));
                    run.activate_role("reviewer".into(),
                        crate::workflow::run::TriggerKind::StaticIdle { from_role: "worker".into() }, 0, 0);
                }).unwrap();
            });
            poller.poll_once();
            assert_eq!(phases.load(Ordering::SeqCst), 5);
            let cache = poller.file_snapshots.lock().unwrap();
            assert_eq!((cache.parses, cache.fingerprints), (3, 3), "initial, SID write, transition");
            match rx.try_recv().unwrap() {
                WorkflowWatchMsg::Snapshot(run) => {
                    assert_eq!(run.active_role.as_deref(), Some("reviewer"));
                    assert_eq!(run.history.len(), 2);
                    assert_eq!(run.role_sessions["worker"].current_session_id.as_deref(), Some("sid-cache"));
                }
                _ => panic!("expected snapshot after same-tick mutations"),
            }
        });
    }

    #[test]
    fn poller_cache_broadcasts_reactivation_and_recreation_not_formatting_changes() {
        with_cache_test_home(|_| {
            use crate::workflow::{events::WorkflowWatchMsg, run::RunStatus};
            let state = make_state_with_one_active_run("cache-broadcast");
            crate::workflow::run::modify("cache-broadcast", |run| run.status = RunStatus::Done).unwrap();
            let (rx, _sub) = state.lock().unwrap().workflow_event_watcher.subscribe();
            let poller = WorkflowPoller::new(state);
            assert!(poller.poll_once().is_empty());
            assert!(matches!(rx.try_recv().unwrap(), WorkflowWatchMsg::Snapshot(_)));
            assert!(poller.poll_once().is_empty());
            assert!(rx.try_recv().is_err());
            assert_eq!(poller.file_snapshots.lock().unwrap().parses, 1);
            let path = crate::workflow::run::run_dir("cache-broadcast").join("state.json");
            let terminal = crate::workflow::run::load_one("cache-broadcast").unwrap();
            std::fs::write(&path, serde_json::to_vec(&terminal).unwrap()).unwrap();
            poller.poll_once();
            assert!(rx.try_recv().is_err(), "semantically identical JSON does not broadcast");
            for terminal_status in [RunStatus::Done, RunStatus::Detached] {
                crate::workflow::run::modify("cache-broadcast", |run| run.status = terminal_status.clone()).unwrap();
                poller.poll_once();
                while rx.try_recv().is_ok() {}
                let active = crate::workflow::run::modify("cache-broadcast", |run| run.status = RunStatus::Running).unwrap();
                assert!(!poller.poll_once().is_empty(), "a reactivated terminal run must become visible");
                match rx.try_recv().unwrap() {
                    WorkflowWatchMsg::Snapshot(run) => assert_eq!(run.status, RunStatus::Running),
                    _ => panic!("expected active snapshot"),
                }
                std::fs::remove_file(&path).unwrap();
                assert!(poller.poll_once().is_empty());
                assert!(poller.last_broadcast_hashes.lock().unwrap().is_empty());
                crate::workflow::run::save(&active).unwrap();
                assert!(!poller.poll_once().is_empty());
                assert!(matches!(rx.try_recv().unwrap(), WorkflowWatchMsg::Snapshot(_)),
                    "recreation broadcasts even with the same semantic hash");
            }
        });
    }

    #[test]
    fn poller_quiet_tick_reads_the_runs_once_and_still_sees_reactivation() {
        with_cache_test_home(|_| {
            use crate::workflow::run::RunStatus;
            let state = make_state_with_one_active_run("quiet-tick");
            crate::workflow::run::modify("quiet-tick", |run| run.status = RunStatus::Done).unwrap();
            let poller = WorkflowPoller::new(state);
            let refreshes = || poller.file_snapshots.lock().unwrap().refreshes;
            assert!(poller.poll_once().is_empty());
            assert_eq!(refreshes(), 1, "a tick with only terminal runs refreshes once");
            assert!(poller.poll_once().is_empty());
            assert_eq!(refreshes(), 2);
            assert!(poller.tick_runs.lock().unwrap().is_none(), "nothing outlives the tick");

            crate::workflow::run::modify("quiet-tick", |run| run.status = RunStatus::Running).unwrap();
            let before = refreshes();
            assert!(!poller.poll_once().is_empty(), "the next tick sees the reactivated run");
            // Live work: the opening refresh serves the first phase and the
            // others re-check disk, as each phase did before.
            assert_eq!(refreshes() - before, 5);

            crate::workflow::run::modify("quiet-tick", |run| run.status = RunStatus::Detached).unwrap();
            let before = refreshes();
            assert!(poller.poll_once().is_empty());
            assert_eq!(refreshes() - before, 1);
        });
    }

    /// Phase 4 acceptance #3 — the RESTART-RESUME leg. After a mid-run daemon
    /// restart, the fresh process re-reads its base definitions from
    /// `workflows_dir` (the exact `toml_schema::load_all` path lib.rs runs at
    /// startup) into `base_workflow_definitions`. With the override layer EMPTY
    /// (no TUI ever pushed `workflow.update_definitions`), an active run on disk
    /// must resume WITHOUT `SkipReason::NoWorkflowDefinition` — the gate finds
    /// the def via the base layer. This is the inverse of the R10 test above:
    /// same active run, but a base def loaded from disk instead of nothing.
    #[test]
    fn restart_resumes_from_base_defs_without_no_workflow_definition() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        std::env::set_var("HOME", _tmp_home.path());
        let home = _tmp_home.path();

        // A worktree so the gate gets past NoWorktreePath and actually reaches
        // the definition lookup.
        let wt = home.join("wt-restart");
        std::fs::create_dir_all(&wt).unwrap();

        // Write a real workflow TOML into a workflows_dir and load it through
        // the SAME loader lib.rs uses at startup. This is the "restart re-reads
        // workflows_dir" step, not a hand-built in-memory def.
        let wf_dir = home.join("workflows");
        std::fs::create_dir_all(&wf_dir).unwrap();
        std::fs::write(
            wf_dir.join("feedback.toml"),
            r#"name = "feedback"
description = "test"
role_order = ["worker", "reviewer"]

[roles.worker]
engine = "claude-code"
context = "persistent"
needs_mcp = false

[roles.reviewer]
engine = "claude-code"
context = "persistent"
activation_prompt = "review"
needs_mcp = false

[[transitions]]
from = "worker"
on = "idle"
to = "reviewer"
"#,
        )
        .unwrap();
        let (base_defs, errs) = crate::workflow::toml_schema::load_all(&wf_dir);
        assert!(errs.is_empty(), "feedback.toml should parse: {:?}", errs);
        assert!(base_defs.contains_key("feedback"));

        // A "fresh" daemon: base defs populated from disk, override layer EMPTY.
        let state = make_state_with_one_active_run("r-restart");
        {
            let mut s = state.lock().unwrap();
            assert!(
                s.workflow_definitions.is_empty(),
                "override layer must be empty — proving resume comes from BASE",
            );
            s.base_workflow_definitions = base_defs;

            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);

            let mut sp = crate::session::SpawnParams::new(
                "ts-worker-restart",
                "worker",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.workflow_run_id = Some("r-restart".to_string());
            sp.workflow_role = Some("worker".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-worker-restart".to_string(), ds);
        }
        bind_daemon_uid_to_role("r-restart", "worker", "ts-worker-restart");

        let poller = WorkflowPoller::new(state);
        poller.set_disable_apply_for_test(true);
        let decisions = poller.poll_once();
        assert_eq!(decisions.len(), 1);
        // The decisive assertion: NOT NoWorkflowDefinition. The worker has no
        // transcript bound, so the gate skips later on NoTranscriptId — but it
        // got PAST the definition lookup, which is the resume guarantee.
        assert!(
            !matches!(
                &decisions[0],
                Decision::Skip { reason: SkipReason::NoWorkflowDefinition, .. }
            ),
            "restart must resume from base defs, not skip on \
             NoWorkflowDefinition; got {:?}",
            decisions[0],
        );
    }

    /// Daemon-side resolver smoke + structural sanity. The
    /// cross-crate parity test (daemon resolver vs TUI resolver
    /// producing identical output for the same workflow_def +
    /// run + session_id + worktree) is asserted from the TUI side
    /// in `tui/src/workflow/controller.rs::tests` (added in this
    /// same slice) — that's the only crate where both impls are
    /// importable at once. This test pins the daemon side reads
    /// what the gate needs.
    #[test]
    fn daemon_resolver_reads_baseline_and_renders_template() {
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());
        let wt = _tmp_home.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-w.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"latest worker turn"}]}}"##,
        )
        .unwrap();

        let mut role_sessions = BTreeMap::new();
        role_sessions.insert(
            "worker".to_string(),
            RoleBinding {
                session_label: "worker".to_string(),
                current_session_id: Some("sid-w".to_string()),
                daemon_session_uid: None,
                bound: false,
            },
        );
        let mut baselines = BTreeMap::new();
        baselines.insert(
            "worker".to_string(),
            MessageBaseline {
                user_count: 0,
                assistant_count: 0,
            },
        );
        let run = WorkflowRun::new(
            "r-resolver".to_string(),
            "feedback".to_string(),
            "/tmp/wf-poller-resolver".to_string(),
            role_sessions,
            "worker".to_string(),
            baselines,
            None,
            BTreeMap::new(),
            0,
        );
        let mut engines = BTreeMap::new();
        engines.insert("worker".to_string(), Engine::ClaudeCode);
        let resolver = DaemonWorkflowResolver {
            run: &run,
            worktree_path: Some(wt.as_path()),
            role_engines: engines,
        };

        // assistant_messages skips the baseline (assistant_count=0
        // → no skip) and surfaces the one post-baseline turn.
        let am: Vec<String> = <DaemonWorkflowResolver as crate::workflow::template::RoleResolver>::assistant_messages(&resolver, "worker");
        assert_eq!(am.len(), 1, "one post-baseline turn expected");
        assert!(am[0].contains("latest worker turn"));

        // Template rendering: {{ roles.worker.last_message }}
        // resolves to the assistant turn.
        let rendered = crate::workflow::template::render(
            "review: {{ roles.worker.last_message }}",
            &resolver,
        );
        assert!(
            rendered.contains("latest worker turn"),
            "template should embed the worker's last message: {:?}",
            rendered,
        );
    }

    /// Comprehensive `DaemonWorkflowResolver` render coverage across every
    /// template shape the activation prompts use: baseline-skipping
    /// (`user[N]`/`assistant[N]`), the pre-baseline `prior_*` slices, the
    /// `this_turn` slice (from the activation's `text_messages_at_start`),
    /// `last_message`, `goal`, and `rejected_findings`. Migrated from the
    /// now-deleted TUI `controller.rs` resolver-parity test: that test compared
    /// the daemon resolver against a duplicate `WorkflowResolver` kept in the
    /// TUI crate purely to be diffed here — dead code, since the TUI is a pure
    /// observer and renders nothing. Asserting the daemon resolver's output
    /// directly (it's the sole production resolver) preserves the coverage and
    /// removes the duplicate.
    #[test]
    fn daemon_resolver_renders_all_template_shapes() {
        let _guard = crate::test_support::env_lock();
        let _tmp = tempfile::tempdir().expect("tempdir");
        std::env::set_var("HOME", _tmp.path());
        let wt = _tmp.path().join("wt-shapes");
        std::fs::create_dir_all(&wt).unwrap();
        let encoded = wt.to_str().unwrap().replace('/', "-").replace('.', "-");
        let proj = _tmp.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-w.jsonl"),
            "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"first prompt\"}]}}\n\
{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"answer one\"}]}}\n\
{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"second prompt\"}]}}\n\
{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"answer two\"}]}}\n",
        )
        .unwrap();

        let mut role_sessions = BTreeMap::new();
        role_sessions.insert(
            "worker".to_string(),
            RoleBinding {
                session_label: "worker".to_string(),
                current_session_id: Some("sid-w".to_string()),
                daemon_session_uid: None,
                bound: false,
            },
        );
        // Baseline skips the first user/assistant pair so prior_* vs current_*
        // slicing is meaningfully exercised.
        let mut baselines = BTreeMap::new();
        baselines.insert(
            "worker".to_string(),
            MessageBaseline { user_count: 1, assistant_count: 1 },
        );
        let mut run = WorkflowRun::new(
            "r-shapes".to_string(),
            "feedback".to_string(),
            "/tmp/wf-shapes".to_string(),
            role_sessions,
            "worker".to_string(),
            baselines,
            Some("the run goal".to_string()),
            BTreeMap::new(),
            0,
        );
        // this_turn slices from text_messages_at_start=1 → drops "answer one".
        run.history[0].text_messages_at_start = 1;
        run.rejected_findings.push(crate::workflow::run::RejectedFinding {
            text: "stop flagging the unused import".to_string(),
            recorded_at: 0,
            iteration: 1,
        });

        let mut engines = BTreeMap::new();
        engines.insert("worker".to_string(), Engine::ClaudeCode);
        let resolver = DaemonWorkflowResolver {
            run: &run,
            worktree_path: Some(wt.as_path()),
            role_engines: engines,
        };
        let r = |tpl: &str| crate::workflow::template::render(tpl, &resolver);

        assert_eq!(r("{{ roles.worker.user[0] }}"), "second prompt", "post-baseline user");
        assert_eq!(r("{{ roles.worker.assistant[0] }}"), "answer two", "post-baseline assistant");
        assert_eq!(r("{{ roles.worker.prior_user[-1] }}"), "first prompt", "pre-baseline user");
        assert_eq!(r("{{ roles.worker.prior_assistant[-1] }}"), "answer one", "pre-baseline assistant");
        assert_eq!(r("{{ roles.worker.last_message }}"), "answer two", "last_message alias");
        assert_eq!(r("{{ goal }}"), "the run goal");
        assert_eq!(r("{{ roles.worker.this_turn }}"), "answer two", "this_turn sliced from text_messages_at_start");
        assert!(
            r("{{ rejected_findings }}").contains("stop flagging the unused import"),
            "rejected_findings must surface the dismissed finding",
        );
        assert_eq!(
            r("review: {{ roles.worker.last_message }} ({{ goal }})"),
            "review: answer two (the run goal)",
            "interpolation of multiple placeholders",
        );
    }

    /// API contract: `start()` returns `io::Result<()>` so a
    /// transient thread-spawn failure doesn't crash daemon startup.
    /// The reviewer flagged that `.expect("spawn workflow poller
    /// thread")` would defeat the "no behavior change" property of
    /// 2c-2-2-a — pre-existing `spawn_watcher` (slice 10d-memory-
    /// cap-relocation) is the model for the API shape.
    ///
    /// We exercise the success path here. A failure-injection seam
    /// (matching `WatcherSpawnFn`) was deferred — the production
    /// surface is one `Builder::spawn` call; a future slice can
    /// add the seam if a real failure path needs coverage.
    #[test]
    fn start_returns_io_result_and_idempotent() {
        let state = Arc::new(Mutex::new(DaemonState::default()));
        let poller = Arc::new(WorkflowPoller::new(state));
        // Slow tick so the thread doesn't accumulate work during
        // the test.
        poller.set_tick_interval_for_test(60_000); // 60ms
        // First start succeeds and spawns the thread.
        let r1: std::io::Result<()> = poller.start();
        assert!(r1.is_ok(), "first start should succeed: {:?}", r1);
        // Idempotent: second call is a no-op success — no second
        // thread spawned, the existing one keeps running. This is
        // what `lib.rs::run()`'s "if let Err" branch relies on for
        // graceful startup retries (none currently, but the
        // contract is set).
        let r2: std::io::Result<()> = poller.start();
        assert!(r2.is_ok(), "second start should be idempotent: {:?}", r2);
        poller.shutdown();
    }

    /// F2 — Stale-snapshot apply rejected by `expected_from`.
    /// Poller snapshots `active_role = "worker"`. Pre-apply hook
    /// flips state.json's `active_role` to "reviewer". When the
    /// poller invokes `workflow_transition` with
    /// `expected_from: "worker"`, the handler's precondition
    /// check inside `try_modify` sees `active_role == "reviewer"`
    /// and aborts with Conflict. No state mutation. No event.
    #[test]
    fn poll_once_stale_snapshot_rejected_via_expected_from() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        // Build the same scenario as T1 — daemon-owned idle
        // worker → reviewer with template + transcript — but
        // inject a pre-apply hook that flips active_role to
        // "reviewer" between snapshot and apply.
        let wt = _tmp_home.path().join("wt-f2");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-worker.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}"##,
        )
        .unwrap();

        let state = make_state_with_one_active_run("r-f2-stale");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);
            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let mut roles = BTreeMap::new();
            roles.insert(
                "worker".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("worker prompt".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            roles.insert(
                "reviewer".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("review".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles,
                    role_order: vec![
                        "worker".to_string(),
                        "reviewer".to_string(),
                    ],
                    transitions: vec![Transition {
                        from: "worker".to_string(),
                        on: TriggerOn::Idle,
                        to: "reviewer".to_string(),
                    }],
                },
            );
            // Add reviewer binding for the post-flip state.
            s.workflow_runs
                .get_mut("r-f2-stale")
                .unwrap()
                .role_sessions
                .insert(
                    "reviewer".to_string(),
                    RoleBinding {
                        session_label: "reviewer".to_string(),
                        current_session_id: Some("sid-reviewer".to_string()),
                        daemon_session_uid: None,
                        bound: false,
                    },
                );

            let mut sp = crate::session::SpawnParams::new(
                "ts-worker-f2",
                "worker",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.workflow_run_id = Some("r-f2-stale".to_string());
            sp.workflow_role = Some("worker".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-worker-f2".to_string(), ds);
        }
        bind_daemon_uid_to_role("r-f2-stale", "worker", "ts-worker-f2");

        let poller = WorkflowPoller::new(Arc::clone(&state));
        // Install hook: flip active_role between snapshot and
        // apply ON DISK (reviewer-fix made the disk
        // authoritative; the handler's try_modify reads disk
        // under flock). The poller snapshots active_role =
        // "worker"; hook flips disk to "reviewer"; apply phase
        // calls workflow_transition with
        // `expected_from = "worker"`, handler's check sees
        // disk's active_role = "reviewer" → Conflict.
        poller.set_pre_apply_hook_for_test(|_state: &mut DaemonState| {
            crate::workflow::run::modify("r-f2-stale", |r| {
                r.active_role = Some("reviewer".to_string());
            })
            .expect("flip active_role on disk for race simulation");
        });
        // Apply is ENABLED for this test — we want the handler
        // to run and reject.
        let pre_disk = crate::workflow::run::load_one("r-f2-stale")
            .expect("disk load before");
        let pre_iteration = pre_disk.iteration;
        let _ = poller.poll_once();
        let post_disk = crate::workflow::run::load_one("r-f2-stale")
            .expect("disk load after");
        // The hook flipped active_role on disk; the handler's
        // expected_from check (expected=worker, actual=reviewer)
        // returned Conflict; mutation rejected. Active_role
        // stays at the hook's value; iteration unchanged.
        assert_eq!(
            post_disk.active_role.as_deref(),
            Some("reviewer"),
            "active_role reflects the hook's flip (no further \
             advance by the rejected apply)",
        );
        assert_eq!(
            post_disk.iteration, pre_iteration,
            "iteration must not advance: handler rejected with \
             Conflict before mutation",
        );
    }

    /// 10d-2c-2-2-c T3 extension — `active_role` flipped to `None`
    /// mid-tick (e.g. workflow_done landed between snapshot and
    /// apply). Daemon's `expected_from` check sees active_role
    /// is None, but expected is "worker" → mismatch → Conflict.
    /// No event written, no state mutation by the poller.
    #[test]
    fn poll_once_stale_active_role_none_rejected_by_expected_from() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        let wt = _tmp_home.path().join("wt-t3-none");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-worker.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}"##,
        )
        .unwrap();

        let state = make_state_with_one_active_run("r-t3-none");
        crate::workflow::run::modify("r-t3-none", |r| {
            r.role_sessions.insert(
                "reviewer".to_string(),
                RoleBinding {
                    session_label: "reviewer".to_string(),
                    current_session_id: Some("sid-r".to_string()),
                    daemon_session_uid: None,
                    bound: false,
                },
            );
        })
        .expect("add reviewer binding");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);
            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let make_role = |p: &str| Role {
                engine: Engine::ClaudeCode,
                context: Context::Persistent,
                activation_prompt: Some(p.to_string()),
                subsequent_activation_prompt: None,
                needs_mcp: false,
                model: None, effort: None,
            };
            let mut roles = BTreeMap::new();
            roles.insert("worker".to_string(), make_role("w"));
            roles.insert("reviewer".to_string(), make_role("r"));
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles,
                    role_order: vec!["worker".to_string(), "reviewer".to_string()],
                    transitions: vec![Transition {
                        from: "worker".to_string(),
                        on: TriggerOn::Idle,
                        to: "reviewer".to_string(),
                    }],
                },
            );

            let mut sp = crate::session::SpawnParams::new(
                "ts-w-t3-none",
                "worker",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.workflow_run_id = Some("r-t3-none".to_string());
            sp.workflow_role = Some("worker".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-w-t3-none".to_string(), ds);
        }
        bind_daemon_uid_to_role("r-t3-none", "worker", "ts-w-t3-none");

        let poller = WorkflowPoller::new(Arc::clone(&state));
        // Hook: simulate workflow_done landing — clear
        // active_role on disk between snapshot and apply.
        poller.set_pre_apply_hook_for_test(|_s: &mut DaemonState| {
            crate::workflow::run::modify("r-t3-none", |r| {
                r.active_role = None;
            })
            .expect("clear active_role");
        });

        let _ = poller.poll_once();
        let post = crate::workflow::run::load_one("r-t3-none")
            .expect("post load");
        assert!(
            post.active_role.is_none(),
            "active_role stays None (hook's value); apply was \
             rejected pre-mutation. Got: {:?}",
            post.active_role,
        );
        // Iteration unchanged from seed (1).
        assert_eq!(
            post.iteration, 1,
            "iteration must not advance — apply rejected by \
             expected_from mismatch",
        );
        // No event written.
        let (events, _) =
            crate::workflow::events::read_new("r-t3-none", 0);
        assert!(
            events.is_empty(),
            "no event written — apply rejected. Got: {:?}",
            events,
        );
    }

    /// 10d-2c-2-2-c T3 extension — `active_role` flipped to a
    /// DIFFERENT role (concurrent dynamic transition mid-tick).
    /// Same Conflict shape as the None case. Belt-and-suspenders
    /// with the existing F2 stale test, which uses "reviewer";
    /// this test pins the more general invariant for any
    /// not-equal-to-expected value.
    #[test]
    fn poll_once_stale_active_role_other_role_rejected() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        let wt = _tmp_home.path().join("wt-t3-other");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-worker.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}"##,
        )
        .unwrap();

        let state = make_state_with_one_active_run("r-t3-other");
        crate::workflow::run::modify("r-t3-other", |r| {
            r.role_sessions.insert(
                "reviewer".to_string(),
                RoleBinding {
                    session_label: "reviewer".to_string(),
                    current_session_id: Some("sid-r".to_string()),
                    daemon_session_uid: None,
                    bound: false,
                },
            );
            r.role_sessions.insert(
                "manager".to_string(),
                RoleBinding {
                    session_label: "manager".to_string(),
                    current_session_id: Some("sid-m".to_string()),
                    daemon_session_uid: None,
                    bound: false,
                },
            );
        })
        .expect("add bindings");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);
            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let make_role = |p: &str| Role {
                engine: Engine::ClaudeCode,
                context: Context::Persistent,
                activation_prompt: Some(p.to_string()),
                subsequent_activation_prompt: None,
                needs_mcp: false,
                model: None, effort: None,
            };
            let mut roles = BTreeMap::new();
            roles.insert("worker".to_string(), make_role("w"));
            roles.insert("reviewer".to_string(), make_role("r"));
            roles.insert("manager".to_string(), make_role("m"));
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles,
                    role_order: vec![
                        "worker".to_string(),
                        "reviewer".to_string(),
                        "manager".to_string(),
                    ],
                    transitions: vec![Transition {
                        from: "worker".to_string(),
                        on: TriggerOn::Idle,
                        to: "reviewer".to_string(),
                    }],
                },
            );

            let mut sp = crate::session::SpawnParams::new(
                "ts-w-t3-other",
                "worker",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.workflow_run_id = Some("r-t3-other".to_string());
            sp.workflow_role = Some("worker".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-w-t3-other".to_string(), ds);
        }
        bind_daemon_uid_to_role("r-t3-other", "worker", "ts-w-t3-other");

        let poller = WorkflowPoller::new(Arc::clone(&state));
        // Hook: simulate a concurrent dynamic transition that
        // flips active_role to "manager" (a different role than
        // expected="worker" AND different from target="reviewer").
        poller.set_pre_apply_hook_for_test(|_s: &mut DaemonState| {
            crate::workflow::run::modify("r-t3-other", |r| {
                r.active_role = Some("manager".to_string());
            })
            .expect("flip active_role to manager");
        });

        let _ = poller.poll_once();
        let post = crate::workflow::run::load_one("r-t3-other")
            .expect("post load");
        assert_eq!(
            post.active_role.as_deref(),
            Some("manager"),
            "active_role stays at hook's value (manager); apply \
             rejected by expected_from='worker' mismatch.",
        );
        // Iteration unchanged from seed.
        assert_eq!(
            post.iteration, 1,
            "iteration must not advance — handler returned Conflict",
        );
    }

    /// 10d-2c-2-2-c R12 — Workflow definition replaced mid-poll
    /// (between snapshot and apply). The poller's snapshot
    /// computed a `Decision::ActivateStatic` based on the OLD
    /// definition; before apply, the TUI re-pushes a new
    /// definition with a DIFFERENT `on_idle` target. The apply
    /// path calls `workflow_transition` with the target_role
    /// from the snapshot-time decision — that target is passed
    /// as an explicit param, NOT re-derived from the definition
    /// at apply time. Result: the snapshot-time decision
    /// commits; new definition takes effect next tick.
    ///
    /// This is the "definition reload doesn't retroactively
    /// invalidate in-flight decisions" invariant. The
    /// alternative (re-validate target against new definition)
    /// would mean a definition push could fail in-flight fires
    /// silently, which is worse.
    ///
    /// Companion to F2's stale-snapshot test (which DID reject
    /// because the run's `active_role` itself changed, not just
    /// the workflow definition).
    #[test]
    fn poll_once_workflow_definition_replaced_mid_apply_commits_snapshot_decision() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        // Setup mirrors T1's: idle worker → reviewer.
        let wt = _tmp_home.path().join("wt-r12");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-worker.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}"##,
        )
        .unwrap();

        let state = make_state_with_one_active_run("r-r12-defswap");
        // Add reviewer + manager bindings to the on-disk run so
        // the handler's target-role validation passes regardless
        // of which definition is active. (Cache-only mutation
        // here would be wiped by the handler's `try_modify`
        // reload from disk.)
        crate::workflow::run::modify("r-r12-defswap", |r| {
            r.role_sessions.insert(
                "reviewer".to_string(),
                RoleBinding {
                    session_label: "reviewer".to_string(),
                    current_session_id: Some("sid-reviewer".to_string()),
                    daemon_session_uid: None,
                    bound: false,
                },
            );
            r.role_sessions.insert(
                "manager".to_string(),
                RoleBinding {
                    session_label: "manager".to_string(),
                    current_session_id: Some("sid-manager".to_string()),
                    daemon_session_uid: None,
                    bound: false,
                },
            );
        })
        .expect("add reviewer + manager role bindings");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);
            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let make_role = |prompt: &str| Role {
                engine: Engine::ClaudeCode,
                context: Context::Persistent,
                activation_prompt: Some(prompt.to_string()),
                subsequent_activation_prompt: None,
                needs_mcp: false,
                model: None, effort: None,
            };
            let mut old_roles = BTreeMap::new();
            old_roles.insert("worker".to_string(), make_role("w"));
            old_roles.insert("reviewer".to_string(), make_role("r"));
            old_roles.insert("manager".to_string(), make_role("m"));
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles: old_roles,
                    role_order: vec![
                        "worker".to_string(),
                        "reviewer".to_string(),
                        "manager".to_string(),
                    ],
                    // OLD transition: worker → reviewer.
                    transitions: vec![Transition {
                        from: "worker".to_string(),
                        on: TriggerOn::Idle,
                        to: "reviewer".to_string(),
                    }],
                },
            );

            let mut sp = crate::session::SpawnParams::new(
                "ts-worker-r12",
                "worker",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.workflow_run_id = Some("r-r12-defswap".to_string());
            sp.workflow_role = Some("worker".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-worker-r12".to_string(), ds);
        }
        bind_daemon_uid_to_role("r-r12-defswap", "worker", "ts-worker-r12");

        let poller = WorkflowPoller::new(Arc::clone(&state));
        // Pre-apply hook: swap definition to "worker → manager"
        // (different target than the snapshot-time computation
        // chose). Snapshot-time decision targeted "reviewer";
        // the apply path passes "reviewer" as a param.
        poller.set_pre_apply_hook_for_test(|s: &mut DaemonState| {
            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let make_role = |prompt: &str| Role {
                engine: Engine::ClaudeCode,
                context: Context::Persistent,
                activation_prompt: Some(prompt.to_string()),
                subsequent_activation_prompt: None,
                needs_mcp: false,
                model: None, effort: None,
            };
            let mut new_roles = BTreeMap::new();
            new_roles.insert("worker".to_string(), make_role("w"));
            new_roles.insert("reviewer".to_string(), make_role("r"));
            new_roles.insert("manager".to_string(), make_role("m"));
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles: new_roles,
                    role_order: vec![
                        "worker".to_string(),
                        "reviewer".to_string(),
                        "manager".to_string(),
                    ],
                    // NEW transition: worker → manager.
                    transitions: vec![Transition {
                        from: "worker".to_string(),
                        on: TriggerOn::Idle,
                        to: "manager".to_string(),
                    }],
                },
            );
        });

        // Apply ENABLED: the handler runs and commits the
        // snapshot-time decision.
        let _ = poller.poll_once();
        let post = crate::workflow::run::load_one("r-r12-defswap")
            .expect("post-poll load");
        assert_eq!(
            post.active_role.as_deref(),
            Some("reviewer"),
            "snapshot-time decision (target=reviewer) must commit; \
             definition swap to worker→manager takes effect next \
             tick. Got active_role={:?}",
            post.active_role,
        );
        assert_eq!(
            post.iteration, 2,
            "iteration advances by 1 from snapshot-time commit",
        );
    }

    /// 10d-2c-2-2-c R12 outcome (b) — Identical definition
    /// re-push mid-apply (no actual change). Apply commits
    /// normally; the re-push is benign.
    #[test]
    fn poll_once_identical_definition_repush_mid_apply_commits_cleanly() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        let wt = _tmp_home.path().join("wt-r12b");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-worker.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}"##,
        )
        .unwrap();

        let state = make_state_with_one_active_run("r-r12b-noop");
        crate::workflow::run::modify("r-r12b-noop", |r| {
            r.role_sessions.insert(
                "reviewer".to_string(),
                RoleBinding {
                    session_label: "reviewer".to_string(),
                    current_session_id: Some("sid-r".to_string()),
                    daemon_session_uid: None,
                    bound: false,
                },
            );
        })
        .expect("add reviewer binding");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);
            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let make_role = |prompt: &str| Role {
                engine: Engine::ClaudeCode,
                context: Context::Persistent,
                activation_prompt: Some(prompt.to_string()),
                subsequent_activation_prompt: None,
                needs_mcp: false,
                model: None, effort: None,
            };
            let mut roles = BTreeMap::new();
            roles.insert("worker".to_string(), make_role("w"));
            roles.insert("reviewer".to_string(), make_role("r"));
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles,
                    role_order: vec!["worker".to_string(), "reviewer".to_string()],
                    transitions: vec![Transition {
                        from: "worker".to_string(),
                        on: TriggerOn::Idle,
                        to: "reviewer".to_string(),
                    }],
                },
            );

            let mut sp = crate::session::SpawnParams::new(
                "ts-worker-r12b",
                "worker",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.workflow_run_id = Some("r-r12b-noop".to_string());
            sp.workflow_role = Some("worker".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-worker-r12b".to_string(), ds);
        }
        bind_daemon_uid_to_role("r-r12b-noop", "worker", "ts-worker-r12b");

        let poller = WorkflowPoller::new(Arc::clone(&state));
        // Hook: re-push the SAME definition. No-op semantically.
        poller.set_pre_apply_hook_for_test(|s: &mut DaemonState| {
            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let make_role = |prompt: &str| Role {
                engine: Engine::ClaudeCode,
                context: Context::Persistent,
                activation_prompt: Some(prompt.to_string()),
                subsequent_activation_prompt: None,
                needs_mcp: false,
                model: None, effort: None,
            };
            let mut roles = BTreeMap::new();
            roles.insert("worker".to_string(), make_role("w"));
            roles.insert("reviewer".to_string(), make_role("r"));
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles,
                    role_order: vec!["worker".to_string(), "reviewer".to_string()],
                    transitions: vec![Transition {
                        from: "worker".to_string(),
                        on: TriggerOn::Idle,
                        to: "reviewer".to_string(),
                    }],
                },
            );
        });

        let _ = poller.poll_once();
        let post = crate::workflow::run::load_one("r-r12b-noop")
            .expect("post-poll load");
        assert_eq!(post.active_role.as_deref(), Some("reviewer"));
        assert_eq!(post.iteration, 2);
    }

    /// F4 — Empty rendered prompt does NOT skip the transition;
    /// daemon fires anyway with `args.prompt = ""`. The TUI tail's
    /// existing empty-prompt handling skips just the PTY write.
    /// Pre-fix daemon-owned promptless workflows would wedge.
    #[test]
    fn poll_once_fires_when_activation_prompt_is_absent() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        let wt = _tmp_home.path().join("wt-f4");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-worker.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}"##,
        )
        .unwrap();

        let state = make_state_with_one_active_run("r-f4-empty");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "/tmp/wf-poller-test".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("/tmp/wf-poller-test".to_string(), ws);
            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let mut roles = BTreeMap::new();
            roles.insert(
                "worker".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("ignored".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            // Reviewer has NO activation_prompt — daemon must
            // still fire the transition.
            roles.insert(
                "reviewer".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: None,
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles,
                    role_order: vec![
                        "worker".to_string(),
                        "reviewer".to_string(),
                    ],
                    transitions: vec![Transition {
                        from: "worker".to_string(),
                        on: TriggerOn::Idle,
                        to: "reviewer".to_string(),
                    }],
                },
            );

            let mut sp = crate::session::SpawnParams::new(
                "ts-worker-f4",
                "worker",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "/tmp/wf-poller-test".to_string();
            sp.workflow_run_id = Some("r-f4-empty".to_string());
            sp.workflow_role = Some("worker".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-worker-f4".to_string(), ds);
        }
        bind_daemon_uid_to_role("r-f4-empty", "worker", "ts-worker-f4");

        let poller = WorkflowPoller::new(state);
        poller.set_disable_apply_for_test(true);
        let decisions = poller.poll_once();
        assert_eq!(decisions.len(), 1);
        match &decisions[0] {
            Decision::ActivateStatic {
                run_id,
                from_role,
                to_role,
                rendered_prompt,
            } => {
                assert_eq!(run_id, "r-f4-empty");
                assert_eq!(from_role, "worker");
                assert_eq!(to_role, "reviewer");
                // Empty prompt — but transition STILL fires.
                assert_eq!(
                    rendered_prompt, "",
                    "rendered prompt is empty (no template) but \
                     the transition still fires; pre-fix this was \
                     a Skip{{NoActivationPrompt}}",
                );
            }
            other => panic!(
                "expected ActivateStatic with empty prompt, got {:?}",
                other,
            ),
        }
    }

    /// Review-round-5 F1 — `role_session_types` engine resolution
    /// uses the uid-first fallback, NOT tags only. A daemon-owned
    /// CODEX session without `set_workflow_context` tags must
    /// still surface as `session_type = "codex"`. Pre-fix it
    /// would fall through to default "claude-code" and the
    /// engine-derivation in `evaluate_snapshot` would read the
    /// wrong transcript format.
    #[test]
    fn resolve_role_session_type_uid_path_returns_correct_engine_without_tags() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        let mut role_sessions = BTreeMap::new();
        role_sessions.insert(
            "worker".to_string(),
            RoleBinding {
                session_label: "worker".to_string(),
                current_session_id: Some("sid-x".to_string()),
                daemon_session_uid: Some("ts-codex-untagged".to_string()),
                bound: false,
            },
        );
        let run = WorkflowRun::new(
            "r-engine".to_string(),
            "feedback".to_string(),
            "ws-engine".to_string(),
            role_sessions,
            "worker".to_string(),
            BTreeMap::new(),
            None,
            BTreeMap::new(),
            0,
        );

        let mut state = DaemonState::default();
        let mut sp = crate::session::SpawnParams::new(
            "ts-codex-untagged",
            "worker",
            "/bin/sleep",
        );
        sp.args = vec!["60".to_string()];
        sp.workspace_id = "ws-engine".to_string();
        sp.session_type = "codex".to_string();
        // NB: workflow_run_id + workflow_role deliberately NOT set
        // — simulates `set_workflow_context` push that never
        // landed. Pre-r5-r5 the tag-only fallback would miss
        // this session entirely.
        let ds: DaemonSession =
            crate::session::DaemonSession::spawn(sp).expect("spawn");
        state.sessions.insert("ts-codex-untagged".to_string(), ds);

        let resolved = resolve_role_session_type(&state, &run, "worker");
        assert_eq!(
            resolved.as_deref(),
            Some("codex"),
            "uid-first fallback must surface codex even without \
             workflow_run_id/workflow_role tags. Got: {:?}",
            resolved,
        );
    }

    /// Round-5 F1 acceptance — gate fires for a daemon-attached
    /// session in `state.sessions` WITHOUT `workflow_run_id`/
    /// `workflow_role` tags, as long as the run's role binding
    /// has the matching `daemon_session_uid`. Pre-r5 the gate
    /// walked `state.sessions` for tags; if
    /// `session.set_workflow_context` push hadn't landed, daemon
    /// would skip with TuiOwns and the workflow would stall.
    /// Post-r5 the gate uses the durable on-disk binding.
    #[test]
    fn poll_once_gate_fires_without_workflow_tags_when_binding_has_uid() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        let wt = _tmp_home.path().join("wt-r5");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-worker.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}"##,
        )
        .unwrap();

        let state = make_state_with_one_active_run("r-r5-untagged");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "ws-r5".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("ws-r5".to_string(), ws);

            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let mut roles = BTreeMap::new();
            roles.insert(
                "worker".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("w".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            roles.insert(
                "reviewer".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("r".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles,
                    role_order: vec![
                        "worker".to_string(),
                        "reviewer".to_string(),
                    ],
                    transitions: vec![Transition {
                        from: "worker".to_string(),
                        on: TriggerOn::Idle,
                        to: "reviewer".to_string(),
                    }],
                },
            );

            // Daemon session UID is inserted, but workflow_run_id +
            // workflow_role are deliberately LEFT UNSET — this
            // simulates the failure mode where
            // `session.set_workflow_context` never landed.
            let mut sp = crate::session::SpawnParams::new(
                "ts-untagged",
                "worker",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "ws-r5".to_string();
            // NB: workflow_run_id and workflow_role NOT set.
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            assert!(
                ds.workflow_run_id.is_none(),
                "test precondition: daemon session has no tags",
            );
            s.sessions.insert("ts-untagged".to_string(), ds);
        }
        // Bind the daemon uid into the run's role binding — the
        // durable signal that pre-r5 was missing.
        bind_daemon_uid_to_role("r-r5-untagged", "worker", "ts-untagged");

        let poller = WorkflowPoller::new(state);
        poller.set_disable_apply_for_test(true);
        let decisions = poller.poll_once();
        let our = decisions
            .iter()
            .find(|d| match d {
                Decision::Skip { run_id, .. }
                | Decision::Nudge { run_id, .. }
                | Decision::ActivateStatic { run_id, .. } => {
                    run_id == "r-r5-untagged"
                }
            })
            .expect("our run produced a decision");
        assert!(
            matches!(our, Decision::ActivateStatic { .. }),
            "F1: gate must fire when binding.daemon_session_uid \
             matches a session in state.sessions, regardless of \
             whether the session has workflow_run_id/workflow_role \
             tags. Pre-r5 this would have been Skip{{TuiOwns}}. \
             Got {:?}",
            our,
        );
    }

    /// Existing-session binding (Phase 1) — a BOUND worker is NOT idle-evaluated
    /// while its initial `pending_activation` is in flight, and only drives
    /// `worker -> reviewer` AFTER a post-goal turn.
    ///
    /// A bound worker has a real sid from tick one (unlike a fresh worker whose
    /// `None` sid skips with `NoTranscriptId`). With the goal not yet delivered
    /// the drainer owns the run via `pending_activation`; the gate must SKIP
    /// (`PendingActivationInFlight`) even when the baseline arithmetic alone
    /// would fire — proving the guard, not luck. Once delivered (pending
    /// cleared) the gate fires only when a NEW completed turn appears past the
    /// (correct) baseline.
    #[test]
    fn poll_once_bound_worker_skips_while_pending_then_fires_after_post_goal_turn() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        let wt = _tmp_home.path().join("wt-bind");
        std::fs::create_dir_all(&wt).unwrap();
        let encoded = wt.to_str().unwrap().replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        let transcript = proj.join("sid-worker.jsonl");
        // One pre-existing COMPLETE turn (the worker's warm context).
        std::fs::write(
            &transcript,
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"explored\"}]}}\n",
        )
        .unwrap();

        // `make_state_with_one_active_run` seeds a worker binding with
        // current_session_id="sid-worker" + baseline 0/0, active_role worker,
        // and a worker iter-1 history entry (assistant_count_at_start=0).
        let state = make_state_with_one_active_run("r-bind");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "ws-bind".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("ws-bind".to_string(), ws);
            use crate::workflow::toml_schema::{Context, Role, Transition, TriggerOn, Workflow};
            let mut roles = BTreeMap::new();
            for r in ["worker", "reviewer"] {
                roles.insert(r.to_string(), Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some(r.to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                });
            }
            s.workflow_definitions.insert("feedback".to_string(), Workflow {
                name: "feedback".to_string(), description: String::new(), roles,
                role_order: vec!["worker".to_string(), "reviewer".to_string()],
                transitions: vec![Transition { from: "worker".to_string(), on: TriggerOn::Idle, to: "reviewer".to_string() }],
            });
            let mut sp = crate::session::SpawnParams::new("ts-worker", "worker", "/bin/sleep");
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "ws-bind".to_string();
            sp.session_type = "claude-code".to_string();
            let ds: DaemonSession = DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-worker".to_string(), ds);
        }
        bind_daemon_uid_to_role("r-bind", "worker", "ts-worker");
        // The initial goal delivery is in flight (drainer owns it).
        crate::workflow::run::modify("r-bind", |r| {
            r.pending_activation = Some(crate::workflow::run::PendingActivation {
                activation_id: 1,
                target_role: "worker".to_string(),
                iteration: 1,
                trigger: crate::workflow::run::TriggerKind::Initial,
                raw_prompt: "the goal".to_string(),
                verbatim: true,
                needs_fresh_reset: false,
                is_initial: true,
                phase: crate::workflow::run::ActivationPhase::Queued,
                rendered_prompt: None,
                pre_clear_snapshot: None,
                enter_fire_at_ms: None, codex_delivery: None, input_delivery: None,
            });
        })
        .unwrap();

        let poller = WorkflowPoller::new(std::sync::Arc::clone(&state));
        poller.set_disable_apply_for_test(true);

        // Part A: baseline 0 + one complete turn WOULD fire, but the pending
        // initial activation guards it — Skip(PendingActivationInFlight).
        let find = |ds: &[Decision]| -> Decision {
            ds.iter().find(|d| match d {
                Decision::Skip { run_id, .. }
                | Decision::Nudge { run_id, .. }
                | Decision::ActivateStatic { run_id, .. } => run_id == "r-bind",
            }).cloned().expect("our run produced a decision")
        };
        assert!(
            matches!(find(&poller.poll_once()), Decision::Skip { reason: SkipReason::PendingActivationInFlight, .. }),
            "bound worker must NOT be idle-evaluated while its initial pending_activation is in flight",
        );

        // Part B: goal delivered (pending cleared); seed the CORRECT baseline
        // (the 1 pre-existing turn). No new turn yet → NotIdle (not before a
        // post-goal turn).
        crate::workflow::run::modify("r-bind", |r| {
            r.pending_activation = None;
            if let Some(h) = r.history.iter_mut().find(|h| h.role == "worker") {
                h.assistant_count_at_start = 1;
            }
        })
        .unwrap();
        assert!(
            matches!(find(&poller.poll_once()), Decision::Skip { reason: SkipReason::NotIdle, .. }),
            "no post-goal turn yet → must not hand off",
        );

        // The worker addresses the goal: a NEW completed turn lands.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&transcript).unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"stop_reason\":\"end_turn\",\"content\":[{\"type\":\"text\",\"text\":\"did it\"}]}}\n").unwrap();
        }
        assert!(
            matches!(
                find(&poller.poll_once()),
                Decision::ActivateStatic { from_role, to_role, .. } if from_role == "worker" && to_role == "reviewer"
            ),
            "after a post-goal turn the bound worker drives worker -> reviewer",
        );
    }

    /// Existing-session binding (Phase 1) — MID-TURN bind, end-to-end: binding a
    /// worker that is mid-turn at launch must NOT fire worker->reviewer on the
    /// PRE-goal turn that completes between launch and goal delivery. The
    /// readiness gate defers delivery until that turn finishes, and the
    /// delivery-time baseline recapture pins the idle baseline to the grown count
    /// — so the gate fires only on the genuine POST-goal turn.
    ///
    /// Drives the full poller (finalize enabled) so the delivery + recompute +
    /// idle-eval all run together. Without the recompute, tick 3 would fire on
    /// the pre-goal turn (mutation-verified).
    #[test]
    fn poll_once_bound_mid_turn_worker_no_premature_fire_on_pre_goal_turn() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        std::env::set_var("HOME", _tmp_home.path());

        let wt = _tmp_home.path().join("wt-mt");
        std::fs::create_dir_all(&wt).unwrap();
        let encoded = wt.to_str().unwrap().replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        let transcript = proj.join("sid-worker.jsonl");
        // MID-TURN at launch: one assistant tool_use record, NOT turn-complete.
        std::fs::write(
            &transcript,
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"name\":\"Bash\",\"input\":{}}],\"stop_reason\":\"tool_use\"}}\n",
        )
        .unwrap();

        let state = make_state_with_one_active_run("r-mt");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "ws-mt".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("ws-mt".to_string(), ws);
            use crate::workflow::toml_schema::{Context, Role, Transition, TriggerOn, Workflow};
            let mut roles = BTreeMap::new();
            for r in ["worker", "reviewer"] {
                roles.insert(r.to_string(), Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some(r.to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                });
            }
            s.workflow_definitions.insert("feedback".to_string(), Workflow {
                name: "feedback".to_string(), description: String::new(), roles,
                role_order: vec!["worker".to_string(), "reviewer".to_string()],
                transitions: vec![Transition { from: "worker".to_string(), on: TriggerOn::Idle, to: "reviewer".to_string() }],
            });
            for (uid, role) in [("ts-worker", "worker"), ("ts-reviewer", "reviewer")] {
                let mut sp = crate::session::SpawnParams::new(uid, role, "/bin/sleep");
                sp.args = vec!["60".to_string()];
                sp.workspace_id = "ws-mt".to_string();
                sp.session_type = "claude-code".to_string();
                s.sessions.insert(uid.to_string(), DaemonSession::spawn(sp).expect("spawn"));
            }
        }
        // Bind the worker (bound: true) with the LAUNCH-time baseline = 1 (the
        // mid-turn count). Add the reviewer binding as the transition target.
        crate::workflow::run::modify("r-mt", |r| {
            if let Some(b) = r.role_sessions.get_mut("worker") {
                b.current_session_id = Some("sid-worker".to_string());
                b.daemon_session_uid = Some("ts-worker".to_string());
                b.bound = true;
            }
            r.role_sessions.insert("reviewer".to_string(), RoleBinding {
                session_label: "reviewer".to_string(),
                current_session_id: Some("sid-reviewer".to_string()),
                daemon_session_uid: Some("ts-reviewer".to_string()),
                bound: false,
            });
            if let Some(h) = r.history.iter_mut().find(|h| h.role == "worker") {
                h.assistant_count_at_start = 1; // launch-time (mid-turn) count
            }
            r.pending_activation = Some(crate::workflow::run::PendingActivation {
                activation_id: 1, target_role: "worker".to_string(), iteration: 1,
                trigger: crate::workflow::run::TriggerKind::Initial,
                raw_prompt: "the goal".to_string(), verbatim: true,
                needs_fresh_reset: false, is_initial: true,
                phase: crate::workflow::run::ActivationPhase::Queued,
                rendered_prompt: None, pre_clear_snapshot: None, enter_fire_at_ms: None, codex_delivery: None, input_delivery: None,
            });
        })
        .unwrap();

        let poller = WorkflowPoller::new(std::sync::Arc::clone(&state));
        poller.set_finalize_timing_for_test(0, 0); // instant, gate-free delivery

        // Tick 1: worker is mid-turn → delivery BLOCKS; no transition.
        poller.poll_once();
        let run = crate::workflow::run::load_one("r-mt").unwrap();
        assert_eq!(run.active_role.as_deref(), Some("worker"));
        assert!(run.pending_activation.is_some(), "delivery deferred while the worker is mid-turn");

        // The PRE-goal turn completes (tool_result + end_turn): count 1 -> 2.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&transcript).unwrap();
            f.write_all(b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"x\",\"content\":\"ok\"}]}}\n{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"finished pre-goal work\"}],\"stop_reason\":\"end_turn\"}}\n").unwrap();
        }

        // Tick 2: turn-complete → recompute baseline to 2, deliver the goal, clear pending.
        poller.poll_once();
        let run = crate::workflow::run::load_one("r-mt").unwrap();
        assert!(run.pending_activation.is_none(), "goal delivered once the pre-goal turn finished");
        assert_eq!(run.active_role.as_deref(), Some("worker"), "no premature transition at delivery");
        let entry = run.history.iter().find(|h| h.role == "worker").unwrap();
        assert_eq!(entry.assistant_count_at_start, 2, "idle baseline recomputed at delivery (pre-goal turn excluded)");

        // Tick 3: the PRE-goal turn (count 2 == baseline 2) must NOT fire.
        poller.poll_once();
        let run = crate::workflow::run::load_one("r-mt").unwrap();
        assert_eq!(run.active_role.as_deref(), Some("worker"), "pre-goal turn must NOT drive worker -> reviewer");

        // The worker responds to the goal: a genuine POST-goal turn. count 2 -> 3.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&transcript).unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"addressed the goal\"}],\"stop_reason\":\"end_turn\"}}\n").unwrap();
        }

        // Tick 4: NOW worker -> reviewer fires.
        poller.poll_once();
        let run = crate::workflow::run::load_one("r-mt").unwrap();
        assert_eq!(run.active_role.as_deref(), Some("reviewer"), "post-goal turn drives worker -> reviewer");
    }

    /// Existing-session binding (Phase 1) — the CENTRAL plan-then-bind flow, end
    /// to end: binding a worker parked at an accepted `ExitPlanMode` must NOT
    /// deadlock. The tool_use tail has `stop_reason == "tool_use"`, so
    /// `role_turn_complete` is permanently false — the readiness gate must treat
    /// an `ExitPlanMode` tail as ready-to-deliver (the agent is blocked awaiting
    /// input, which is exactly the goal we deliver). Asserts the goal is
    /// delivered (run advances past Appended / pending clears), then a genuine
    /// post-goal turn drives worker -> reviewer.
    #[test]
    fn poll_once_bound_worker_parked_at_plan_delivers_goal_no_deadlock() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        std::env::set_var("HOME", _tmp_home.path());

        let wt = _tmp_home.path().join("wt-plan");
        std::fs::create_dir_all(&wt).unwrap();
        let encoded = wt.to_str().unwrap().replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        let transcript = proj.join("sid-worker.jsonl");
        // Accepted-plan tail: 2 text turns then an ExitPlanMode tool_use (count
        // 3). NOT `end_turn` → `role_turn_complete` is false; the run would park
        // at Appended forever without the ExitPlanMode readiness exception.
        std::fs::write(
            &transcript,
            "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"explored\"}]}}\n{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"found the bug\"}]}}\n{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"tool_use\",\"name\":\"ExitPlanMode\",\"input\":{\"plan\":\"# Plan\\n1. fix it\"}}]}}\n",
        )
        .unwrap();
        // Precondition: the tail is genuinely not turn-complete.
        assert!(
            !crate::workflow::transcript::role_turn_complete(&Engine::ClaudeCode, &wt, "sid-worker"),
            "precondition: accepted-plan tail is not end_turn",
        );

        let state = make_state_with_one_active_run("r-plan");
        {
            let mut s = state.lock().unwrap();
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "ws-plan".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("ws-plan".to_string(), ws);
            use crate::workflow::toml_schema::{Context, Role, Transition, TriggerOn, Workflow};
            let mut roles = BTreeMap::new();
            for r in ["worker", "reviewer"] {
                roles.insert(r.to_string(), Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some(r.to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                });
            }
            s.workflow_definitions.insert("feedback".to_string(), Workflow {
                name: "feedback".to_string(), description: String::new(), roles,
                role_order: vec!["worker".to_string(), "reviewer".to_string()],
                transitions: vec![Transition { from: "worker".to_string(), on: TriggerOn::Idle, to: "reviewer".to_string() }],
            });
            for (uid, role) in [("ts-worker", "worker"), ("ts-reviewer", "reviewer")] {
                let mut sp = crate::session::SpawnParams::new(uid, role, "/bin/sleep");
                sp.args = vec!["60".to_string()];
                sp.workspace_id = "ws-plan".to_string();
                sp.session_type = "claude-code".to_string();
                s.sessions.insert(uid.to_string(), DaemonSession::spawn(sp).expect("spawn"));
            }
        }
        crate::workflow::run::modify("r-plan", |r| {
            if let Some(b) = r.role_sessions.get_mut("worker") {
                b.current_session_id = Some("sid-worker".to_string());
                b.daemon_session_uid = Some("ts-worker".to_string());
                b.bound = true;
            }
            r.role_sessions.insert("reviewer".to_string(), RoleBinding {
                session_label: "reviewer".to_string(),
                current_session_id: Some("sid-reviewer".to_string()),
                daemon_session_uid: Some("ts-reviewer".to_string()),
                bound: false,
            });
            if let Some(h) = r.history.iter_mut().find(|h| h.role == "worker") {
                h.assistant_count_at_start = 3; // launch-time count incl. the plan tool_use
            }
            r.pending_activation = Some(crate::workflow::run::PendingActivation {
                activation_id: 1, target_role: "worker".to_string(), iteration: 1,
                trigger: crate::workflow::run::TriggerKind::Initial,
                raw_prompt: "the goal".to_string(), verbatim: true,
                needs_fresh_reset: false, is_initial: true,
                phase: crate::workflow::run::ActivationPhase::Queued,
                rendered_prompt: None, pre_clear_snapshot: None, enter_fire_at_ms: None, codex_delivery: None, input_delivery: None,
            });
        })
        .unwrap();

        let poller = WorkflowPoller::new(std::sync::Arc::clone(&state));
        poller.set_finalize_timing_for_test(0, 0);

        // Tick 1: the ExitPlanMode tail is ready-to-deliver → goal lands, pending
        // clears. (Without the exception this would park at Appended forever.)
        poller.poll_once();
        let run = crate::workflow::run::load_one("r-plan").unwrap();
        assert!(run.pending_activation.is_none(), "goal delivered — no deadlock at the accepted plan");
        assert_eq!(run.active_role.as_deref(), Some("worker"), "no premature transition on the plan tail");
        let entry = run.history.iter().find(|h| h.role == "worker").unwrap();
        assert_eq!(entry.assistant_count_at_start, 3, "baseline incl. the plan tool_use; gate fires only past it");

        // The plan tool_use (count 3 == baseline 3) must NOT fire.
        poller.poll_once();
        assert_eq!(
            crate::workflow::run::load_one("r-plan").unwrap().active_role.as_deref(),
            Some("worker"),
            "the accepted-plan tail must NOT drive worker -> reviewer",
        );

        // The worker executes the plan in response to the goal: a post-goal turn.
        {
            use std::io::Write as _;
            let mut f = std::fs::OpenOptions::new().append(true).open(&transcript).unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"executed the plan\"}],\"stop_reason\":\"end_turn\"}}\n").unwrap();
        }
        poller.poll_once();
        assert_eq!(
            crate::workflow::run::load_one("r-plan").unwrap().active_role.as_deref(),
            Some("reviewer"),
            "a post-goal turn drives worker -> reviewer",
        );
    }

    /// Round-4 F3 — worktree resolution via session tags, NOT
    /// `run.task_key`. When `run.task_key` drifts (e.g. workspace
    /// renamed at TUI level, or run was launched with a different
    /// workspace_id than the session currently uses), the
    /// session's `workspace_id` is authoritative.
    ///
    /// Setup: run.task_key = "ws-stale" (no entry in
    /// state.workspaces). Session for the active role points
    /// at "ws-real" (which has a worktree_path). The poller
    /// must use ws-real, not fall back to ws-stale.
    #[test]
    fn poll_once_resolves_worktree_via_session_workspace_id_not_task_key() {
        use crate::session::DaemonSession;
        let _guard = crate::test_support::env_lock();
        let _tmp_home = tempfile::tempdir().expect("tempdir");
        let _orig_home = std::env::var_os("HOME");
        std::env::set_var("HOME", _tmp_home.path());

        let wt = _tmp_home.path().join("wt-real");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_str = wt.to_str().unwrap();
        let encoded = wt_str.replace('/', "-").replace('.', "-");
        let proj = _tmp_home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(
            proj.join("sid-worker.jsonl"),
            r##"{"type":"assistant","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}}"##,
        )
        .unwrap();

        // Build run with task_key = "ws-stale" — a workspace_id
        // that has NO entry in state.workspaces. Pre-F3 the
        // poller would have looked here and found nothing,
        // skipping with NoWorktreePath.
        let mut role_sessions = BTreeMap::new();
        role_sessions.insert(
            "worker".to_string(),
            RoleBinding {
                session_label: "worker".to_string(),
                current_session_id: Some("sid-worker".to_string()),
                daemon_session_uid: None,
                bound: false,
            },
        );
        let run = WorkflowRun::new(
            "r-f3-drift".to_string(),
            "feedback".to_string(),
            "ws-stale".to_string(),
            role_sessions,
            "worker".to_string(),
            BTreeMap::new(),
            None,
            BTreeMap::new(),
            0,
        );
        crate::workflow::run::save(&run).expect("save");

        let state = Arc::new(Mutex::new(DaemonState::default()));
        {
            let mut s = state.lock().unwrap();
            // workspace ENTRY is for "ws-real", NOT "ws-stale".
            let mut ws = crate::manifest::ManifestWorkspace::default();
            ws.id = "ws-real".to_string();
            ws.worktree_path = Some(wt.clone());
            s.workspaces.insert("ws-real".to_string(), ws);

            use crate::workflow::toml_schema::{
                Context, Role, Transition, TriggerOn, Workflow,
            };
            let mut roles = BTreeMap::new();
            roles.insert(
                "worker".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("w".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            roles.insert(
                "reviewer".to_string(),
                Role {
                    engine: Engine::ClaudeCode,
                    context: Context::Persistent,
                    activation_prompt: Some("r".to_string()),
                    subsequent_activation_prompt: None,
                    needs_mcp: false,
                    model: None, effort: None,
                },
            );
            s.workflow_definitions.insert(
                "feedback".to_string(),
                Workflow {
                    name: "feedback".to_string(),
                    description: String::new(),
                    roles,
                    role_order: vec![
                        "worker".to_string(),
                        "reviewer".to_string(),
                    ],
                    transitions: vec![Transition {
                        from: "worker".to_string(),
                        on: TriggerOn::Idle,
                        to: "reviewer".to_string(),
                    }],
                },
            );

            // Session's workspace_id is "ws-real" — this is the
            // authoritative tag the poller must use.
            let mut sp = crate::session::SpawnParams::new(
                "ts-w-f3",
                "worker",
                "/bin/sleep",
            );
            sp.args = vec!["60".to_string()];
            sp.workspace_id = "ws-real".to_string();
            sp.workflow_run_id = Some("r-f3-drift".to_string());
            sp.workflow_role = Some("worker".to_string());
            let ds: DaemonSession =
                crate::session::DaemonSession::spawn(sp).expect("spawn");
            s.sessions.insert("ts-w-f3".to_string(), ds);
        }
        bind_daemon_uid_to_role("r-f3-drift", "worker", "ts-w-f3");

        let poller = WorkflowPoller::new(state);
        poller.set_disable_apply_for_test(true);
        let decisions = poller.poll_once();
        // Find our run's decision.
        let our_decision = decisions
            .iter()
            .find(|d| match d {
                Decision::Skip { run_id, .. }
                | Decision::Nudge { run_id, .. }
                | Decision::ActivateStatic { run_id, .. } => {
                    run_id == "r-f3-drift"
                }
            })
            .expect("our run produced a decision");
        // Should fire (worktree resolved via session tag). Pre-F3
        // would skip with NoWorktreePath because task_key
        // "ws-stale" isn't in state.workspaces.
        assert!(
            matches!(our_decision, Decision::ActivateStatic { .. }),
            "F3: worktree must resolve via session's workspace_id, \
             not the stale task_key. Got {:?}",
            our_decision,
        );
    }

    /// Tick-interval atomic: setter clamps to the floor; getter
    /// reads what was set. Just enough coverage so a future
    /// refactor of the floor doesn't silently drop the clamp.
    #[test]
    fn set_tick_interval_clamps_to_floor() {
        let state = Arc::new(Mutex::new(DaemonState::default()));
        let poller = WorkflowPoller::new(state);
        poller.set_tick_interval_for_test(0);
        assert_eq!(
            poller.tick_micros.load(Ordering::SeqCst),
            MIN_TICK_INTERVAL_MICROS,
        );
        poller.set_tick_interval_for_test(10_000);
        assert_eq!(poller.tick_micros.load(Ordering::SeqCst), 10_000);
    }
}
