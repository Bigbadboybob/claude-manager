//! Continuous Tasks — daemon-resident periodic-fire scheduler (Phase 3).
//!
//! ## Why this exists
//!
//! Phase 2 shipped the `trigger` funnel — a continuous task fires only when an
//! operator (or an agent fanning out) calls it. Phase 3 adds the autonomous
//! driver: a daemon thread that, every tick, fires `Periodic` tasks that have
//! come due, respawns dead supervised `Persistent` sessions, and reconciles the
//! `in_flight` spawn-window guards a crash/kill could leak.
//!
//! ## Structural twin of `workflow::poller`
//!
//! This is a deliberate twin of [`crate::workflow::poller::WorkflowPoller`]:
//! the same `{ state, shutdown, tick_micros, handle, panic_record }` lifecycle,
//! the same `new` / `start` (idempotent, `io::Result`) / `shutdown`
//! (signal-the-flag + join) shape, and the same `run_loop` that wraps each tick
//! in `catch_unwind` + a chunked, shutdown-aware sleep. [`ContinuousScheduler::tick_once`]
//! is the twin of `poll_once`: it mirrors the collect-under-lock / DROP-lock /
//! act-lock-free discipline.
//!
//! ## Lock discipline (the #1 risk)
//!
//! The scheduler NEVER holds `state.lock()` across a `methods::trigger` call or
//! a PTY write — `trigger` re-acquires the `DaemonState` mutex internally, and
//! the reaper's `on_exit` callback re-acquires it too, so holding it across a
//! fire would deadlock. Task state is read from DISK via
//! [`crate::continuous::task::load_all`] (no `DaemonState` lock); the only lock
//! the tick takes is a BRIEF, read-only session-liveness probe, dropped before
//! any fire.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::continuous::runlog::{ContinuousRunLog, RunLogLine};
use crate::continuous::task::{
    self, AccountBlockKind, AccountBlockRecord, ContinuousTask, RunStatus, Schedule,
};
use crate::control::protocol::Caller;
use crate::state::DaemonState;
use crate::workflow::poller::PanicRecord;

/// Default tick interval (microseconds). Poller-class cadence — mirrors
/// [`crate::workflow::poller::DEFAULT_TICK_INTERVAL_MICROS`]. Seeded from
/// `[scheduler] tick_interval` in [`ContinuousScheduler::new`]; this is the
/// fallback when that configured value is `0`. Distinct from the poller's
/// identically-named const (different module path, no collision).
pub const DEFAULT_TICK_INTERVAL_MICROS: u64 = 250_000;

/// Operator-caller token the periodic scheduler fires under. It is the auth
/// identity AND the provenance label on the run record. The persistent-fire
/// auto-`/compact` cadence keys off it: ONLY a fire from this caller may turn
/// into a `/compact` (see `methods::trigger`). Every other fire path — a manual
/// `continuous.run_now`, the MCP `trigger` fan-out, a `resolve_stuck` refire —
/// uses a different token and therefore always runs the prompt, never compacts.
pub const SCHEDULER_CALLER_TOKEN: &str = "continuous-scheduler";

/// Lower bound the scheduler respects no matter what `tick_interval` is set to.
/// Mirrors the poller's floor; prevents a `tick_interval = 0`/tiny value from
/// busy-looping a CPU core.
const MIN_TICK_INTERVAL_MICROS: u64 = 1_000; // 1ms floor

/// Spawn-window grace: a freshly-armed `in_flight` whose session hasn't been
/// inserted into the registry yet is a HEALTHY mid-spawn fire, not a leak.
/// Restart reconciliation only orphans a guard older than this — long enough to
/// outlast any plausible spawn (claude-trust + the two-phase `start_session`),
/// short enough that a guard genuinely leaked across a daemon restart clears
/// promptly. Without it, the 250 ms tick would race a concurrent manual fire's
/// spawn window and falsely orphan a healthy fire.
const RECONCILE_GRACE_SECS: u64 = 60;

/// Exponential-backoff ceiling for a persistently-failing task (seconds).
const BACKOFF_CAP_SECS: u64 = 3600; // 1 hour

/// Consecutive fire-launch failures after which the scheduler auto-pauses a
/// task (circuit breaker) and emits an alert, rather than churning + backing
/// off forever. The operator un-pauses after fixing the cause.
const CONSECUTIVE_FAILURE_LIMIT: u32 = 5;

/// Consumer (Phase 4) inter-fire spacing (seconds). After a Consumer fire (or a
/// run-active skip) the task is not re-evaluated for this long — a deep queue
/// drains at ≤1 batch/min instead of hot-looping every 250 ms tick, while
/// stragglers still beat the (much larger) `window_secs`. Also the Consumer
/// failure-backoff BASE: `backoff_secs(CONSUMER_REFIRE_SPACING_SECS, n)` grows
/// 2 min → 4 min → … capped at [`BACKOFF_CAP_SECS`].
const CONSUMER_REFIRE_SPACING_SECS: u64 = 60;

/// How long a fetched queue depth stays fresh (seconds). The Consumer due-check
/// runs every tick (250 ms) but polls the planning API's `GET /queues/{q}` at
/// most this often per queue — the depth cache in
/// [`ContinuousScheduler::consumer_depth_snapshot`] serves the interim ticks.
/// It also throttles RETRIES after a failed poll (the cache records the last
/// ATTEMPT, success or not), so an API outage produces one error log per queue
/// per TTL, not four per second.
const QUEUE_DEPTH_CACHE_TTL_SECS: u64 = 30;

/// How stale a last-good depth snapshot may get and still drive a fire
/// (seconds). A failed poll no longer erases what we knew — the previous good
/// snapshot keeps serving the due-check for this long, so a transient API blip
/// costs a consumer nothing instead of parking it. Past this bound the depth is
/// genuinely UNKNOWN and the consumer holds (better a late batch than a fire
/// against a fabricated depth). 5 min = 10 TTLs of consecutive failures.
///
/// Before this bound existed the failure path cached depth **0**, which reads
/// as "empty queue, not due" — one blip parked every consumer on that queue for
/// the full TTL, and a flapping API parked them indefinitely.
const QUEUE_DEPTH_MAX_STALE_SECS: u64 = 300;

/// Bound-queue native wakes are retried independently of producers. 20s keeps
/// direct API producers responsive without turning a down API or absent lead
/// into a hot loop.
const QUEUE_WAKE_SWEEP_SECS: u64 = 20;
const QUEUE_WAKE_BACKOFF_CAP_SECS: u64 = 300;
const CONTINUOUS_MONITOR_SECS: u64 = 30;
const CONTINUOUS_QUEUE_AGE_SECS: f64 = 3600.0;

/// How often (seconds) the auth/wedge pass re-reads a given task's transcript
/// tail. The pass runs every tick (250 ms) but tail reads are file I/O +
/// JSON parsing; per-task throttling keeps the steady-state cost at one small
/// read per task per interval. Detection latency is dominated by the wedge
/// grace / alert cooldowns, so 30 s adds nothing observable.
const TAIL_PROBE_INTERVAL_SECS: u64 = 30;
/// A TRANSIENT pool error (codex-lb's per-thread retry-circuit cooldown, 60 s
/// backing off to a 600 s cap, plus its half-open lease) is re-driven on the
/// SAME thread after this many seconds instead of raising a recovery hold at
/// first sight. Pre-fix (2026-09-15..17) one 503 during a one-minute cooldown
/// froze an orchestrator behind `recovery_hold` until an operator ran
/// `continuous.reconcile` — five lanes lost 11–56 h each while codex-lb had
/// healed within minutes.
const TRANSIENT_POOL_RETRY_AFTER_SECS: u64 = 300;
/// Re-drives before a persisting transient error becomes a real hold.
const TRANSIENT_POOL_MAX_RETRIES: u32 = 2;
/// First backoff (seconds) before the scheduler releases a CAPACITY
/// (`server_overloaded`) recovery hold by resuming the same run on the same
/// thread; doubles per consecutive release up to
/// [`CAPACITY_HOLD_RELEASE_MAX_SECS`]. A release additionally requires a
/// healthy pool probe that STARTED after the hold was raised. Pre-fix
/// (2026-09-17..29) such holds never released: five orchestrators sat held
/// for 8–12 days behind an upstream capacity blip that lasted minutes,
/// because the only exit was an operator `continuous.reconcile`.
const CAPACITY_HOLD_RELEASE_BASE_SECS: u64 = 1800;
const CAPACITY_HOLD_RELEASE_MAX_SECS: u64 = 4 * 3600;
/// How often (seconds) a held task's release eligibility is re-checked (the
/// check reads the probe files; the held branch otherwise runs every tick).
const HOLD_RELEASE_CHECK_INTERVAL_SECS: u64 = 60;
/// How a held orchestrator learns it may clear its own hold
/// (`continuous.self_clear_hold`, migration.rs).
pub const SELF_CLEAR_HINT: &str = "Orchestrator: if every worker of this run has exited or reported done, the run staged no batch items, no monitor delivery or notification is pending and no background job is running, call clear_continuous_hold(reason=...) yourself (dry_run=true lists any blockers). Otherwise the operator reconciles: `continuous.migration_preview` → HANDOVER_CODEX.md → `continuous.reconcile`.";
/// A recovery hold older than this pages the operator (`notify_command`),
/// then re-pages every [`STALE_HOLD_REALERT_SECS`] while it persists. The
/// raise-time alert is a single push that is easy to miss; nothing else
/// surfaced the 2026-09-17 holds for 12 days.
const STALE_HOLD_ALERT_SECS: u64 = 2 * 3600;
const STALE_HOLD_REALERT_SECS: u64 = 12 * 3600;

/// Backoff before the `releases`-th+1 automatic capacity-hold release.
fn capacity_hold_backoff(releases: u32) -> u64 {
    CAPACITY_HOLD_RELEASE_BASE_SECS
        .saturating_mul(1u64 << releases.min(16))
        .min(CAPACITY_HOLD_RELEASE_MAX_SECS)
}

/// Auth-expiry alert cooldown (seconds) — per task. A persistent PERIODIC
/// task keeps re-firing into an auth-dead session (its due-gate has no
/// run-active block), minting a fresh 401 record each period; a
/// record-identity latch would therefore re-alert every period. Cooldown
/// instead: one push per task per window while the condition persists, and a
/// healthy turn clears the latch so a NEW episode alerts immediately.
const AUTH_REALERT_SECS: u64 = 6 * 3600;

/// How often (seconds) the credentials preflight re-checks
/// `~/.claude/.credentials.json`.
const CREDS_CHECK_INTERVAL_SECS: u64 = 60;

/// Short not-before floor after an account recovery. `kill_session` signals the
/// poisoned process synchronously but its reaper removes the registry entry
/// asynchronously; this keeps a due fire from racing prompt delivery into the
/// dying PTY. Persistent supervision can still respawn as soon as death is
/// observed.
const ACCOUNT_RECOVERY_SETTLE_SECS: u64 = 5;

/// Post-compact settle spacing (seconds). A compact-only fire delivers
/// `/compact`, whose summarization turn is async and can outlast a few
/// minutes; a prompt pasted into the PTY mid-summarization is DROPPED by the
/// agent TUI (the documented run_now/compact collision). So after a
/// [`FireOutcome::FiredCompact`] the next fire is scheduled no sooner than
/// this — it floors the per-schedule spacing (`max(every, this)`), which
/// matters for Consumers whose [`CONSUMER_REFIRE_SPACING_SECS`] (60s) is well
/// under a `/compact` turn. One stretched inter-fire gap every `compact_every`
/// runs is noise next to a dropped batch prompt (which would strand the
/// batch's items as consumed-but-unprocessed).
const COMPACT_SETTLE_SPACING_SECS: u64 = 600;

/// Outcome of a single in-process fire, distilled from `methods::trigger`'s
/// return into the cases the ADVANCE phase branches on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FireOutcome {
    /// `Ok({fired:true})` — the fire happened. Reset `consecutive_failures`.
    Fired,
    /// `Ok({fired:true, compact:true})` — a persistent compact-only fire: the
    /// PTY got `/compact` instead of the prompt, and the run was recorded
    /// already-Done at fire time (nothing will `report_done` it). Advances like
    /// [`Fired`] but floors the spacing at [`COMPACT_SETTLE_SPACING_SECS`] so
    /// the NEXT fire's paste cannot land mid-summarization and be dropped.
    FiredCompact,
    /// `Ok({fired:false, reason:busy|paused|duplicate_fire_token|stale_admission})` — a benign
    /// skip (the `in_flight` guard / `paused` flag already prevents
    /// re-selection). Do NOT bump `consecutive_failures`. Leaves `next_fire_at`
    /// UNADVANCED — the task is re-evaluated next due tick.
    Skipped,
    /// Phase 3b DUE-SKIP-ACTIVE: a FRESH task whose prior run is still `Running`
    /// was NOT re-fired (no overlapping fresh runs). UNLIKE [`Skipped`], this
    /// ADVANCES `next_fire_at` catch-up-once (so the periodic schedule keeps
    /// moving without hot-re-evaluating every tick), but — like `Skipped` — does
    /// NOT bump `consecutive_failures` (the skip is benign, not a failure).
    SkipActive,
    /// `Err((code,msg))` — a hard failure. Bump `consecutive_failures` and back
    /// the next fire off exponentially.
    Failed,
}

/// One queue's state as the Consumer due-check sees it: how many items wait,
/// how long the OLDEST of them has waited, and when we last actually heard
/// this from the API. Produced by
/// [`ContinuousScheduler::consumer_depth_snapshot`], consumed by
/// [`collect_due`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct QueueDepth {
    /// Pending (unclaimed) item count.
    pub pending: u64,
    /// `min(enqueued_at)` over the pending items, unix seconds. `None` when the
    /// queue is empty or the API sent an unparseable/absent timestamp — the
    /// window arm then falls back to the task's `last_fired_at`.
    pub oldest_pending_at: Option<u64>,
    /// When the API last ANSWERED for this queue (not when we last asked). A
    /// snapshot older than [`QUEUE_DEPTH_MAX_STALE_SECS`] is treated as unknown
    /// and never fires a consumer.
    pub fetched_at: u64,
}

impl QueueDepth {
    /// Fresh enough to act on? See [`QUEUE_DEPTH_MAX_STALE_SECS`].
    fn usable(&self, now: u64) -> bool {
        now.saturating_sub(self.fetched_at) <= QUEUE_DEPTH_MAX_STALE_SECS
    }
}

/// Per-queue depth-cache slot. Separates "when did we last ASK" (retry
/// throttle) from "when did the API last ANSWER" (staleness), so a failing API
/// is polled at most once per [`QUEUE_DEPTH_CACHE_TTL_SECS`] while the last
/// good answer keeps its true age.
#[derive(Clone, Copy, Debug, Default)]
struct DepthCacheEntry {
    /// Last poll ATTEMPT (success or failure) — the retry throttle.
    last_attempt_at: u64,
    /// Last SUCCESSFUL poll. `None` until the first one lands.
    good: Option<QueueDepth>,
    /// Last time the failure path logged for this queue (one log per TTL).
    last_error_log_at: u64,
}

/// Daemon-side continuous-task scheduler. Structural twin of
/// [`crate::workflow::poller::WorkflowPoller`]. Spawn via [`Self::start`], tear
/// down via [`Self::shutdown`]. Tests construct it and drive [`Self::tick_once`]
/// manually without the loop thread.
pub struct ContinuousScheduler {
    state: Arc<Mutex<DaemonState>>,
    shutdown: Arc<AtomicBool>,
    tick_micros: Arc<AtomicU64>,
    handle: Mutex<Option<JoinHandle<()>>>,
    /// Latest panic from `run_loop`'s `catch_unwind` branch + a running count.
    /// `None` until the first panic. Mirrors the poller's field.
    panic_record: Arc<Mutex<Option<PanicRecord>>>,
    /// Persistent-stall one-shot latch: `task_id -> the last_fired_at we already
    /// alerted on`. Keeps `persistent_stall_pass` from re-alerting every tick for
    /// the same wedged fire episode; a NEW fire (different `last_fired_at`)
    /// re-arms. In-memory only — a daemon restart re-surfaces a still-stalled
    /// orchestrator exactly once, which is the desired behavior.
    stall_alerts: Mutex<HashMap<String, u64>>,
    /// Consumer depth cache: `queue -> `[`DepthCacheEntry`]. Serves the
    /// due-check between API polls ([`QUEUE_DEPTH_CACHE_TTL_SECS`]) and holds
    /// the LAST GOOD snapshot across a fetch failure. In-memory only — a
    /// restart just re-polls.
    queue_depths: Mutex<HashMap<String, DepthCacheEntry>>,
    /// Queue-wake sweep throttle/backoff: queue -> (next attempt, failures).
    queue_wake_retries: Mutex<HashMap<String, (u64, u32)>>,
    last_queue_wake_sweep: AtomicU64,
    /// Bound queues are intentionally handed from the legacy scheduler to the
    /// lead. Log that handoff once per queue, not once per scheduler tick.
    bound_queue_warnings: Mutex<HashSet<String>>,
    continuous_alerts: Mutex<HashMap<String, String>>,
    continuous_episodes: Mutex<HashMap<String, u64>>,
    last_continuous_monitor: AtomicU64,
    /// Account-block/wedge transcript-probe throttle: `task_id -> last probe ts`
    /// ([`TAIL_PROBE_INTERVAL_SECS`]). In-memory only.
    probe_at: Mutex<HashMap<String, u64>>,
    /// Rate-limit unavailable-evidence diagnostics per task and run.
    evidence_warnings: Mutex<HashMap<String, (u64, u64)>>,
    /// Transient pool-error re-drive ledger: `task_id -> (run seq, first seen,
    /// last action ts, re-drives so far)`. In-memory only: a restart starts
    /// the grace over, which is the conservative direction.
    transient_pool: Mutex<HashMap<String, (u64, u64, u64, u32)>>,
    /// Capacity-hold release check throttle: `task_id -> last check ts`.
    hold_release_checks: Mutex<HashMap<String, u64>>,
    /// Stale-hold page latch: `task_id -> (hold detected_at, last page ts)`.
    /// In-memory only — a restart re-pages a still-stale hold once.
    hold_alerts: Mutex<HashMap<String, (u64, u64)>>,
    /// Account-block alert cooldown latch: `task_id -> last alert ts`
    /// ([`AUTH_REALERT_SECS`]); cleared when the task's transcript shows a
    /// healthy (non-auth-error) tail again. In-memory only — a restart
    /// re-alerts a still-dead session once, which is the desired behavior.
    auth_alerts: Mutex<HashMap<String, u64>>,
    /// Wedge-escalation one-shot latch: `task_id -> run seq already escalated`
    /// (past the wedge-close limit the run is deliberately LEFT `Running`, so
    /// without this the pass would re-escalate the same run every probe).
    wedge_escalations: Mutex<HashMap<String, u64>>,
    /// Credentials-preflight throttle + cooldown: `(last check ts, last alert
    /// ts)`. The alert half is a per-[`AUTH_REALERT_SECS`] cooldown, cleared
    /// when the file is healthy again.
    creds_state: Mutex<(u64, u64)>,
    /// Test-only: canned per-queue depths so scheduler tests drive the Consumer
    /// due-check without an HTTP server. `Some(map)` short-circuits
    /// `consumer_depth_snapshot` entirely (missing queues read as depth 0).
    #[cfg(test)]
    depth_override: Mutex<Option<HashMap<String, QueueDepth>>>,
    /// Test-only: substitute the in-process fire so unit tests can drive the
    /// due-check / supervision / advance phases without spawning a real agent.
    /// Records the task_ids fired and returns a canned [`FireOutcome`].
    /// Production never installs this — `fire_task` calls `methods::trigger`.
    #[cfg(test)]
    fire_spy: Mutex<Option<FireSpy>>,
}

#[cfg(test)]
struct FireSpy {
    calls: Vec<String>,
    outcome: FireOutcome,
}

impl ContinuousScheduler {
    /// Construct without starting the loop thread. Seeds `tick_micros` from
    /// `[scheduler] tick_interval` (micros), clamped to the 1 ms floor, falling
    /// back to [`DEFAULT_TICK_INTERVAL_MICROS`] when the configured value is
    /// `0`. Mirrors `WorkflowPoller::new` but honors the config (the poller
    /// hardcodes its default) so lib.rs stays a plain `new()` + `start()`.
    pub fn new(state: Arc<Mutex<DaemonState>>) -> Self {
        let (monitor_active, monitor_episodes) = load_monitor_latch();
        let configured = {
            let s = state.lock().unwrap_or_else(|p| p.into_inner());
            s.config.scheduler.tick_interval
        };
        let seed = if configured == 0 {
            DEFAULT_TICK_INTERVAL_MICROS
        } else {
            configured.max(MIN_TICK_INTERVAL_MICROS)
        };
        ContinuousScheduler {
            state,
            shutdown: Arc::new(AtomicBool::new(false)),
            tick_micros: Arc::new(AtomicU64::new(seed)),
            handle: Mutex::new(None),
            panic_record: Arc::new(Mutex::new(None)),
            stall_alerts: Mutex::new(HashMap::new()),
            queue_depths: Mutex::new(HashMap::new()),
            queue_wake_retries: Mutex::new(HashMap::new()),
            last_queue_wake_sweep: AtomicU64::new(0),
            bound_queue_warnings: Mutex::new(HashSet::new()),
            continuous_alerts: Mutex::new(monitor_active),
            continuous_episodes: Mutex::new(monitor_episodes),
            last_continuous_monitor: AtomicU64::new(0),
            probe_at: Mutex::new(HashMap::new()),
            evidence_warnings: Mutex::new(HashMap::new()),
            transient_pool: Mutex::new(HashMap::new()),
            hold_release_checks: Mutex::new(HashMap::new()),
            hold_alerts: Mutex::new(HashMap::new()),
            auth_alerts: Mutex::new(HashMap::new()),
            wedge_escalations: Mutex::new(HashMap::new()),
            creds_state: Mutex::new((0, 0)),
            #[cfg(test)]
            depth_override: Mutex::new(None),
            #[cfg(test)]
            fire_spy: Mutex::new(None),
        }
    }

    /// Read the most recent `tick_once` panic, if any. `None` until `run_loop`
    /// has caught at least one panic. Mirror of `WorkflowPoller::panic_record`.
    pub fn panic_record(&self) -> Option<PanicRecord> {
        self.panic_record.lock().unwrap().clone()
    }

    /// Spawn the loop thread. Idempotent: a second call is a no-op. Returns
    /// `io::Result` so a transient thread-spawn failure surfaces to the caller
    /// in `lib.rs::run()` (which treats it as FATAL — the scheduler is the only
    /// periodic-fire driver). Verbatim shape of `WorkflowPoller::start`.
    pub fn start(self: &Arc<Self>) -> std::io::Result<()> {
        let mut guard = self.handle.lock().unwrap();
        if guard.is_some() {
            return Ok(());
        }
        let me = Arc::clone(self);
        let handle = std::thread::Builder::new()
            .name("cm-continuous-scheduler".into())
            .spawn(move || me.run_loop())?;
        *guard = Some(handle);
        Ok(())
    }

    /// Signal the loop to exit and join. Safe from any thread; safe (no-op) if
    /// never started (handle is `None`). Verbatim shape of
    /// `WorkflowPoller::shutdown`.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let handle = self.handle.lock().unwrap().take();
        if let Some(h) = handle {
            h.thread().unpark();
            // Ignore join errors — a panicked tick was already caught by
            // `catch_unwind` inside the loop, so a panic at the join boundary
            // would be a bug to surface but not abort shutdown over.
            let _ = h.join();
        }
    }

    /// Test-only setter. Production uses the config-seeded value. Tests drop it
    /// to ~10 ms so the shutdown-latency invariant runs fast. Mirror of
    /// `WorkflowPoller::set_tick_interval_for_test`.
    #[cfg(test)]
    pub fn set_tick_interval_for_test(&self, micros: u64) {
        let clamped = micros.max(MIN_TICK_INTERVAL_MICROS);
        self.tick_micros.store(clamped, Ordering::SeqCst);
    }

    /// Test-only: install a fire spy so `tick_once` records due/supervision
    /// fires and returns `outcome` instead of calling `methods::trigger`.
    #[cfg(test)]
    fn arm_fire_spy(&self, outcome: FireOutcome) {
        *self.fire_spy.lock().unwrap_or_else(|p| p.into_inner()) = Some(FireSpy {
            calls: Vec::new(),
            outcome,
        });
    }

    /// Test-only: the task_ids the fire spy recorded this run, in order.
    #[cfg(test)]
    fn fire_spy_calls(&self) -> Vec<String> {
        self.fire_spy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|s| s.calls.clone())
            .unwrap_or_default()
    }

    /// One iteration of the loop. Public so tests drive it deterministically
    /// without the loop thread (mirrors `poll_once`). Wrapping in `catch_unwind`
    /// is `run_loop`'s job, not here.
    ///
    /// Phases (DESIGN_CONTINUOUS_TASKS.md §7), mirroring `poll_once`'s
    /// collect-under-lock / DROP / act-lock-free discipline:
    ///   (a) restart reconciliation — clear a leaked `in_flight` guard.
    ///   (b) load tasks from disk (authority).
    ///   (c) supervision — respawn a dead supervised `Persistent` session.
    ///   (d) due check — snapshot the due `Periodic` set.
    ///   (e) fire + advance — fire each due task, advance `next_fire_at`
    ///       catch-up-once (or back off on failure).
    pub fn tick_once(&self) {
        // Operator stop notices remain usable with scheduled fires disabled.
        // The notifier separately respects host restart drain/quiescence.
        let now = task::now_unix();
        let owns_continuous = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            owns_continuous_scheduler(s.config.scheduler.enabled, s.draining)
        };
        if owns_continuous {
            self.sweep_bound_queue_wakes(now);
            self.monitor_continuous_health(now);
        }
        crate::control::continuous_drain::queue_notices(&self.state, &task::load_all());
        // Master on/off (read under a brief lock). lib.rs still constructs +
        // starts the thread when disabled; the tick is just a no-op.
        // H3: drain mode also parks the tick — firing a continuous task
        // during a pre-restart drain would mint work the restart kills.
        // Schedules naturally catch up post-restart (due-check on load).
        {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !s.config.scheduler.enabled || s.draining {
                return;
            }
        }

        // (a) RESTART RECONCILIATION — closes the Phase-2 in_flight-leak
        // residual. Runs BEFORE the load below so (c)/(d) see post-reconcile
        // state.
        self.reconcile_orphans(now);

        // (b) LOAD — disk is authority (no DaemonState lock). Phase 3 is
        // Periodic-only + small N, so a plain Vec filter of the due set is
        // behaviorally identical to the design's BinaryHeap due-index (that
        // heap is an optimization deferred until load volume warrants it).
        let tasks: Vec<_> = task::load_all().into_iter().filter(|t| t.adoption_pending.is_none()).collect();

        // Tasks already fired this tick (supervision), so the due check below
        // doesn't double-fire a Persistent+Periodic task.
        let mut acted: HashSet<String> = HashSet::new();

        // (c) SUPERVISION — dead-persistent respawn. A supervised Persistent
        // task whose pinned session died is respawned via the same `trigger`
        // funnel (its persistent executor handles dead->respawn). The fresh-hang
        // watchdog (Phase 3b) is a SEPARATE pass below — disjoint by `run_mode`
        // (this one is Persistent-only; the watchdog is Fresh-only).
        for tk in &tasks {
            if !should_supervise(tk) {
                continue;
            }
            let Some(uid) = tk.current_session_uid.as_deref() else {
                continue;
            };
            if !self.session_is_dead(uid) {
                continue;
            }
            let fire_token = mint_fire_token();
            if self.fire_task(&tk.task_id, &fire_token) == FireOutcome::Fired {
                acted.insert(tk.task_id.clone());
                append_supervision_audit(tk, &fire_token, now);
                // Advance the schedule for THIS fire too — the due loop below
                // skips `acted` tasks, so without this a due supervised task
                // fires here AND again next tick (a double-fire). No-ops for
                // non-Periodic schedules.
                self.advance_after_fire(&tk.task_id, FireOutcome::Fired, now);
            }
        }

        // (c.2) WATCHDOG (Phase 3b) — fresh-hang detection over the SAME loaded
        // snapshot. Disjoint from the Persistent supervision above.
        self.watchdog_pass(&tasks, now);

        // (c.3) PERSISTENT-STALL — the Persistent analogue of the Fresh
        // watchdog: an ALIVE orchestrator that received a fire but produced no
        // transcript growth within the stall budget is wedged. Surfaces only
        // (no auto-act); off unless `persistent_max_stall_secs` is configured.
        self.persistent_stall_pass(&tasks, now);

        // (c.3b) ACCOUNT-BLOCK + CONSUMER-WEDGE — transcript-tail ground truth
        // for the two failure shapes the 2026-08-03 incident proved invisible:
        // an auth/usage-dead session (every fire guaranteed dead → hold until a
        // newer end-to-end probe proves recovery) and a Consumer run whose session ended
        // its turn without report_done (auto-close so the due-gate refires,
        // bounded by the wedge-close limit). A closed run is picked up by the
        // NEXT tick's disk load — this tick's `tasks` snapshot predates it.
        acted.extend(self.auth_wedge_pass(&tasks, now));

        // (c.3c) CREDENTIALS PREFLIGHT — a truncated/invalid
        // ~/.claude/.credentials.json makes every claude fire dead before any
        // transcript says so; push-alert as soon as the file itself is broken.
        self.credentials_preflight(&tasks, now);

        // (c.4) CONSUMER DEPTH SNAPSHOT (Phase 4) — poll the planning API's
        // queue stats for the queues of eligible Consumer tasks, throttled by
        // the per-queue depth cache. Pure data for the due check below.
        let depths = self.consumer_depth_snapshot(&tasks, now);

        // (d) DUE CHECK — pure read of the disk-loaded tasks (+ the depth
        // snapshot for Consumer). Cron / OnDemand are skipped.
        let due = collect_due(&tasks, now, &depths);

        // (e) FIRE + ADVANCE — no DaemonState lock held across the fire.
        for task_id in due {
            if acted.contains(&task_id) {
                continue;
            }
            // DUE-SKIP-ACTIVE (Phase 3b): a task whose prior run is still
            // Running passes collect_due's `in_flight.is_none()` filter (trigger
            // clears in_flight on return) but must NOT be re-fired. For FRESH
            // that would pile up overlapping fresh sessions; for a Consumer it
            // would paste a second batch into a mid-run orchestrator (both run
            // modes — a Consumer's prompt must end in `report_done`, same
            // contract as periodic-fresh). Skip the fire but still ADVANCE
            // next_fire_at. Periodic Persistent tasks are exempt (one live
            // session; re-delivery to the same PTY is the intended behavior).
            if let Some(tk) = tasks.iter().find(|t| t.task_id == task_id) {
                if run_active_blocks_fire(tk) {
                    self.advance_after_fire(&task_id, FireOutcome::SkipActive, now);
                    continue;
                }
            }
            let fire_token = mint_fire_token();
            let outcome = self.fire_task(&task_id, &fire_token);
            self.advance_after_fire(&task_id, outcome, now);
        }
    }

    /// Phase (c.4): per-queue depth + oldest-wait for the Consumer due-check.
    /// Only queues of ELIGIBLE Consumer tasks (enabled, un-paused, past their
    /// `next_fire_at` gate) are polled; each queue at most once per
    /// [`QUEUE_DEPTH_CACHE_TTL_SECS`] (fresh cache entries serve the interim
    /// ticks). No DaemonState lock is held across the HTTP call (creds are
    /// cloned out under a brief lock).
    ///
    /// FAILURE SEMANTICS: a failed poll keeps the LAST GOOD snapshot (with its
    /// real age) instead of overwriting it with depth 0, and logs at most once
    /// per TTL per queue. The stale snapshot keeps driving fires until it
    /// passes [`QUEUE_DEPTH_MAX_STALE_SECS`], after which the queue reads as
    /// unknown (depth 0, never due). Caching the FAILURE as depth 0 — the old
    /// behavior — parked every consumer on that queue for the TTL on a single
    /// API blip, because a depth-0 consumer is never due.
    fn consumer_depth_snapshot(
        &self,
        tasks: &[ContinuousTask],
        now: u64,
    ) -> HashMap<String, QueueDepth> {
        let mut wanted: Vec<String> = Vec::new();
        for t in tasks {
            if !(t.enabled && !t.paused && t.next_fire_at <= now) {
                continue;
            }
            if let Schedule::Consumer { queue, .. } = &t.schedule {
                if !wanted.contains(queue) {
                    wanted.push(queue.clone());
                }
            }
        }
        if wanted.is_empty() {
            return HashMap::new();
        }
        #[cfg(test)]
        {
            let g = self.depth_override.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(overrides) = g.as_ref() {
                return wanted
                    .iter()
                    .map(|q| {
                        (
                            q.clone(),
                            overrides.get(q).copied().unwrap_or(QueueDepth {
                                pending: 0,
                                oldest_pending_at: None,
                                fetched_at: now,
                            }),
                        )
                    })
                    .collect();
            }
        }
        let (api_url, api_token) = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (s.config.api_url.clone(), s.config.api_token.clone())
        };
        let mut out = HashMap::new();
        for q in wanted {
            // Serve from cache until the TTL is up — this throttles RETRIES
            // too, so a down API is polled once per TTL, not every 250 ms tick.
            {
                let cache = self.queue_depths.lock().unwrap_or_else(|p| p.into_inner());
                if let Some(entry) = cache.get(&q) {
                    if now.saturating_sub(entry.last_attempt_at) < QUEUE_DEPTH_CACHE_TTL_SECS
                    {
                        if let Some(good) = entry.good {
                            out.insert(q.clone(), good);
                        }
                        continue;
                    }
                }
            }
            // Fetch (10s ureq timeout bounds a hung API).
            let fetched = crate::continuous::queue::QueueClient::from_overrides(
                Some(&api_url),
                Some(&api_token),
            )
            .and_then(|c| c.stats(&q));
            let mut cache = self.queue_depths.lock().unwrap_or_else(|p| p.into_inner());
            let entry = cache.entry(q.clone()).or_default();
            entry.last_attempt_at = now;
            match fetched {
                Ok(stats) => {
                    if !scheduler_should_consume_queue(&stats) {
                        let binding = stats.binding.as_ref().expect("bound queue has binding");
                        let consumer = binding["consumer"].as_str().unwrap_or("unknown");
                        let first = self
                            .bound_queue_warnings
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(q.clone());
                        if first {
                            eprintln!(
                                "cm-daemon: continuous scheduler skipping bound queue '{}' — \
                                 handed to lead consumer '{}'",
                                q, consumer,
                            );
                        }
                        // A bound queue is no longer scheduler-owned. Do not
                        // retain a depth snapshot that could fire it after a
                        // transient API response, and do not turn this into a
                        // per-tick error/backoff loop.
                        entry.good = None;
                        entry.last_error_log_at = 0;
                        continue;
                    }
                    self.bound_queue_warnings
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&q);
                    let depth = QueueDepth {
                        pending: stats.pending,
                        oldest_pending_at: stats.oldest_pending_unix(),
                        fetched_at: now,
                    };
                    entry.good = Some(depth);
                    entry.last_error_log_at = 0; // a good poll re-arms the log
                    out.insert(q.clone(), depth);
                }
                Err(e) => {
                    // KEEP the last good snapshot — do NOT downgrade it to
                    // depth 0. Log at most once per TTL, and say how old the
                    // fallback is so the operator can judge it.
                    let stale_for = entry
                        .good
                        .map(|g| now.saturating_sub(g.fetched_at))
                        .map(|age| format!("{}s-old snapshot", age))
                        .unwrap_or_else(|| "no prior snapshot".to_string());
                    if entry.last_error_log_at == 0
                        || now.saturating_sub(entry.last_error_log_at)
                            >= QUEUE_DEPTH_CACHE_TTL_SECS
                    {
                        entry.last_error_log_at = now;
                        eprintln!(
                            "cm-daemon: continuous scheduler failed to poll depth for \
                             queue '{}': {} (falling back to {}; consumers hold once \
                             it passes {}s)",
                            q,
                            e.to_method_err().1,
                            stale_for,
                            QUEUE_DEPTH_MAX_STALE_SECS,
                        );
                    }
                    if let Some(good) = entry.good {
                        out.insert(q.clone(), good);
                    }
                }
            }
        }
        out
    }

    /// Retry native wakes for producers that POST directly to the planning API
    /// (or for an inline wake that ran while the lead was absent). The API's
    /// `wake_id` is the durable coalescing key; the sweep never creates a
    /// second wake for a still-pending burst.
    fn sweep_bound_queue_wakes(&self, now: u64) {
        let previous = self.last_queue_wake_sweep.load(Ordering::Relaxed);
        if now.saturating_sub(previous) < QUEUE_WAKE_SWEEP_SECS {
            return;
        }
        self.last_queue_wake_sweep.store(now, Ordering::Relaxed);

        let (api_url, api_token) = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (s.config.api_url.clone(), s.config.api_token.clone())
        };
        let Ok(client) = crate::continuous::queue::QueueClient::from_overrides(
            Some(&api_url), Some(&api_token),
        ) else {
            return;
        };
        let snapshot = match client.list() {
            Ok(value) => value,
            Err(e) => {
                eprintln!("cm-daemon: bound queue wake sweep could not list queues: {}", e.to_method_err().1);
                return;
            }
        };
        let Some(queues) = snapshot["queues"].as_array() else { return; };
        for row in queues {
            if row["pending"].as_u64().unwrap_or(0) == 0
                || row["wake_pending"] != true
                || !matches!(row["wake_delivery"].as_str(), Some("pending" | "failed"))
            {
                continue;
            }
            let Some(queue) = row["queue"].as_str() else { continue; };
            let Some(consumer) = row["binding"]["consumer"].as_str() else { continue; };
            let Some(wake_id) = row["wake_id"].as_str() else { continue; };
            {
                let retries = self.queue_wake_retries.lock().unwrap_or_else(|p| p.into_inner());
                if retries.get(queue).is_some_and(|(next, _)| *next > now) {
                    continue;
                }
            }

            let uid = crate::items::org::cached_member_session(consumer).filter(|uid| {
                self.state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .sessions
                    .contains_key(uid)
            });
            let has_uid = uid.is_some();
            let root = self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .messaging_root
                .clone();
            let marker = format!("[cm-queue {queue}]");
            let text = format!(
                "{marker} Queue '{queue}' has {} pending item(s). Read the queue and claim work if it is yours.",
                row["pending"].as_u64().unwrap_or(0),
            );
            let delivered = match uid {
                Some(uid) => crate::notifications::publish(
                    &root,
                    &uid,
                    wake_id,
                    "cm",
                    &text,
                    &marker,
                )
                .is_ok(),
                None => false,
            };
            let receipt = client.record_wake(
                queue,
                delivered,
                (!delivered).then_some(if has_uid {
                    "native notification publish failed"
                } else {
                    "bound consumer has no live main session"
                }),
            );
            if let Err(e) = receipt {
                eprintln!("cm-daemon: bound queue wake receipt for '{}' failed: {}", queue, e.to_method_err().1);
            }
            let mut retries = self.queue_wake_retries.lock().unwrap_or_else(|p| p.into_inner());
            if delivered {
                retries.remove(queue);
            } else {
                let failures = retries.get(queue).map(|(_, n)| *n).unwrap_or(0).saturating_add(1);
                let backoff = queue_wake_backoff(failures);
                retries.insert(queue.to_string(), (now.saturating_add(backoff), failures));
            }
        }
    }

    /// Daemon-side health monitor for the shared `#continuous` channel. The
    /// alert map is a transition latch: each problem posts once, and a single
    /// clear is posted when the condition disappears.
    fn monitor_continuous_health(&self, now: u64) {
        let previous = self.last_continuous_monitor.load(Ordering::Relaxed);
        if now.saturating_sub(previous) < CONTINUOUS_MONITOR_SECS {
            return;
        }
        self.last_continuous_monitor.store(now, Ordering::Relaxed);
        let tasks = crate::continuous::task::load_all();
        let mut current: HashMap<String, String> = HashMap::new();
        for task in tasks {
            let every = match &task.schedule {
                Schedule::Periodic { every_secs } => Some(*every_secs),
                Schedule::Consumer { window_secs, .. } => Some(*window_secs),
                _ => None,
            };
            let run_status = task.last_run.as_ref().map(|run| run.status);
            // `current_session_uid` is also populated for a persistent lead
            // between runs. It is therefore not, by itself, proof that a run
            // is in flight. A run is active while its durable record is
            // Running; a pre-record spawn is the only case where a live
            // current session supplies that proof.
            let live_current_run = task.last_run.is_none()
                && task.current_session_uid.as_deref().is_some_and(|uid| {
                    self.state.lock().unwrap_or_else(|p| p.into_inner()).sessions.contains_key(uid)
                });
            if overdue_alerts_allowed(run_status, live_current_run) {
                if let Some(period) = every.filter(|p| *p > 0) {
                    if task.next_fire_at > 0 && now > task.next_fire_at {
                        let late = now.saturating_sub(task.next_fire_at) > period / 2;
                        if late {
                            current.insert(
                                format!("late:{}", task.task_id),
                                format!("{} is late: next run was {}s ago", task.label, now - task.next_fire_at),
                            );
                        }
                        if now.saturating_sub(task.next_fire_at) >= period {
                            current.insert(
                                format!("missed:{}", task.task_id),
                                format!("{} missed a run (next run overdue by {}s)", task.label, now - task.next_fire_at),
                            );
                        }
                    }
                }
            }
            if task.account_blocked.is_some() || task.recovery_hold.is_some() {
                current.insert(
                    format!("blocked:{}", task.task_id),
                    format!("{} is blocked and needs recovery", task.label),
                );
            }
            if let Some(uid) = task.current_session_uid.as_deref() {
                let live = self.state.lock().unwrap_or_else(|p| p.into_inner()).sessions.contains_key(uid);
                if !live {
                    current.insert(
                        format!("lead:{}", task.task_id),
                        format!("{} lead session {} is dead", task.label, uid),
                    );
                }
            }
        }
        // Org-model continuous teams are lead-owned rather than legacy
        // scheduler tasks. Their marker already contains the wake outcome;
        // use that durable outcome instead of deriving missed runs from a
        // task-local `next_fire_at`.
        // Team markers and planning-API queues are the same data on every
        // daemon; only the messaging hub checks them, so two hosts never
        // raise the same cross-host alert.
        if crate::messaging::tasks::messaging_is_coordinator(&self.state) {
            let mut marker_queue_names = HashSet::new();
            for team in self.continuous_team_markers() {
                let Some(marker) = continuous_team_marker(&team) else { continue };
                let id = team["id"].as_str().or_else(|| team["slug"].as_str()).unwrap_or("team");
                let label = team["name"].as_str().or_else(|| team["slug"].as_str()).unwrap_or(id);
                let health = marker["health"].as_str().unwrap_or("");
                if matches!(health, "late" | "missed") {
                    current.insert(
                        format!("team:{id}:{health}"),
                        format!("continuous team {label} is {health}"),
                    );
                }
                if marker["health"] == "blocked" || marker["blocked"] == true {
                    current.insert(
                        format!("team:{id}:blocked"),
                        format!("continuous team {label} is blocked"),
                    );
                }
                let lead_uid = marker["lead_session_uid"].as_str();
                let lead_alive = marker["lead_alive"].as_bool().or_else(|| {
                    lead_uid.map(|uid| self.state.lock().unwrap_or_else(|p| p.into_inner()).sessions.contains_key(uid))
                });
                // A raw/static marker (or a remote/unknown projection) has no
                // lead UID and must not be treated as a dead local lead. The
                // daemon-side org projection supplies a resolved UID when this
                // daemon owns the member; otherwise locality is ambiguous and we
                // stay quiet rather than page on another host's lead.
                if should_alert_missing_lead(&marker, lead_alive) {
                    current.insert(
                        format!("team:{id}:lead"),
                        format!("continuous team {label} lead is dead"),
                    );
                }
                if let Some(queues) = marker["queues"].as_array() {
                    for queue in queues {
                        if queue["pending"].as_u64().unwrap_or(0) > 0
                            && queue["oldest_item_age_seconds"].as_f64().unwrap_or(0.0) > CONTINUOUS_QUEUE_AGE_SECS
                        {
                            if let Some(name) = queue["queue"].as_str() {
                                marker_queue_names.insert(name.to_string());
                                current.insert(
                                    format!("team:{id}:queue:{name}"),
                                    format!("continuous team {label} queue {name} has an item waiting {:.0}m", queue["oldest_item_age_seconds"].as_f64().unwrap_or(0.0) / 60.0),
                                );
                            }
                        }
                    }
                }
            }
            if let Ok(client) = {
                let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
                crate::continuous::queue::QueueClient::from_overrides(Some(&s.config.api_url), Some(&s.config.api_token))
            } {
                if let Ok(snapshot) = client.list() {
                    for row in snapshot["queues"].as_array().into_iter().flatten() {
                        if row["pending"].as_u64().unwrap_or(0) == 0 { continue; }
                        // A marker team already reports its lead-filtered queue;
                        // don't emit a second alert for the same bound queue.
                        if row["binding"].is_object()
                            && row["queue"].as_str().is_some_and(|name| marker_queue_names.contains(name))
                        {
                            continue;
                        }
                        let age = row["oldest_item_age_seconds"].as_f64().unwrap_or(0.0);
                        if age > CONTINUOUS_QUEUE_AGE_SECS {
                            if let Some(queue) = row["queue"].as_str() {
                                current.insert(
                                    format!("queue:{queue}"),
                                    format!("queue {queue} has an item waiting {:.0}m", age / 60.0),
                                );
                            }
                        }
                    }
                }
            }
        }
        let mut alerts = self.continuous_alerts.lock().unwrap_or_else(|p| p.into_inner());
        let old = alerts.clone();
        let (raised, cleared) = monitor_alert_transitions(&old, &current);
        let mut episodes = self.continuous_episodes.lock().unwrap_or_else(|p| p.into_inner());
        for key in raised {
            let body = &current[&key];
            let episode = episodes.entry(key.clone()).or_default();
            *episode = episode.saturating_add(1);
            let _ = crate::messaging::tasks::post_continuous_notice(
                &self.state,
                &format!("continuous-alert:{key}:{episode}"),
                &format!("[cm-continuous] {body}"),
            );
        }
        for key in cleared {
            let _ = crate::messaging::tasks::post_continuous_notice(
                &self.state,
                &format!("continuous-clear:{key}:{}", episodes.get(&key).copied().unwrap_or(1)),
                &format!("[cm-continuous] cleared: {}", key),
            );
        }
        save_monitor_latch(&current, &episodes);
        *alerts = current;
    }

    fn continuous_team_markers(&self) -> Vec<serde_json::Value> {
        crate::items::org::continuous_team_markers(&self.state)
    }

    /// Test-only: canned per-queue pending depths for the Consumer due-check
    /// (no oldest-wait, snapshot dated `now` — i.e. always fresh).
    #[cfg(test)]
    fn set_depth_override(&self, depths: HashMap<String, u64>) {
        let full = depths
            .into_iter()
            .map(|(q, pending)| {
                (
                    q,
                    QueueDepth {
                        pending,
                        oldest_pending_at: None,
                        fetched_at: task::now_unix(),
                    },
                )
            })
            .collect();
        *self.depth_override.lock().unwrap_or_else(|p| p.into_inner()) = Some(full);
    }

    /// Test-only: canned per-queue [`QueueDepth`]s, for tests that need the
    /// oldest-wait or a deliberately stale snapshot.
    #[cfg(test)]
    fn set_depth_override_entries(&self, depths: HashMap<String, QueueDepth>) {
        *self.depth_override.lock().unwrap_or_else(|p| p.into_inner()) = Some(depths);
    }

    /// Phase (c.2) WATCHDOG — FRESH-hang detection + investigator dispatch
    /// (Phase 3b, DESIGN_CONTINUOUS_TASKS.md §11). DISJOINT from the
    /// dead-persistent supervision pass: that one requires
    /// `RunMode::Persistent` + `supervise`; this one requires `RunMode::Fresh`,
    /// so no task is matched by both.
    ///
    /// A fresh run is STUCK when its session is ALIVE but has overrun its
    /// `max_runtime_secs` budget without finishing (no `report_done`, no clean
    /// exit). A DEAD-but-`Running` session is NOT the watchdog's job — that is
    /// `handle_session_exit` (clean exit → Done) or `reconcile_orphans` (leaked
    /// `in_flight` → Orphaned); the `session_is_dead(stuck_uid) == false` guard
    /// deliberately excludes it. `max_runtime_secs == None` ⇒ watchdog OFF for
    /// that task; `last_run.session_uid == None` ⇒ not a candidate.
    ///
    /// On STUCK, three mutually-exclusive branches:
    ///   1. a LIVE investigator is already on this run (`investigator_uid` set
    ///      AND alive) → do nothing this tick.
    ///   2. under the investigation cap (`investigation_count <
    ///      max_investigations`) → SNAPSHOT the evidence + SPAWN a fresh
    ///      investigator (`spawn_investigator` itself records `investigator_uid`
    ///      / bumps `investigation_count` / appends the runs.jsonl `"stuck"`
    ///      line).
    ///   3. cap reached → AUTO-ESCALATE (`escalate_stuck`: kill + `last_run` →
    ///      Stuck + clear investigator + runs.jsonl `"escalated"`).
    ///
    /// LOCK DISCIPLINE: the only locks taken are the brief, read-only
    /// `session_is_dead` / `session_transcript_path` / config probes, each
    /// dropped BEFORE the snapshot fs-copies / `spawn_investigator` /
    /// `escalate_stuck` (all of which re-acquire the DaemonState lock
    /// internally — holding it across them would deadlock).
    fn watchdog_pass(&self, tasks: &[ContinuousTask], now: u64) {
        let (max_investigations, investigator_budget) = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                s.config.scheduler.max_investigations,
                s.config.scheduler.default_investigator_runtime_secs,
            )
        };

        for tk in tasks {
            // FRESH-only + enabled + NOT paused. A task paused mid-run keeps
            // its live run, but the operator paused it deliberately — the
            // watchdog must not investigate / escalate-kill a paused task's run.
            if tk.run_mode != task::RunMode::Fresh || !tk.enabled || tk.paused {
                continue;
            }
            // Serialize the whole intervention with operator pause/drain,
            // then reload: the scheduler snapshot may predate the stop.
            // No DaemonState lock is held while acquiring this task lock.
            let Ok(_lifecycle) = task::lock_lifecycle(&tk.task_id) else {
                continue;
            };
            let Some(current) = task::load_one(&tk.task_id) else {
                continue;
            };
            let tk = &current;
            if tk.run_mode != task::RunMode::Fresh
                || !tk.enabled
                || tk.paused
                || tk.drain.is_some()
            {
                continue;
            }
            // Must have an ACTIVE run.
            let Some(run) = tk.last_run.as_ref() else {
                continue;
            };
            if run.status != RunStatus::Running {
                continue;
            }
            // Watchdog OFF when no runtime budget is configured.
            let Some(max_runtime) = tk.max_runtime_secs else {
                continue;
            };
            // No session to watch ⇒ not a candidate.
            let Some(stuck_uid) = run.session_uid.as_deref() else {
                continue;
            };
            // Within budget ⇒ healthy.
            let elapsed = now.saturating_sub(run.started_at);
            if elapsed <= max_runtime as u64 {
                continue;
            }
            // A DEAD session past its budget is handle_session_exit /
            // reconcile_orphans territory — the watchdog only acts on an
            // ALIVE-but-overrunning run.
            if self.session_is_dead(stuck_uid) {
                continue;
            }
            let seq = run.seq;

            // Branch 1: a LIVE investigator is already on this run → wait it out,
            // UNLESS it has itself blown its own runtime budget. A wedged
            // investigator (never calls resolve_stuck, never exits) would
            // otherwise pin this run forever — Branch 1 would `continue` every
            // tick. Past its budget, ABANDON it (kill + clear binding); next tick
            // the count check re-investigates or auto-escalates. A `None`
            // started_at (pre-3b-fix state.json) reads as elapsed 0 = within
            // budget, never a false abandon. (A CRASHED investigator self-heals:
            // session_is_dead == true falls through to the count check below.)
            if let Some(inv_uid) = tk.investigator_uid.as_deref() {
                if !self.session_is_dead(inv_uid) {
                    let inv_started = tk.investigator_started_at.unwrap_or(now);
                    if now.saturating_sub(inv_started) <= investigator_budget as u64 {
                        continue;
                    }
                    crate::control::methods::abandon_timed_out_investigator(
                        &self.state,
                        tk,
                        seq,
                        inv_uid,
                    );
                    continue;
                }
            }

            if tk.investigation_count < max_investigations {
                // Branch 2: SNAPSHOT the evidence (transcript_path resolved under
                // a brief lock, then DROP before the fs-copies) + SPAWN a fresh
                // investigator. `spawn_investigator` records investigator_uid /
                // investigation_count + the runs.jsonl "stuck" line itself.
                let transcript = self.session_transcript_path(stuck_uid);
                let snapshot_dir = crate::control::methods::snapshot_stuck_run(
                    tk,
                    seq,
                    transcript.as_deref(),
                    elapsed,
                    "max_runtime_exceeded",
                );
                if let Err((code, msg)) = crate::control::methods::spawn_investigator(
                    &self.state,
                    tk,
                    seq,
                    &snapshot_dir,
                ) {
                    eprintln!(
                        "cm-daemon: continuous watchdog failed to spawn investigator \
                         for task={} seq={}: {:?}: {}",
                        tk.task_id, seq, code, msg,
                    );
                }
            } else {
                // Branch 3: cap reached → AUTO-ESCALATE (kill + last_run → Stuck +
                // runs.jsonl "escalated"). The kill rides kill_session semantics
                // (leave-in-registry → the reaper broadcasts Exited), so no lock
                // is held across it.
                if let Err((code, msg)) = crate::control::methods::escalate_stuck(
                    &self.state,
                    tk,
                    seq,
                    "max_investigations",
                ) {
                    eprintln!(
                        "cm-daemon: continuous watchdog auto-escalate failed for \
                         task={} seq={}: {:?}: {}",
                        tk.task_id, seq, code, msg,
                    );
                }
            }
        }
    }

    /// (c.3) Persistent-orchestrator stall detection — the Persistent analogue
    /// of the Fresh `watchdog_pass`. A persistent orchestrator's session is
    /// long-lived (it never exits between fires), so the Fresh "elapsed since
    /// `started_at` > `max_runtime`" signal is meaningless. The stall signal is
    /// instead: a fire was DELIVERED (`last_fired_at`) but the session's
    /// transcript has NOT grown since (`mtime < last_fired_at`) after the budget
    /// — the orchestrator received the prompt (or an interactive modal swallowed
    /// it) and never produced output. `last_activity_at` can't be used: the
    /// fire's OWN delivery write bumps it, so it can't tell "received-then-
    /// wedged" from "worked-then-idle"; transcript mtime (wall-clock, advances
    /// only on real assistant/tool turns) is the discriminating signal.
    ///
    /// SURFACE-ONLY: a daemon-log alert + a `"stalled"` runs.jsonl line, ONE per
    /// fire episode via the in-memory `stall_alerts` latch. NO auto-kill / auto-
    /// investigate — the dominant cause (a shared-account rate-limit modal, see
    /// `reference_continuous_triage_setup`) would also block any investigator we
    /// spawned, and auto-killing a possibly-healthy orchestrator is too
    /// aggressive for a detector. Recovery stays the operator's call (the
    /// documented `kill_session` → supervisor-respawn + re-fire path).
    ///
    /// OFF unless `[scheduler] persistent_max_stall_secs` is set (opt-in — a
    /// generously large budget avoids false positives on legitimately long,
    /// transcript-silent tool calls). Known limitation: if a modal appears
    /// AFTER the fire's user-turn was already written (mid-turn rate-limit), the
    /// transcript mtime is past `last_fired_at` and this misses it — a safe
    /// direction (a miss, not a false alarm).
    fn persistent_stall_pass(&self, tasks: &[ContinuousTask], now: u64) {
        let (budget, notify_cmd) = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                s.config.scheduler.persistent_max_stall_secs,
                s.config.notify_command.clone(),
            )
        };
        let Some(budget) = budget else {
            return; // OFF (opt-in)
        };
        if budget == 0 {
            return;
        }

        for tk in tasks {
            // Persistent + enabled + NOT paused. A paused task's live session is
            // intentionally idle (operator paused it) — not stalled.
            if tk.run_mode != task::RunMode::Persistent || !tk.enabled || tk.paused {
                continue;
            }
            // Never-fired (just created) is not a stall.
            if tk.last_fired_at == 0 {
                continue;
            }
            // Only a fire older than the budget can be judged stalled.
            if now.saturating_sub(tk.last_fired_at) <= budget as u64 {
                continue;
            }
            // The live orchestrator session. A DEAD session is supervision's job
            // (dead-persistent respawn), NOT the stall detector's.
            let Some(uid) = tk.current_session_uid.as_deref() else {
                continue;
            };
            if self.session_is_dead(uid) {
                continue;
            }
            // Ground truth: has the transcript grown since the fire? A path we
            // can't resolve/stat (detector hasn't bound one yet) is "can't judge"
            // → skip, conservative.
            let Some(path) = self.session_transcript_path(uid) else {
                continue;
            };
            let Some(mtime) = mtime_unix(&path) else {
                continue;
            };
            if mtime >= tk.last_fired_at {
                // Grew since the fire ⇒ healthy. Clear any stale latch so a
                // LATER wedge on a future fire re-alerts.
                self.stall_alerts
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&tk.task_id);
                continue;
            }

            // STALLED. One alert per fire episode (keyed on last_fired_at).
            {
                let mut latch =
                    self.stall_alerts.lock().unwrap_or_else(|p| p.into_inner());
                if latch.get(&tk.task_id) == Some(&tk.last_fired_at) {
                    continue; // already surfaced this episode
                }
                latch.insert(tk.task_id.clone(), tk.last_fired_at);
            }

            let stalled_secs = now.saturating_sub(tk.last_fired_at);
            crate::notify::notify_operator(
                notify_cmd.as_deref(),
                "persistent-stall",
                &format!(
                    "continuous task {} STALLED — fired {}s ago (session {}) but \
                     its transcript has not grown since; the orchestrator may be parked at \
                     an interactive modal. Surfacing only; recovery is the operator's call \
                     (kill the session → supervisor respawns + re-fires).",
                    tk.task_id, stalled_secs, uid,
                ),
            );
            if let Err(e) = ContinuousRunLog::append(&RunLogLine {
                seq: tk.last_run.as_ref().map(|r| r.seq).unwrap_or(tk.run_count as u64),
                ts: now as f64,
                task_id: tk.task_id.clone(),
                event: "stalled".to_string(),
                fire_token: tk.last_run.as_ref().map(|r| r.fire_token.clone()),
                session_uid: Some(uid.to_string()),
                run_mode: Some("persistent".to_string()),
                trigger_source: Some(SCHEDULER_CALLER_TOKEN.to_string()),
                status: Some("running".to_string()),
                detail: Some(
                    format!(
                        "no transcript growth for {}s after fire (budget {}s)",
                        stalled_secs, budget
                    )
                    .into(),
                ),
            }) {
                eprintln!(
                    "cm-daemon: failed to append \"stalled\" audit line for {}: {}",
                    tk.task_id, e,
                );
            }
        }
    }

    /// (c.3b) Auth-expiry + consumer-wedge detection over transcript tails.
    /// Both detectors ride ONE throttled tail probe per task
    /// ([`TAIL_PROBE_INTERVAL_SECS`]) of the ACTIVE run's session transcript.
    ///
    /// Why not the Stop hook: an auth-error turn never runs Stop hooks
    /// (verified in the 2026-08-03 incident transcript — healthy turns log a
    /// `stop_hook_summary`, auth turns don't), so `session.turn_ended` is
    /// blind exactly when it matters. Why not `persistent_stall_pass`: the
    /// fire's own prompt delivery + the synthetic 401 record grow the
    /// transcript PAST `last_fired_at`, so the mtime-vs-fire stall signal
    /// reads "healthy" on an auth-dead session.
    ///
    /// Per task with a `Running` run on a LIVE claude session:
    ///
    ///   1. **Account blocker** (any schedule / run mode): the newest assistant
    ///      record is either synthetic `authentication_failed` or Claude's
    ///      first-person weekly/usage-limit banner → durable `account_blocked`
    ///      marker + attributed runlog + operator push alert. The run is
    ///      deliberately LEFT `Running`: every subsequent fire is guaranteed
    ///      dead, and for a Consumer the run-active due-gate is the only thing
    ///      preventing fires from claiming+acking queue items into a dead
    ///      session. After `/login`, a newer successful end-to-end usage probe
    ///      automatically retires the poisoned run/session and reopens fires.
    ///   2. **Run wedge** (EVERY schedule, both run modes — wedge campaign
    ///      F2; Consumer-only before 2026-08): the tail shows a COMPLETED
    ///      turn (or a delivered-but-unanswered prompt) and NOTHING has
    ///      happened for the task's wedge grace (`wedge_grace_secs` override,
    ///      else `[scheduler] consumer_wedge_grace_secs`) — the agent
    ///      finished without `report_done`. For a Consumer the due-gate would
    ///      skip every future fire forever (the 3.5-day incident shape); for
    ///      a Fresh Periodic it starves the schedule the same way; for a
    ///      Persistent Periodic the stale `Running` record poisons every
    ///      external monitor and demands a manual `force_done` sweep (the
    ///      2026-08-18 characterization: six of nine orchestrators had NO
    ///      closer at all — 881 wedged run-hours in 14 days).
    ///      Under `[scheduler] wedge_close_limit` consecutive closes:
    ///      auto-close (`Running → Failed` + runlog `"wedge_closed"` + alert);
    ///      the due-gate then refires naturally next tick. At the limit:
    ///      escalate once per run (runlog `"wedge_escalated"` + alert) and
    ///      leave the run `Running` so a chronically-broken consumer stops
    ///      burning queue items on close→refire churn.
    ///
    /// A `MidTurn` tail (newest record is a healthy assistant record, e.g. a
    /// long blocking tool call) is never touched. LOCK DISCIPLINE: brief
    /// probes only; `task::modify` / notify spawns run lock-free.
    /// Re-drive a run whose newest turn ended with a TRANSIENT pool error
    /// ([`TailProbe::pool_transient`]). Returns `true` while the transient
    /// path still owns the run (waiting out the grace, or a re-drive was
    /// just delivered); `false` once [`TRANSIENT_POOL_MAX_RETRIES`] re-drives
    /// have not produced a healthy turn, at which point the caller raises
    /// the durable recovery hold exactly as before.
    ///
    /// The re-drive is a short continuation prompt into the SAME session:
    /// the thread is intact (the error only ended one turn), so a new user
    /// message resumes it. `last_fired_at` is stamped so the tail probe's
    /// cutoff moves past the error record and the next pass judges the new
    /// turn, not the old failure. A delivery error counts as a spent
    /// re-drive (the session is unreachable; the hold is the right answer).
    fn codex_parked(&self, uid: &str) -> bool {
        let (root, parked) = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let parked = state.sessions.get(uid).is_some_and(|s| s.session_type == "codex"
                && crate::agent_state::current(s).detail.parked_reason.is_some());
            (state.messaging_root.clone(), parked)
        };
        parked || crate::notifications::directory(&root, uid).join("codex-park").exists()
    }

    fn codex_reconcile_in_progress(&self, uid: &str) -> bool {
        let base = self.state.lock().unwrap_or_else(|p| p.into_inner()).daemon_sessions_path.clone();
        base.as_deref().is_some_and(|base| crate::codex_recovery::extra_recovery_active(base, uid))
    }

    fn redrive_transient_pool_error(&self, tk: &ContinuousTask, seq: u64, uid: &str, now: u64) -> bool {
        if self.codex_parked(uid) || self.codex_reconcile_in_progress(uid) { return true; }
        let (first_seen, last_action, retries) = {
            let mut ledger = self.transient_pool.lock().unwrap_or_else(|p| p.into_inner());
            let entry = ledger.entry(tk.task_id.clone()).or_insert((seq, now, now, 0));
            if entry.0 != seq {
                *entry = (seq, now, now, 0);
            }
            (entry.1, entry.2, entry.3)
        };
        if retries >= TRANSIENT_POOL_MAX_RETRIES {
            return false;
        }
        if now.saturating_sub(last_action) < TRANSIENT_POOL_RETRY_AFTER_SECS {
            if first_seen == now {
                eprintln!(
                    "cm-daemon: transient pool error on {} seq {seq}; re-driving the thread in {TRANSIENT_POOL_RETRY_AFTER_SECS}s (no hold yet)",
                    tk.task_id
                );
            }
            return true;
        }
        let text = format!(
            "The previous turn of continuous run seq {seq} of `{}` ended with a transient Codex pool error (the proxy's per-thread cooldown; it clears within minutes). This is re-drive {} of {TRANSIENT_POOL_MAX_RETRIES}: continue the same run from where it stopped, do not start a new cycle, and close it with report_done when its admitted work settles.",
            tk.task_id,
            retries + 1
        );
        let delivery = crate::control::methods::send_input(
            &self.state,
            &serde_json::json!({"session_uid": uid, "text": text, "submit": true}),
            None,
        );
        let outcome = match &delivery {
            Ok(_) => "delivered".to_string(),
            Err((_, e)) => format!("delivery failed: {e}"),
        };
        let _ = task::modify(&tk.task_id, |t| {
            if t.last_run.as_ref().is_some_and(|r| r.seq == seq && r.session_uid.as_deref() == Some(uid)) {
                t.last_fired_at = t.last_fired_at.max(now);
            }
        });
        {
            let mut ledger = self.transient_pool.lock().unwrap_or_else(|p| p.into_inner());
            ledger.insert(tk.task_id.clone(), (seq, first_seen, now, retries + 1));
        }
        eprintln!("cm-daemon: transient pool error on {} seq {seq}: re-drive {} of {TRANSIENT_POOL_MAX_RETRIES} {outcome}", tk.task_id, retries + 1);
        let _ = ContinuousRunLog::append(&RunLogLine { seq, ts: now as f64, task_id: tk.task_id.clone(),
            event: "pool_transient_redrive".into(), fire_token: tk.last_run.as_ref().map(|r| r.fire_token.clone()), session_uid: Some(uid.into()),
            run_mode: None, trigger_source: Some(SCHEDULER_CALLER_TOKEN.into()), status: Some("running".into()), detail: Some(outcome.into()) });
        true
    }

    /// Surface a new recovery hold where the task's participants are looking
    /// (DESIGN_TASK_CHANNELS.md §6). Best-effort, idempotent per run.
    fn post_recovery_hold_notice(&self, tk: &ContinuousTask, seq: u64, detail: &str, capacity: bool) {
        let body = if capacity {
            format!(
                "Run seq {seq} of {} is HELD after repeated upstream capacity refusals: {detail} The scheduler resumes this same run on the same thread once a post-hold pool probe is healthy and the backoff ({} min) has elapsed; no operator action is needed unless it stays held.",
                tk.task_id,
                capacity_hold_backoff(tk.capacity_hold_releases) / 60
            )
        } else {
            format!(
                "Run seq {seq} of {} is HELD for recovery: {detail} The scheduler will not refire it. {} Recovery then replaces the thread automatically once the pool probe is healthy.",
                tk.task_id,
                SELF_CLEAR_HINT
            )
        };
        if let Err(e) = crate::messaging::tasks::notify_task_channel(
            &self.state,
            &tk.task_id,
            &format!("recovery-hold:{}:{seq}", tk.task_id),
            &body,
        ) {
            eprintln!("cm-daemon: recovery-hold notice for {} seq {seq} not posted: {e}", tk.task_id);
        }
    }

    /// Release a CAPACITY recovery hold ([`task::RecoveryHold::auto_releasable`])
    /// by resuming the SAME run on the same live thread. Returns `true` when
    /// the hold was released this pass.
    ///
    /// A `server_overloaded` refusal only ends one turn: the thread, its
    /// continuation and any claimed Consumer batch are intact, so the right
    /// recovery is the transient re-drive with a longer backoff — not the
    /// reconcile → retire → replace path built for continuation-ownership
    /// failures. Pre-fix nothing ever released these holds and five
    /// orchestrators sat held for 8–12 days (2026-09-17..29).
    ///
    /// Gates: hold age ≥ [`capacity_hold_backoff`] (doubling per consecutive
    /// release since the last `Done` run), a healthy pool probe that started
    /// after the hold (`codex_account::ok_after`, the same proof
    /// `recover_codex` uses), the held run still identifies the hold, its
    /// session is live and Codex, and no operator recovery/drain/pause is in
    /// progress. The run is reopened `Running` (so its batch and `report_done`
    /// stay valid), `last_fired_at` moves so the tail probe judges only the
    /// new turn, the re-drive ledger resets (a renewed refusal gets the
    /// normal two re-drives before the next hold), and a continuation prompt
    /// is delivered. A delivery failure restores the hold unchanged.
    fn try_release_capacity_hold(&self, tk: &ContinuousTask, now: u64) -> bool {
        let Some(hold) = tk.recovery_hold.as_ref() else {
            return false;
        };
        let quiescent = |t: &ContinuousTask| {
            t.engine == task::Engine::Codex
                && t.enabled
                && !t.paused
                && t.drain.is_none()
                && t.in_flight.is_none()
                && t.recovery.is_none()
                && t.reconciliation.is_none()
                && t.retirement.is_none()
                && t.account_blocked.is_none()
        };
        let identifies = |t: &ContinuousTask, status: RunStatus| {
            t.last_run.as_ref().is_some_and(|r| {
                r.seq == hold.run_seq
                    && r.fire_token == hold.fire_token
                    && r.session_uid.as_deref() == Some(hold.session_uid.as_str())
                    && r.status == status
            })
        };
        if self.codex_parked(&hold.session_uid) || !hold.auto_releasable()
            || !quiescent(tk)
            || !identifies(tk, RunStatus::Failed)
            || now.saturating_sub(hold.detected_at) < capacity_hold_backoff(tk.capacity_hold_releases)
        {
            return false;
        }
        {
            let mut checks = self.hold_release_checks.lock().unwrap_or_else(|p| p.into_inner());
            let last = checks.get(&tk.task_id).copied().unwrap_or(0);
            if now.saturating_sub(last) < HOLD_RELEASE_CHECK_INTERVAL_SECS {
                return false;
            }
            checks.insert(tk.task_id.clone(), now);
        }
        let live_codex = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state
                .sessions
                .get(&hold.session_uid)
                .is_some_and(|s| !s.last_exit.kernel_set() && s.session_type == task::Engine::Codex.as_session_type())
        };
        if !live_codex {
            // A dead thread cannot be resumed; that is reconcile territory.
            return false;
        }
        let root = crate::path::dot_cm_dir();
        if !crate::continuous::codex_account::ok_after(
            &root.join("codex-probe-config.json"),
            &root.join("codex-probe-state.json"),
            hold.detected_at,
            now as f64,
        ) {
            return false;
        }
        // Serialize with continuous.reconcile / recover_codex.
        let Ok(_lifecycle) = task::lock_lifecycle(&tk.task_id) else {
            return false;
        };
        let mut reopened = false;
        let _ = task::modify(&tk.task_id, |t| {
            if t.recovery_hold.as_ref() != Some(hold) || !quiescent(t) || !identifies(t, RunStatus::Failed) {
                return;
            }
            if let Some(run) = t.last_run.as_mut() {
                run.status = RunStatus::Running;
                run.finished_at = None;
            }
            t.recovery_hold = None;
            t.capacity_hold_releases = t.capacity_hold_releases.saturating_add(1);
            t.last_fired_at = t.last_fired_at.max(now);
            // The resumed run IS this period's cycle; don't stack a due fire
            // (possibly days overdue) on top of it.
            if let Schedule::Periodic { every_secs } = t.schedule {
                t.next_fire_at = t.next_fire_at.max(now.saturating_add(every_secs));
            }
            t.admission_revision = t.admission_revision.saturating_add(1);
            reopened = true;
        });
        if !reopened {
            return false;
        }
        self.transient_pool.lock().unwrap_or_else(|p| p.into_inner()).remove(&tk.task_id);
        self.hold_alerts.lock().unwrap_or_else(|p| p.into_inner()).remove(&tk.task_id);
        let held_for = now.saturating_sub(hold.detected_at);
        let text = format!(
            "Continuous run seq {} of `{}` was held for {} min after repeated upstream capacity refusals (server_overloaded); the Codex pool probe is healthy again and the run has been reopened. Continue the same run from where it stopped (do not start a new cycle), and close it with report_done when its admitted work settles. If the work already settled while the run was held, call report_done now with a short summary.",
            hold.run_seq,
            tk.task_id,
            held_for / 60
        );
        let delivery = crate::control::methods::send_input(
            &self.state,
            &serde_json::json!({"session_uid": hold.session_uid, "text": text, "submit": true}),
            None,
        );
        if let Err((_, error)) = delivery {
            let _ = task::modify(&tk.task_id, |t| {
                if t.recovery_hold.is_none() && t.in_flight.is_none() && identifies(t, RunStatus::Running) {
                    if let Some(run) = t.last_run.as_mut() {
                        run.status = RunStatus::Failed;
                        run.finished_at = Some(now);
                    }
                    t.recovery_hold = Some(hold.clone());
                    t.admission_revision = t.admission_revision.saturating_add(1);
                }
            });
            eprintln!("cm-daemon: capacity hold on {} seq {} not released: resume delivery failed: {error}", tk.task_id, hold.run_seq);
            return false;
        }
        let detail = format!("capacity hold released after {} min; same run resumed on {}", held_for / 60, hold.session_uid);
        eprintln!("cm-daemon: {}: {detail}", tk.task_id);
        let _ = ContinuousRunLog::append(&RunLogLine { seq: hold.run_seq, ts: now as f64, task_id: tk.task_id.clone(),
            event: "capacity_hold_released".into(), fire_token: Some(hold.fire_token.clone()), session_uid: Some(hold.session_uid.clone()),
            run_mode: None, trigger_source: Some(SCHEDULER_CALLER_TOKEN.into()), status: Some("running".into()), detail: Some(detail.clone().into()) });
        if let Err(e) = crate::messaging::tasks::notify_task_channel(
            &self.state,
            &tk.task_id,
            &format!("recovery-hold-released:{}:{}:{}", tk.task_id, hold.run_seq, hold.detected_at),
            &format!("Run seq {} of {} is no longer held: {detail}.", hold.run_seq, tk.task_id),
        ) {
            eprintln!("cm-daemon: hold-release notice for {} not posted: {e}", tk.task_id);
        }
        true
    }

    /// Page the operator when a recovery hold has persisted past
    /// [`STALE_HOLD_ALERT_SECS`], re-paging every [`STALE_HOLD_REALERT_SECS`].
    fn page_stale_hold(&self, tk: &ContinuousTask, now: u64, notify_cmd: Option<&str>) {
        let Some(hold) = tk.recovery_hold.as_ref() else {
            return;
        };
        let age = now.saturating_sub(hold.detected_at);
        if age < STALE_HOLD_ALERT_SECS {
            return;
        }
        {
            let mut alerts = self.hold_alerts.lock().unwrap_or_else(|p| p.into_inner());
            if alerts.get(&tk.task_id).is_some_and(|(detected, last)| {
                *detected == hold.detected_at && now.saturating_sub(*last) < STALE_HOLD_REALERT_SECS
            }) {
                return;
            }
            alerts.insert(tk.task_id.clone(), (hold.detected_at, now));
        }
        let next = if hold.auto_releasable() {
            "Capacity hold: the scheduler resumes it once a post-hold Codex pool probe is OK and its session is live; check the probe cron and the session."
        } else {
            "Operator: continuous.migration_preview -> HANDOVER_CODEX.md -> continuous.reconcile, unless the orchestrator self-clears it (clear_continuous_hold) once nothing is in flight."
        };
        crate::notify::notify_operator(
            notify_cmd,
            "continuous-hold",
            &format!(
                "Continuous task '{}' has been HELD for {}h (run seq {}): {} {next}",
                tk.task_id,
                age / 3600,
                hold.run_seq,
                hold.detail
            ),
        );
    }

    fn auth_wedge_pass(&self, tasks: &[ContinuousTask], now: u64) -> HashSet<String> {
        use crate::continuous::probe::{self, TailShape};

        let (grace, wedge_limit, notify_cmd) = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                s.config.scheduler.consumer_wedge_grace_secs,
                s.config.scheduler.wedge_close_limit,
                s.config.notify_command.clone(),
            )
        };

        let mut held = HashSet::new();
        for tk in tasks {
            if tk.engine == task::Engine::Bash || !tk.enabled || (tk.paused && tk.drain.is_none()) {
                continue;
            }
            if tk.engine == task::Engine::Codex && (tk.recovery_hold.is_some() || tk.recovery.is_some()) {
                held.insert(tk.task_id.clone());
                if self.try_release_capacity_hold(tk, now) {
                    continue;
                }
                self.page_stale_hold(tk, now, notify_cmd.as_deref());
                if let Err((_, error)) = crate::continuous::migration::recover_codex(&self.state, &tk.task_id, now) {
                    eprintln!("cm-daemon: Codex recovery for {} remains held: {error}", tk.task_id);
                }
                continue;
            }
            let Some(run) = tk.last_run.as_ref() else {
                continue;
            };
            if run.status != RunStatus::Running {
                continue;
            }
            let Some(uid) = run.session_uid.as_deref() else {
                continue;
            };
            // A task definition alone cannot establish the active runtime's
            // engine. A stale UID or engine mismatch stays held for diagnosis.
            let runtime = {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state.sessions.get(uid).map(|session| session.session_type.clone())
                    .or_else(|| state.exited_tombstone(uid).map(|s| s.session_type.clone()))
            };
            if (runtime.is_some() && runtime.as_deref() != Some(tk.engine.as_session_type()))
                || (tk.engine == task::Engine::Codex && runtime.is_none()) {
                held.insert(tk.task_id.clone());
                self.record_drain_diagnostic(tk, run.seq, uid, Some("Active run/session engine identity could not be validated.".into()));
                continue;
            }
            // Per-task probe throttle.
            {
                let mut probes = self.probe_at.lock().unwrap_or_else(|p| p.into_inner());
                let last = probes.get(&tk.task_id).copied().unwrap_or(0);
                if now.saturating_sub(last) < TAIL_PROBE_INTERVAL_SECS {
                    continue;
                }
                probes.insert(tk.task_id.clone(), now);
            }

            // A durable account block survives daemon re-exec and remains the
            // authority even if `/login` bookkeeping has changed the newest
            // transcript tail. Do not infer recovery from structurally-valid
            // credentials: the old, limited account's token is valid too. A
            // later end-to-end probe must complete successfully.
            if let Some(block) = active_account_block(tk) {
                held.insert(tk.task_id.clone());
                if self.account_recovery_proven(tk, block, now) {
                    self.recover_account_block(
                        tk,
                        run.seq,
                        uid,
                        block,
                        notify_cmd.as_deref(),
                        now,
                    );
                } else {
                    self.surface_account_block(
                        tk,
                        run.seq,
                        uid,
                        block.kind,
                        &block.detail,
                        notify_cmd.as_deref(),
                        now,
                    );
                }
                continue;
            }

            // Without a durable marker, a DEAD session's run is
            // handle_session_exit / reconcile_orphans territory.
            if self.session_is_dead(uid) {
                continue;
            }
            // No transcript bound yet / unreadable → can't judge, skip.
            let Some(path) = self.session_transcript_path(uid) else {
                continue;
            };
            let Some(mtime) = mtime_unix(&path) else {
                continue;
            };
            let tail = match tk.engine {
                task::Engine::Claude => probe::probe_transcript_tail(&path),
                task::Engine::Codex => {
                    let after = run.started_at.max(tk.last_fired_at) as f64;
                    crate::continuous::codex_probe::prefer_relay(
                        crate::continuous::codex_probe::probe(&path, after),
                        self.codex_relay_finished(uid, after, now as f64))
                },
                task::Engine::Bash => None,
            };
            let Some(tail) = tail else {
                if tk.engine == task::Engine::Codex {
                    held.insert(tk.task_id.clone());
                    self.record_drain_diagnostic(tk, run.seq, uid, Some("Codex rollout is missing, unknown, stale or has an unclassified runtime error; no automatic close or recovery.".into()));
                    let mut warnings = self.evidence_warnings.lock().unwrap_or_else(|p| p.into_inner());
                    let emit = warnings.get(&tk.task_id).is_none_or(|(seq, last)|
                        *seq != run.seq || now.saturating_sub(*last) >= 300);
                    if emit {
                        let first_for_seq = warnings.get(&tk.task_id).is_none_or(|(seq, _)| *seq != run.seq);
                        warnings.insert(tk.task_id.clone(), (run.seq, now));
                        eprintln!("cm-daemon: Codex tail evidence unavailable for {} seq {}; run remains held (diagnostic limited to once per 5 minutes)", tk.task_id, run.seq);
                        // Surface the held run where the task's participants are
                        // looking (DESIGN_TASK_CHANNELS.md §6) — but only once
                        // the hold has PERSISTED past the first re-check. Tail
                        // evidence is always "unavailable" in the seconds after
                        // a fire (the rollout has not recorded the turn yet), so
                        // the first emission is normal; runs 680–682 of
                        // momentum-detective completed fine after such a notice
                        // (2026-09-14). Best-effort, once per seq.
                        if !first_for_seq {
                            let body = format!(
                                "Run seq {} of {} is HELD: Codex tail evidence is unavailable (rollout missing, stale or unclassified). The scheduler will not refire or auto-close it. Orchestrator: finish the cycle and call report_done; operator: inspect the session and use continuous.force_done if it is wedged.",
                                run.seq, tk.task_id
                            );
                            if let Err(e) = crate::messaging::tasks::notify_task_channel(
                                &self.state,
                                &tk.task_id,
                                &format!("held-run:{}:{}", tk.task_id, run.seq),
                                &body,
                            ) {
                                eprintln!("cm-daemon: held-run notice for {} seq {} not posted: {e}", tk.task_id, run.seq);
                            }
                        }
                    }
                }
                continue;
            };
            self.evidence_warnings.lock().unwrap_or_else(|p| p.into_inner()).remove(&tk.task_id);
            if tail.shape == TailShape::MidTurn {
                self.record_drain_diagnostic(tk, run.seq, uid, None);
            }

            if let Some(detail) = tail.pool_unavailable.as_deref() {
                held.insert(tk.task_id.clone());
                if tail.pool_transient && self.redrive_transient_pool_error(tk, run.seq, uid, now) {
                    continue;
                }
                // Persist admission closure for every schedule, including
                // manual run_now and restarts. Workers may still finish;
                // retirement/replay remain gated on their separate evidence.
                let mut recorded = false;
                let _ = task::modify(&tk.task_id, |current| {
                    if current.engine != task::Engine::Codex || current.in_flight.is_some()
                        || current.recovery_hold.is_some() { return; }
                    let Some(active) = current.last_run.as_mut() else { return; };
                    if active.seq != run.seq || active.fire_token != run.fire_token
                        || active.session_uid.as_deref() != Some(uid) || active.status != RunStatus::Running { return; }
                    active.status = RunStatus::Failed;
                    active.finished_at = Some(now);
                    current.account_blocked = None;
                    current.recovery_hold = Some(task::RecoveryHold { run_seq: run.seq, session_uid: uid.to_string(),
                        fire_token: run.fire_token.clone(), detected_at: now, detail: detail.into(), capacity: tail.pool_capacity });
                    current.admission_revision = current.admission_revision.saturating_add(1);
                    recorded = true;
                });
                if recorded {
                    self.transient_pool.lock().unwrap_or_else(|p| p.into_inner()).remove(&tk.task_id);
                    crate::notify::notify_operator(notify_cmd.as_deref(), "codex-pool", &format!("Continuous task '{}' held: {detail}", tk.task_id));
                    self.post_recovery_hold_notice(tk, run.seq, detail, tail.pool_capacity);
                    let _ = ContinuousRunLog::append(&RunLogLine { seq: run.seq, ts: now as f64, task_id: tk.task_id.clone(),
                        event: "pool_unavailable".into(), fire_token: Some(run.fire_token.clone()), session_uid: Some(uid.into()),
                        run_mode: None, trigger_source: Some(SCHEDULER_CALLER_TOKEN.into()), status: Some("failed".into()), detail: Some(detail.into()) });
                }
                continue;
            }

            // --- 1. account blocker (any schedule) ---
            let blocker = tail
                .auth_error
                .as_deref()
                .map(|banner| (AccountBlockKind::AuthExpired, banner))
                .or_else(|| {
                    tail.usage_limit
                        .as_deref()
                        .map(|banner| (AccountBlockKind::UsageLimited, banner))
                });
            if let Some((kind, banner)) = blocker {
                held.insert(tk.task_id.clone());
                let block = AccountBlockRecord {
                    run_seq: run.seq,
                    session_uid: uid.to_string(),
                    detected_at: now,
                    kind,
                    detail: banner.to_string(),
                };
                let mut recorded = false;
                if let Err(e) = task::modify(&tk.task_id, |t| {
                    if t.last_run.as_ref().is_some_and(|current| {
                        current.seq == run.seq
                            && t.engine == tk.engine
                            && t.in_flight.is_none()
                            && current.fire_token == run.fire_token
                            && current.status == RunStatus::Running
                            && current.session_uid.as_deref() == Some(uid)
                    }) {
                        t.account_blocked = Some(block.clone());
                        recorded = true;
                    }
                }) {
                    eprintln!(
                        "cm-daemon: failed to persist account blocker for {}: {}",
                        tk.task_id, e,
                    );
                }
                if recorded {
                    self.surface_account_block(
                        tk,
                        run.seq,
                        uid,
                        kind,
                        banner,
                        notify_cmd.as_deref(),
                        now,
                    );
                }
                // NEVER fall through to the wedge close: the blocked due-gate
                // is protecting queue items from dead fires.
                continue;
            }
            self.auth_alerts
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&tk.task_id);

            // --- 2. run wedge (every schedule — F2) ---
            // Per-task grace override; `Some(0)` opts this task out, fleet
            // `consumer_wedge_grace_secs = 0` turns the closer off globally.
            let grace = tk.wedge_grace_secs.unwrap_or(grace);
            if grace == 0 {
                continue;
            }
            // Quiet window: nothing since the newest of (transcript growth,
            // fire delivery, run start). `last_fired_at` guards the paste-
            // in-flight window right after a fire whose prompt hasn't landed
            // in the transcript yet.
            let quiet_since = mtime.max(run.started_at).max(tk.last_fired_at);
            if now.saturating_sub(quiet_since) < grace {
                continue;
            }
            match tail.shape {
                TailShape::MidTurn => continue, // long tool call — healthy
                TailShape::TurnComplete | TailShape::AwaitingResponse => {}
            }
            let quiet_secs = now.saturating_sub(quiet_since);
            // An ended orchestrator turn can still have live workers or a
            // pending final monitor. During drain, expose the missing report
            // without declaring that work abandoned or releasing its hold.
            // The locked helper also catches a drain newer than this snapshot.
            if self.record_drain_diagnostic(tk, run.seq, uid, Some(format!(
                "No report_done after {quiet_secs}s since the last turn activity; verify workers and completion deliveries. The run and batch remain held."
            ))) {
                continue;
            }
            if tk.consecutive_wedge_closes >= wedge_limit {
                self.escalate_wedged_run(
                    tk,
                    run.seq,
                    uid,
                    quiet_secs,
                    wedge_limit,
                    notify_cmd.as_deref(),
                    now,
                );
            } else {
                self.close_wedged_run(tk, run.seq, uid, quiet_secs, wedge_limit, notify_cmd.as_deref(), now);
            }
        }
        held
    }

    /// Returns true when a matching active drain owns the observation. A new
    /// request/run or a concurrent report_done cannot inherit an old warning.
    fn record_drain_diagnostic(
        &self,
        tk: &ContinuousTask,
        seq: u64,
        uid: &str,
        detail: Option<String>,
    ) -> bool {
        let mut draining = false;
        let result = task::try_modify::<_, ()>(&tk.task_id, |current| {
            if current.last_run.as_ref().is_some_and(|run| {
                run.seq == seq
                    && run.session_uid.as_deref() == Some(uid)
                    && run.status == RunStatus::Running
            }) {
                if let Some(drain) = current.drain.as_mut() {
                    draining = true;
                    if tk
                        .drain
                        .as_ref()
                        .is_some_and(|old| old.request_id != drain.request_id)
                    {
                        return Err(());
                    }
                    // The active task's run identity is authoritative even if
                    // drain arrived after the scheduler took its snapshot.
                    if drain.run_seq == Some(seq) && drain.session_uid.as_deref() == Some(uid) {
                        if drain.diagnostic == detail {
                            return Err(());
                        }
                        drain.diagnostic = detail;
                        return Ok(());
                    }
                }
            }
            Err(())
        });
        // A failed read/write cannot authorize a wedge close past a stop.
        draining || matches!(result, task::TryModifyOutcome::Persist(_))
    }

    /// Account-block surfacing: attributed runlog + push alert, at most once per
    /// [`AUTH_REALERT_SECS`] per task while the condition persists.
    fn surface_account_block(
        &self,
        tk: &ContinuousTask,
        seq: u64,
        uid: &str,
        kind: AccountBlockKind,
        banner: &str,
        notify_cmd: Option<&str>,
        now: u64,
    ) {
        {
            let mut latch = self.auth_alerts.lock().unwrap_or_else(|p| p.into_inner());
            let last = latch.get(&tk.task_id).copied().unwrap_or(0);
            if now.saturating_sub(last) < AUTH_REALERT_SECS {
                return;
            }
            latch.insert(tk.task_id.clone(), now);
        }
        let (kind_label, event) = match kind {
            AccountBlockKind::AuthExpired => ("AUTH EXPIRED", "auth_expired"),
            AccountBlockKind::UsageLimited => ("USAGE LIMITED", "usage_limited"),
        };
        let engine = if tk.engine == task::Engine::Codex { "codex" } else { "claude" };
        let recovery = if tk.engine == task::Engine::Codex {
            "Inspect ~/.cm/codex-probe-state.json for fresh account evidence. Work reconciliation and safe retirement are required before releasing the hold; a successful probe alone does not resume this task."
        } else {
            "After /login, recovery is automatic once ~/.cm/claude-probe-state.json records a newer successful check (continuous.force_done remains the break-glass fallback)."
        };
        crate::notify::notify_operator(
            notify_cmd, "account-blocked", &format!(
                "{engine} account {kind_label}: continuous task '{}' (session {uid}) ended its turn with \"{banner}\". Run seq {seq} remains Running to protect queued work. {recovery}", tk.task_id,
            ),
        );
        if let Err(e) = ContinuousRunLog::append(&RunLogLine {
            seq,
            ts: now as f64,
            task_id: tk.task_id.clone(),
            event: event.to_string(),
            fire_token: tk.last_run.as_ref().map(|r| r.fire_token.clone()),
            session_uid: Some(uid.to_string()),
            run_mode: None,
            trigger_source: Some(SCHEDULER_CALLER_TOKEN.to_string()),
            status: Some("running".to_string()),
            detail: Some(banner.to_string().into()),
        }) {
            eprintln!(
                "cm-daemon: failed to append {:?} account-block audit line for {}: {}",
                kind, tk.task_id, e,
            );
        }
    }

    /// Positive recovery proof comes from the host's end-to-end
    /// `claude-usage-probe`, not from credential-file shape. The latter cannot
    /// distinguish a fresh account from a perfectly-valid exhausted account.
    fn account_recovery_proven(&self, tk: &ContinuousTask, block: &AccountBlockRecord, now: u64) -> bool {
        let root = crate::path::dot_cm_dir();
        match tk.engine {
            task::Engine::Claude => crate::continuous::probe::usage_probe_ok_after(&root.join("claude-probe-state.json"), block.detected_at),
            task::Engine::Codex => crate::continuous::codex_account::ok_after(&root.join("codex-probe-config.json"), &root.join("codex-probe-state.json"), block.detected_at, now as f64),
            task::Engine::Bash => false,
        }
    }

    /// Retire the poisoned run and kill its old session after a later probe has
    /// actually completed a Claude request. The seq/uid/status/block guards make
    /// a concurrent report_done or newer fire win. The scheduler skips this task
    /// for the rest of the current tick; persistent supervision respawns it once
    /// the kill is observed, while Fresh schedules become eligible normally.
    fn recover_account_block(
        &self,
        tk: &ContinuousTask,
        seq: u64,
        uid: &str,
        block: &AccountBlockRecord,
        notify_cmd: Option<&str>,
        now: u64,
    ) {
        if tk.engine == task::Engine::Codex {
            if let Err((_, error)) = crate::continuous::migration::recover_codex(&self.state, &tk.task_id, now) {
                eprintln!("cm-daemon: Codex recovery for {} remains held: {error}", tk.task_id);
            }
            return;
        }
        // Admission being closed must also prevent replay/retirement. Hold
        // this separate lifecycle lock through recovery so a concurrent drain
        // cannot land between validation and a queue mutation or kill.
        let Ok(_lifecycle) = task::lock_lifecycle(&tk.task_id) else {
            return;
        };
        let Some(current) = task::load_one(&tk.task_id) else {
            return;
        };
        if current.paused
            || current.drain.is_some()
            || current.engine != tk.engine
            || current.in_flight.is_some()
            || !current.enabled
            || current.account_blocked.as_ref() != Some(block)
            || !current.last_run.as_ref().is_some_and(|run| {
                run.seq == seq
                    && run.session_uid.as_deref() == Some(uid)
                    && run.status == RunStatus::Running
            })
        {
            return;
        }
        let tk = &current;


        // Consumer items were acked when the poisoned prompt was delivered.
        // Re-enqueue the staged batch BEFORE releasing the run hold; retries
        // are idempotent through the original (or synthesized) dedupe key.
        let replayed = match self.replay_account_blocked_consumer_batch(tk, seq) {
            Ok(replayed) => replayed,
            Err(e) => {
                eprintln!(
                    "cm-daemon: account healthy but recovery for {} seq {} is \
                     deferred because its staged Consumer batch could not be \
                     replayed: {}",
                    tk.task_id, seq, e,
                );
                return;
            }
        };
        let mut recovered = false;
        let updated = task::modify(&tk.task_id, |t| {
            let block_matches = t.account_blocked.as_ref().is_some_and(|current| {
                current.run_seq == seq && current.session_uid == uid
            });
            if block_matches {
                if let Some(run) = t.last_run.as_mut() {
                    if run.seq == seq
                        && run.status == RunStatus::Running
                        && run.session_uid.as_deref() == Some(uid)
                    {
                        run.status = RunStatus::Failed;
                        run.finished_at = Some(now);
                        t.account_blocked = None;
                        t.consecutive_wedge_closes = 0;
                        t.next_fire_at = t
                            .next_fire_at
                            .max(now.saturating_add(ACCOUNT_RECOVERY_SETTLE_SECS));
                        recovered = true;
                    }
                }
            }
        });
        let Ok(updated) = updated else {
            eprintln!(
                "cm-daemon: failed to persist account recovery for {} seq {}",
                tk.task_id, seq,
            );
            return;
        };
        if !recovered {
            return;
        }

        // Best-effort. A concurrent/natural exit is already sufficient; the
        // terminal run flip above prevents its reaper from overwriting Failed.
        let _ = crate::control::methods::kill_session(
            &self.state,
            &serde_json::json!({ "session_uid": uid }),
            None,
        );
        self.auth_alerts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&tk.task_id);

        crate::notify::notify_operator(
            notify_cmd,
            "account-recovered",
            &format!(
                "claude account RECOVERED: end-to-end probe succeeded after {:?} \
                 blocked continuous task '{}' run seq {}. Retired poisoned session {} \
                 and marked the run Failed; replayed {} staged Consumer item(s); {}.",
                block.kind,
                tk.task_id,
                seq,
                uid,
                replayed,
                if tk.run_mode == task::RunMode::Persistent && tk.supervise {
                    "supervision will respawn and re-fire it automatically"
                } else {
                    "the schedule may fire a clean run after the 5s settle window"
                },
            ),
        );
        if let Err(e) = ContinuousRunLog::append(&RunLogLine {
            seq,
            ts: now as f64,
            task_id: tk.task_id.clone(),
            event: "account_recovered".to_string(),
            fire_token: updated.last_run.as_ref().map(|r| r.fire_token.clone()),
            session_uid: Some(uid.to_string()),
            run_mode: Some(match tk.run_mode {
                task::RunMode::Fresh => "fresh".to_string(),
                task::RunMode::Persistent => "persistent".to_string(),
            }),
            trigger_source: Some(SCHEDULER_CALLER_TOKEN.to_string()),
            status: Some("failed".to_string()),
            detail: Some(
                format!(
                    "newer end-to-end Claude probe succeeded after {:?}; replayed {} \
                     staged Consumer item(s); poisoned run retired and session killed",
                    block.kind, replayed,
                )
                .into(),
            ),
        }) {
            eprintln!(
                "cm-daemon: failed to append account_recovered audit line for {}: {}",
                tk.task_id, e,
            );
        }
    }

    /// Re-enqueue the batch whose prompt received an auth/usage turn-ender.
    /// Consumer v1 acknowledges on delivery, so by the time the blocker is
    /// visible these rows are already `consumed`; the API's claimed→pending
    /// `requeue` endpoint cannot recover them. The staged file is therefore the
    /// durable recovery source. Original dedupe keys are preserved; an item
    /// without one gets a stable key derived from its original UUID so a
    /// partial replay can retry without duplication.
    fn replay_account_blocked_consumer_batch(
        &self,
        tk: &ContinuousTask,
        seq: u64,
    ) -> Result<usize, String> {
        let Schedule::Consumer { queue, .. } = &tk.schedule else {
            return Ok(0);
        };
        let path = std::path::Path::new(&tk.worktree_path)
            .join(".queue")
            .join(format!("batch-{}.json", seq));
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("read staged batch {}: {}", path.display(), e))?;
        let doc: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|e| format!("parse staged batch {}: {}", path.display(), e))?;
        if doc.get("queue").and_then(|v| v.as_str()) != Some(queue.as_str())
            || doc.get("task_id").and_then(|v| v.as_str()) != Some(tk.task_id.as_str())
            || doc.get("seq").and_then(|v| v.as_u64()) != Some(seq)
        {
            return Err(format!(
                "staged batch {} identity does not match task={} queue={} seq={}",
                path.display(),
                tk.task_id,
                queue,
                seq,
            ));
        }
        let items: Vec<crate::continuous::queue::QueueItem> = serde_json::from_value(
            doc.get("items")
                .cloned()
                .ok_or_else(|| format!("staged batch {} has no items", path.display()))?,
        )
        .map_err(|e| format!("decode staged batch {} items: {}", path.display(), e))?;
        if items.is_empty() {
            return Ok(0);
        }
        let (api_url, api_token) = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (s.config.api_url.clone(), s.config.api_token.clone())
        };
        let client = crate::continuous::queue::QueueClient::from_overrides(
            Some(&api_url),
            Some(&api_token),
        )
        .map_err(|e| e.to_method_err().1)?;
        for item in &items {
            let stable_dedupe = item
                .dedupe_key
                .clone()
                .unwrap_or_else(|| format!("cm-account-replay:{}:{}", tk.task_id, item.id));
            let result = client
                .enqueue(
                    queue,
                    &item.payload,
                    Some(&stable_dedupe),
                    item.source.as_deref(),
                )
                .map_err(|e| e.to_method_err().1)?;
            let accepted = result
                .get("enqueued")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || result
                    .get("deduped")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            if !accepted {
                return Err(format!(
                    "queue replay for original item {} returned neither enqueued nor deduped: {}",
                    item.id, result,
                ));
            }
        }
        Ok(items.len())
    }

    /// Wedge auto-close: `Running → Failed` (guarded on seq/uid/status so a
    /// concurrent `report_done` / new fire wins), bump the consecutive-close
    /// counter, audit + alert. The due-gate refires naturally next tick.
    fn close_wedged_run(
        &self,
        tk: &ContinuousTask,
        seq: u64,
        uid: &str,
        quiet_secs: u64,
        wedge_limit: u32,
        notify_cmd: Option<&str>,
        now: u64,
    ) {
        let Ok(_lifecycle) = task::lock_lifecycle(&tk.task_id) else { return; };
        if tk.engine == task::Engine::Codex {
            let mut observed = tk.clone();
            crate::continuous::drain::request(&mut observed, now);
            let sessions = crate::control::methods::capture_drain_sessions(&self.state, &observed);
            let monitors = crate::continuous::completion::load_session_monitors(Some(uid), &sessions);
            if sessions.iter().any(|s| !s.orchestrator && (s.failed || !s.reported_done || (!s.exited && !s.final_turn_ended)))
                || monitors.fingerprint.is_none() || !monitors.outstanding.is_empty() { return; }
            let Some(path) = self.session_transcript_path(uid) else { return; };
            let after = {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                let Some(session) = state.sessions.get(uid) else { return; };
                let input = *session.last_input_at.lock().unwrap_or_else(|p| p.into_inner());
                input.map(|at| crate::control::methods::now_unix_f64() - at.elapsed().as_secs_f64()).unwrap_or(0.0)
            };
            let after = after.max(tk.last_fired_at as f64);
            let Some(tail) = crate::continuous::codex_probe::prefer_relay(
                crate::continuous::codex_probe::probe(&path, after),
                self.codex_relay_finished(uid, after, now as f64)) else { return; };
            if tail.shape == crate::continuous::probe::TailShape::MidTurn || tail.auth_error.is_some() || tail.usage_limit.is_some() || tail.pool_unavailable.is_some() { return; }
        }
        let mut closed = false;
        let mut consumer_hold = false;
        let mut closes = tk.consecutive_wedge_closes;
        let _ = task::modify(&tk.task_id, |t| {
            if t.paused || t.drain.is_some() || t.in_flight.is_some() || t.engine != tk.engine {
                return;
            }
            if let Some(run) = t.last_run.as_mut() {
                if run.seq == seq
                    && run.status == RunStatus::Running
                    && run.session_uid.as_deref() == Some(uid)
                {
                    run.status = RunStatus::Failed;
                    run.finished_at = Some(now);
                    t.consecutive_wedge_closes = t.consecutive_wedge_closes.saturating_add(1);
                    t.account_blocked = None;
                    if t.engine == task::Engine::Codex && matches!(t.schedule, Schedule::Consumer { .. }) {
                        t.recovery_hold = Some(task::RecoveryHold { run_seq: seq, session_uid: uid.to_string(), fire_token: run.fire_token.clone(), detected_at: now,
                            detail: "Codex turn ended without report_done. The staged batch remains held until completed and unfinished items are reconciled.".into(), capacity: false });
                        t.admission_revision = t.admission_revision.saturating_add(1);
                        consumer_hold = true;
                    }

                    closes = t.consecutive_wedge_closes;
                    closed = true;
                }
            }
        });
        if consumer_hold {
            self.post_recovery_hold_notice(tk, seq, "Codex turn ended without report_done; the staged batch is held until it is reconciled.", false);
        }
        if !closed {
            return; // raced with report_done / a newer fire — nothing wedged
        }
        let next_action = if tk.engine == task::Engine::Codex && matches!(tk.schedule, Schedule::Consumer { .. }) {
            "The staged batch remains held for item reconciliation; no new claim or automatic replay is allowed."
        } else { "The schedule may fire again." };
        crate::notify::notify_operator(
            notify_cmd,
            "run-wedge",
            &format!(
                "continuous task '{}' run seq {} WEDGED: session {} ended its turn \
                 without report_done and produced nothing for {}s. Auto-closed \
                 (Running → Failed); {next_action} (consecutive \
                 close {}/{} — at the limit the scheduler escalates instead)",
                tk.task_id, seq, uid, quiet_secs, closes, wedge_limit,
            ),
        );
        if let Err(e) = ContinuousRunLog::append(&RunLogLine {
            seq,
            ts: now as f64,
            task_id: tk.task_id.clone(),
            event: "wedge_closed".to_string(),
            fire_token: tk.last_run.as_ref().map(|r| r.fire_token.clone()),
            session_uid: Some(uid.to_string()),
            run_mode: None,
            trigger_source: Some(SCHEDULER_CALLER_TOKEN.to_string()),
            status: Some("failed".to_string()),
            detail: Some(
                format!(
                    "turn ended without report_done; quiet {}s (grace elapsed); \
                     consecutive close {}/{}",
                    quiet_secs, closes, wedge_limit,
                )
                .into(),
            ),
        }) {
            eprintln!(
                "cm-daemon: failed to append \"wedge_closed\" audit line for {}: {}",
                tk.task_id, e,
            );
        }
    }

    /// Wedge escalation (close limit exhausted): one-shot per run seq. The run
    /// is LEFT `Running` — with a chronically-wedging consumer, every further
    /// close→refire claims and acks real queue items into a broken
    /// orchestrator, so blocking fires is the protective choice.
    fn escalate_wedged_run(
        &self,
        tk: &ContinuousTask,
        seq: u64,
        uid: &str,
        quiet_secs: u64,
        wedge_limit: u32,
        notify_cmd: Option<&str>,
        now: u64,
    ) {
        {
            let mut latch = self
                .wedge_escalations
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if latch.get(&tk.task_id) == Some(&seq) {
                return; // this run already escalated
            }
            latch.insert(tk.task_id.clone(), seq);
        }
        crate::notify::notify_operator(
            notify_cmd,
            "run-wedge",
            &format!(
                "continuous task '{}' run seq {} WEDGED AGAIN (turn ended without \
                 report_done, quiet {}s) and the auto-close limit ({}) is exhausted — \
                 {} consecutive runs wedged. Leaving the run Running so fires stay \
                 blocked (each refire would burn queue items). Investigate the \
                 orchestrator (session {}); once fixed, recover with \
                 continuous.force_done(task_id=\"{}\", seq={}).",
                tk.task_id,
                seq,
                quiet_secs,
                wedge_limit,
                tk.consecutive_wedge_closes,
                uid,
                tk.task_id,
                seq,
            ),
        );
        if let Err(e) = ContinuousRunLog::append(&RunLogLine {
            seq,
            ts: now as f64,
            task_id: tk.task_id.clone(),
            event: "wedge_escalated".to_string(),
            fire_token: tk.last_run.as_ref().map(|r| r.fire_token.clone()),
            session_uid: Some(uid.to_string()),
            run_mode: None,
            trigger_source: Some(SCHEDULER_CALLER_TOKEN.to_string()),
            status: Some("running".to_string()),
            detail: Some(
                format!(
                    "wedge-close limit {} exhausted after {} consecutive wedged runs; \
                     run left Running to block fires",
                    wedge_limit, tk.consecutive_wedge_closes,
                )
                .into(),
            ),
        }) {
            eprintln!(
                "cm-daemon: failed to append \"wedge_escalated\" audit line for {}: {}",
                tk.task_id, e,
            );
        }
    }

    /// (c.3c) Credentials preflight: when any enabled claude-engine continuous
    /// task exists, structurally validate `~/.claude/.credentials.json` every
    /// [`CREDS_CHECK_INTERVAL_SECS`]. A file that EXISTS but is truncated /
    /// unparseable / token-less (the 2026-08-03 incident began exactly there —
    /// 243 bytes of a ~500-byte file) means every subsequent claude fire is
    /// dead; push-alert without waiting for a session to prove it. Missing
    /// file = healthy (keychain / API-key setups). Alert cooldown
    /// [`AUTH_REALERT_SECS`]; a healthy re-check clears it. Returns whether an
    /// alert fired this call (tests observe it; the tick ignores it).
    fn credentials_preflight(&self, tasks: &[ContinuousTask], now: u64) -> bool {
        if !tasks
            .iter()
            .any(|t| t.enabled && !t.paused && t.engine == task::Engine::Claude)
        {
            return false;
        }
        {
            let mut st = self.creds_state.lock().unwrap_or_else(|p| p.into_inner());
            if now.saturating_sub(st.0) < CREDS_CHECK_INTERVAL_SECS {
                return false;
            }
            st.0 = now;
        }
        let Some(home) = std::env::var_os("HOME") else {
            return false;
        };
        let path = std::path::PathBuf::from(home).join(".claude/.credentials.json");
        let problem = crate::continuous::probe::credentials_file_problem(&path);
        {
            let mut st = self.creds_state.lock().unwrap_or_else(|p| p.into_inner());
            match problem.as_deref() {
                None => {
                    st.1 = 0; // healthy — re-arm the alert
                    return false;
                }
                Some(_) => {
                    if now.saturating_sub(st.1) < AUTH_REALERT_SECS {
                        return false;
                    }
                    st.1 = now;
                }
            }
        }
        let reason = problem.unwrap_or_default();
        let notify_cmd = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            s.config.notify_command.clone()
        };
        crate::notify::notify_operator(
            notify_cmd.as_deref(),
            "auth-expired",
            &format!(
                "claude credentials file {} is INVALID ({}) — every continuous \
                 claude fire on this host will fail with auth errors until \
                 /login is re-run.",
                path.display(),
                reason,
            ),
        );
        true
    }

    /// Phase (a): orphan any task whose `in_flight` spawn-window guard outlived
    /// its spawn window AND whose guarded session is dead (registry-absent or
    /// kernel-exited). Marks `last_run.status = Orphaned`, clears `in_flight`,
    /// and appends an `"orphaned"` runs.jsonl line. This closes the Phase-2
    /// in_flight-leak residual (a guard left set on an unclean fire path); an
    /// overdue on-disk guard from before a daemon restart clears here too.
    fn reconcile_orphans(&self, now: u64) {
        for tk in task::load_all().into_iter().filter(|t| t.adoption_pending.is_none()) {
            if tk.recovery.is_some() || (tk.engine == task::Engine::Codex && (tk.account_blocked.is_some() || tk.recovery_hold.is_some())) { continue; }
            // A run can be stranded `Running` with no live reaper to finish it
            // when the daemon restarts / crashes / is SIGKILLed mid-run (systemd
            // kills the whole cgroup, so the child dies without its clean-exit
            // hook). Two shapes:
            //   (1) `in_flight` is still armed — the fire died during/just after
            //       spawn, before the record step cleared the guard; OR
            //   (2) the record step already cleared `in_flight`, but `last_run`
            //       is still `Running` against a now-dead session. This is the
            //       common restart-mid-run case — and the one that silently
            //       WEDGES a fresh periodic task forever: `fresh_run_active`
            //       stays true, every due tick takes SkipActive, and the task
            //       never fires again until a manual run_now.
            // Resolve (session_uid, started_at, seq, fire_token) from whichever
            // guard is present, then orphan the run + clear `in_flight`.
            let stranded: Option<(String, u64, u64, String)> =
                if let Some(inflight) = tk.in_flight.as_ref() {
                    let seq = tk
                        .last_run
                        .as_ref()
                        .map(|r| r.seq)
                        .unwrap_or(tk.run_count as u64);
                    Some((
                        inflight.session_uid.clone(),
                        inflight.started_at,
                        seq,
                        inflight.fire_token.clone(),
                    ))
                } else {
                    match tk.last_run.as_ref() {
                        Some(lr)
                            if lr.status == RunStatus::Running && lr.session_uid.is_some() =>
                        {
                            Some((
                                lr.session_uid.clone().unwrap(),
                                lr.started_at,
                                lr.seq,
                                lr.fire_token.clone(),
                            ))
                        }
                        _ => None,
                    }
                };
            let Some((session_uid, started_at, seq, fire_token)) = stranded else {
                continue;
            };
            // Spawn-window grace: a just-armed guard / just-started run whose
            // session isn't in the registry yet is a healthy mid-spawn fire.
            if now.saturating_sub(started_at) < RECONCILE_GRACE_SECS {
                continue;
            }
            if !self.session_is_dead(&session_uid) {
                continue;
            }
            let _ = task::modify(&tk.task_id, |t| {
                if let Some(lr) = t.last_run.as_mut() {
                    lr.status = RunStatus::Orphaned;
                    // A reconciled orphan IS terminal — stamp finished_at so the
                    // run record and audit aren't left open forever.
                    if lr.finished_at.is_none() {
                        lr.finished_at = Some(now);
                    }
                }
                t.account_blocked = None;
                t.in_flight = None;
            });
            if let Err(e) = ContinuousRunLog::append(&RunLogLine {
                seq,
                ts: now as f64,
                task_id: tk.task_id.clone(),
                event: "orphaned".to_string(),
                fire_token: Some(fire_token),
                session_uid: Some(session_uid),
                run_mode: None,
                trigger_source: Some(SCHEDULER_CALLER_TOKEN.to_string()),
                status: Some("orphaned".to_string()),
                detail: None,
            }) {
                eprintln!(
                    "cm-daemon: continuous scheduler failed to append \"orphaned\" \
                     audit line for task={}: {}",
                    tk.task_id, e,
                );
            }
        }
    }

    /// Phase (e) advance: record the fire and recompute `next_fire_at`.
    /// CATCH-UP-ONCE — `next_fire_at = now + spacing` recomputed from `now`,
    /// NEVER accumulated from `last_fired_at` (backfilling missed slots after
    /// downtime would fire a burst). On a hard failure, bump
    /// `consecutive_failures` and back the next fire off exponentially (capped);
    /// a successful fire resets the counter; a benign skip leaves `next_fire_at`
    /// to retry without bumping failures.
    ///
    /// `spacing` per schedule: Periodic uses `every_secs` (the cadence).
    /// Consumer (Phase 4) uses [`CONSUMER_REFIRE_SPACING_SECS`] — for a Consumer
    /// `next_fire_at` is a NOT-BEFORE gate, not a cadence: due-ness comes from
    /// queue depth / window in `collect_due`, and the small spacing just rate-
    /// limits re-evaluation (drain a deep queue at ≤1 batch/min; recheck a
    /// run-active skip in a minute; back a failure off from a 60s base).
    ///
    /// **`last_fired_at` is stamped ONLY on an actual fire** (`Fired` /
    /// `FiredCompact`) — never on a skip or a failed launch. It means "when a
    /// prompt was last DELIVERED", and three consumers depend on that meaning:
    ///
    ///  1. the Consumer window arm's `last_fired_at` fallback in
    ///     [`collect_due`] — stamping on `SkipActive` restarted the window at
    ///     every skip, so a run that outlived `window_secs` cost the consumer a
    ///     full extra window after it finished (with `depth_threshold = 0`,
    ///     which has no burst arm, that halves throughput);
    ///  2. the run-wedge watchdog's quiet window, `mtime.max(run.started_at)
    ///     .max(last_fired_at)` — a still-`Running` task re-qualifies as due
    ///     every [`CONSUMER_REFIRE_SPACING_SECS`], so an unconditional stamp
    ///     refreshed the quiet clock every 60 s and the grace could NEVER
    ///     elapse: the watchdog was structurally unable to close a wedged run
    ///     whose queue had items (exactly the case it exists for);
    ///  3. [`ContinuousScheduler::persistent_stall_pass`], which compares
    ///     transcript mtime against the last delivery.
    ///
    /// A `Failed` launch delivered nothing either, so it also leaves the stamp
    /// alone (the stall pass's `mtime >= last_fired_at` short-circuit keeps
    /// that from re-alerting on the prior, healthy fire).
    fn advance_after_fire(&self, task_id: &str, outcome: FireOutcome, now: u64) {
        let mut auto_paused: Option<(u64, u32)> = None; // (run seq, failure count)
        let _ = task::modify(task_id, |t| {
            let every = match &t.schedule {
                Schedule::Periodic { every_secs } => (*every_secs).max(1),
                Schedule::Consumer { .. } => CONSUMER_REFIRE_SPACING_SECS,
                // Cron / OnDemand can't reach here (collect_due filters them);
                // be defensive and leave scheduling untouched.
                _ => return,
            };
            match outcome {
                FireOutcome::Fired => {
                    t.last_fired_at = now;
                    t.consecutive_failures = 0;
                    t.next_fire_at = now.saturating_add(every);
                }
                FireOutcome::FiredCompact => {
                    // A compact-only fire: like Fired, but the next fire must
                    // clear the async `/compact` summarization turn — a prompt
                    // pasted mid-summarization is dropped. Floor the spacing.
                    t.last_fired_at = now;
                    t.consecutive_failures = 0;
                    t.next_fire_at =
                        now.saturating_add(every.max(COMPACT_SETTLE_SPACING_SECS));
                }
                FireOutcome::Skipped => {
                    // Benign skip (busy/paused/duplicate): the in_flight guard /
                    // paused flag already blocks re-selection; leave
                    // next_fire_at to retry next due tick, and do NOT bump
                    // failures (the task is healthy). Nothing was delivered, so
                    // `last_fired_at` is left alone (see the doc comment).
                }
                FireOutcome::SkipActive => {
                    // DUE-SKIP-ACTIVE (Phase 3b): a fresh run is still Running,
                    // so the due loop declined to overlap a second fresh run.
                    // ADVANCE catch-up-once (like Fired) so the schedule keeps
                    // moving — otherwise this still-Running task would re-qualify
                    // as due every 250 ms tick. Do NOT bump (or reset) failures:
                    // the skip is benign, not a fire and not a failure. And do
                    // NOT stamp `last_fired_at`: no prompt was delivered, the
                    // queue's wait is still accruing, and the wedge watchdog's
                    // quiet clock must keep running (doc comment, points 1+2).
                    t.next_fire_at = now.saturating_add(every);
                }
                FireOutcome::Failed => {
                    // A launch that failed delivered no prompt and claimed no
                    // batch that reached an agent — `last_fired_at` unchanged.
                    t.consecutive_failures = t.consecutive_failures.saturating_add(1);
                    t.next_fire_at =
                        now.saturating_add(backoff_secs(every, t.consecutive_failures));
                    // Circuit breaker: after too many consecutive fire failures,
                    // stop churning — pause the task and alert the operator, who
                    // un-pauses after fixing the cause.
                    if t.consecutive_failures >= CONSECUTIVE_FAILURE_LIMIT && !t.paused {
                        t.paused = true;
                        let seq =
                            t.last_run.as_ref().map(|r| r.seq).unwrap_or(t.run_count as u64);
                        auto_paused = Some((seq, t.consecutive_failures));
                    }
                }
            }
        });
        if let Some((seq, fails)) = auto_paused {
            let notify_cmd = {
                let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
                s.config.notify_command.clone()
            };
            crate::notify::notify_operator(
                notify_cmd.as_deref(),
                "circuit-breaker",
                &format!(
                    "continuous task {} AUTO-PAUSED (circuit breaker) after {} \
                     consecutive fire failures — un-pause it after fixing the cause",
                    task_id, fails,
                ),
            );
            if let Err(e) = ContinuousRunLog::append(&RunLogLine {
                seq,
                ts: now as f64,
                task_id: task_id.to_string(),
                event: "auto_paused".to_string(),
                fire_token: None,
                session_uid: None,
                run_mode: None,
                trigger_source: Some(SCHEDULER_CALLER_TOKEN.to_string()),
                status: Some("paused".to_string()),
                detail: Some(
                    format!("circuit breaker: {} consecutive fire failures", fails).into(),
                ),
            }) {
                eprintln!(
                    "cm-daemon: failed to append \"auto_paused\" audit line for {}: {}",
                    task_id, e,
                );
            }
        }
    }

    /// Fire a task in-process via `methods::trigger` with an internal Operator
    /// caller + the minted idempotency token, distilling the return into a
    /// [`FireOutcome`]. Mirrors `WorkflowPoller::fire_static_transition`'s
    /// `Caller::operator(...) + methods::*` pattern. NO DaemonState lock is held
    /// here (trigger re-acquires it internally).
    fn fire_task(&self, task_id: &str, fire_token: &str) -> FireOutcome {
        #[cfg(test)]
        {
            let mut g = self.fire_spy.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(spy) = g.as_mut() {
                spy.calls.push(task_id.to_string());
                return spy.outcome;
            }
        }
        let caller = Caller::operator(SCHEDULER_CALLER_TOKEN);
        let params = serde_json::json!({ "task_id": task_id, "fire_token": fire_token });
        // Per-fire panic isolation. `trigger` is written to return `Err`, never
        // panic — but an unexpected panic for ONE task's config must not unwind
        // the whole due-loop: that would starve every other due task this tick
        // and, because `advance_after_fire` never runs, leave `next_fire_at`
        // unadvanced so the panicking task re-fires every tick (a scheduler-wide
        // hot-loop). Catch it here and treat it as a hard failure so the task
        // backs off and the loop continues. `run_loop`'s catch_unwind is the
        // outer backstop; a poisoned `state` mutex is recovered via `into_inner`
        // on the next lock (as everywhere in this file).
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::control::methods::trigger(&self.state, &caller, &params)
        }));
        match result {
            Ok(Ok(v)) => {
                if v.get("fired").and_then(|f| f.as_bool()).unwrap_or(false) {
                    if v.get("compact").and_then(|c| c.as_bool()).unwrap_or(false) {
                        FireOutcome::FiredCompact
                    } else {
                        FireOutcome::Fired
                    }
                } else {
                    // busy / paused / duplicate / stale admission — a benign skip.
                    FireOutcome::Skipped
                }
            }
            Ok(Err((code, msg))) => {
                eprintln!(
                    "cm-daemon: continuous scheduler fire failed for task={}: {:?}: {}",
                    task_id, code, msg,
                );
                FireOutcome::Failed
            }
            Err(panic) => {
                eprintln!(
                    "cm-daemon: continuous scheduler fire PANICKED for task={}: {}",
                    task_id,
                    panic_payload_to_string(&panic),
                );
                FireOutcome::Failed
            }
        }
    }

    /// Brief, read-only session-liveness probe — the ONLY DaemonState lock the
    /// tick takes. A uid is DEAD iff it is registry-absent (the reaper's
    /// `on_exit` removed it) OR its `last_exit` shows a kernel-recorded exit
    /// (`kernel_set` flips before the registry removal, so there is no liveness
    /// gap). Prefers the immutable `kernel_set()` read over `try_wait` (which
    /// needs `&mut`). The lock drops on return — before any fire.
    fn session_is_dead(&self, uid: &str) -> bool {
        // #24: a transcript rotation stops the process and brings it back at
        // the same uid; supervision must not respawn over it meanwhile.
        if crate::rotation::in_progress(uid) {
            return false;
        }
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .sessions
            .get(uid)
            .map_or(true, |s| s.last_exit.kernel_set())
    }

    fn codex_relay_finished(&self, uid: &str, after: f64, now: f64) -> Option<bool> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let session = state.sessions.get(uid)?;
        let cell = session.agent_state.lock().unwrap_or_else(|p| p.into_inner());
        crate::continuous::completion::codex_relay_finished_after(&cell, after, now)
    }

    /// Brief, read-only lookup of a session's resolved transcript path — used by
    /// the watchdog to thread the stuck run's transcript into
    /// [`crate::control::methods::snapshot_stuck_run`] WITHOUT holding the lock
    /// across the fs-copies (same collect-then-act discipline as
    /// [`Self::session_is_dead`]; the lock drops on return). `None` when the
    /// session is registry-absent or the transcript detector hasn't bound a path
    /// yet (a trust-dialog hang may never produce one — the snapshot then skips
    /// the transcript artifact, best-effort).
    fn session_transcript_path(&self, uid: &str) -> Option<std::path::PathBuf> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state
            .sessions
            .get(uid)
            .and_then(|s| s.transcript_path.clone())
            .map(std::path::PathBuf::from)
    }

    /// The loop body, run on the spawned thread. Wraps each `tick_once` in
    /// `catch_unwind` so a panic in one tick doesn't kill the daemon, then
    /// sleeps the remainder of the tick interval in shutdown-aware chunks.
    /// Verbatim shape of `WorkflowPoller::run_loop`.
    fn run_loop(self: Arc<Self>) {
        while !self.shutdown.load(Ordering::SeqCst) {
            let tick_start = Instant::now();

            // Panic safety: a panic in `tick_once` shouldn't crash the daemon.
            // `AssertUnwindSafe` is justified because the closure borrows
            // `&self` immutably and lock guards drop on unwind.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.tick_once()
            }));

            if let Err(panic) = result {
                let msg = panic_payload_to_string(&panic);
                eprintln!(
                    "cm-daemon: continuous scheduler panicked in tick_once: {} \
                     (continuing — daemon stays up; next tick will retry)",
                    msg,
                );
                let mut rec = self.panic_record.lock().unwrap();
                let count = rec.as_ref().map(|r| r.count + 1).unwrap_or(1);
                *rec = Some(PanicRecord { message: msg, count });
            }

            // Park for the remainder of the tick interval; `shutdown` unparks
            // this thread, so shutdown stays prompt without a wakeup every
            // millisecond.
            let tick_micros = self.tick_micros.load(Ordering::SeqCst);
            let target = Duration::from_micros(tick_micros);
            if tick_start.elapsed() < target
                && crate::workflow::poller::park_until_shutdown(&self.shutdown, tick_start + target)
            {
                return;
            }
        }
    }
}

fn owns_continuous_scheduler(enabled: bool, draining: bool) -> bool {
    // This is intentionally the same gate as the scheduler's fire path below:
    // only the configured scheduler owner runs queue sweeps and health
    // monitoring. Other daemons may expose the API but must stay observers.
    enabled && !draining
}

fn overdue_alerts_allowed(run_status: Option<RunStatus>, live_current_run: bool) -> bool {
    run_status != Some(RunStatus::Running) && !live_current_run
}

fn continuous_team_marker(team: &serde_json::Value) -> Option<&serde_json::Value> {
    match team.get("continuous") {
        Some(value @ serde_json::Value::Object(_)) => Some(value),
        Some(serde_json::Value::Bool(true)) => Some(team),
        _ => None,
    }
}

fn should_alert_missing_lead(marker: &serde_json::Value, lead_alive: Option<bool>) -> bool {
    marker["lead_session_uid"].as_str().is_some() && lead_alive == Some(false)
}

fn monitor_alert_transitions(
    old: &HashMap<String, String>,
    current: &HashMap<String, String>,
) -> (Vec<String>, Vec<String>) {
    let raised = current.keys().filter(|key| !old.contains_key(*key)).cloned().collect();
    let cleared = old.keys().filter(|key| !current.contains_key(*key)).cloned().collect();
    (raised, cleared)
}

fn monitor_latch_path() -> std::path::PathBuf {
    crate::path::dot_cm_dir().join("continuous-monitor-latch.json")
}

fn load_monitor_latch() -> (HashMap<String, String>, HashMap<String, u64>) {
    let value = std::fs::read(monitor_latch_path())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .unwrap_or_default();
    let active = value["active"].as_object().map(|map| map.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect()).unwrap_or_default();
    let episodes = value["episodes"].as_object().map(|map| map.iter().filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n))).collect()).unwrap_or_default();
    (active, episodes)
}

fn save_monitor_latch(active: &HashMap<String, String>, episodes: &HashMap<String, u64>) {
    let path = monitor_latch_path();
    let Some(parent) = path.parent() else { return; };
    let _ = std::fs::create_dir_all(parent);
    let value = serde_json::json!({"active": active, "episodes": episodes});
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, value.to_string()).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        let _ = std::fs::rename(tmp, path);
    }
}

fn scheduler_should_consume_queue(stats: &crate::continuous::queue::QueueStats) -> bool {
    stats.binding.is_none()
}

fn queue_wake_backoff(failures: u32) -> u64 {
    QUEUE_WAKE_SWEEP_SECS
        .saturating_mul(1u64 << failures.min(4))
        .min(QUEUE_WAKE_BACKOFF_CAP_SECS)
}

/// A durable account block is active only while it still names the current
/// `Running` run. Stale markers from an older terminal run are inert and the
/// next successful fire clears them.
fn active_account_block(tk: &ContinuousTask) -> Option<&AccountBlockRecord> {
    let run = tk.last_run.as_ref()?;
    let block = tk.account_blocked.as_ref()?;
    (run.status == RunStatus::Running
        && block.run_seq == run.seq
        && run.session_uid.as_deref() == Some(block.session_uid.as_str()))
    .then_some(block)
}

/// Phase (c) predicate: a supervision candidate is an enabled, un-paused,
/// supervised `Persistent` task with no in-flight fire or active account hold.
/// (Liveness of its pinned session is probed separately by the caller.) A task
/// with no `current_session_uid` has never fired — supervision restarts a
/// session that died, it does not bootstrap one, so the caller also requires a
/// uid.
fn should_supervise(tk: &ContinuousTask) -> bool {
    tk.run_mode == task::RunMode::Persistent
        && tk.adoption_pending.is_none()
        && tk.supervise
        && tk.enabled
        && !tk.paused
        && tk.in_flight.is_none()
        && active_account_block(tk).is_none()
        && tk.recovery_hold.is_none()
        && tk.recovery.is_none()
        && tk.retirement.is_none()
}

/// Phase 3b DUE-SKIP-ACTIVE predicate: a FRESH task whose most recent run is
/// still `Running`. The periodic due loop declines to re-fire such a task (no
/// overlapping fresh runs) but still advances `next_fire_at` catch-up-once.
/// Persistent tasks are EXEMPT — they reuse one live session, so re-delivering
/// the prompt to the same PTY is the intended persistent behavior, not a skip.
fn fresh_run_active(tk: &ContinuousTask) -> bool {
    tk.run_mode == task::RunMode::Fresh
        && tk
            .last_run
            .as_ref()
            .map_or(false, |r| r.status == RunStatus::Running)
}

/// Due-loop skip predicate, generalizing [`fresh_run_active`] for Phase 4:
/// a CONSUMER task with a `Running` last run blocks in BOTH run modes — firing
/// would claim a fresh batch and paste it into a mid-run orchestrator. The
/// Consumer contract is therefore periodic-fresh-shaped: the prompt MUST end in
/// `report_done` (or the session must exit) or the queue never drains again —
/// recoverable via `continuous.run_now`, same as the documented periodic-fresh
/// footgun, or via the operator break-glass `continuous.force_done`. Periodic
/// tasks keep the Phase-3b fresh-only semantics. `pub(crate)` so the trigger
/// compact-boundary regression tests can assert the gate directly.
pub(crate) fn run_active_blocks_fire(tk: &ContinuousTask) -> bool {
    if tk.recovery_hold.is_some() || tk.recovery.is_some() || tk.retirement.is_some() || active_account_block(tk).is_some() {
        return true;
    }
    if matches!(tk.schedule, Schedule::Consumer { .. }) {
        return tk
            .last_run
            .as_ref()
            .map_or(false, |r| r.status == RunStatus::Running);
    }
    fresh_run_active(tk)
}

/// Append a `"supervised_restart"` audit line after a supervised respawn.
fn append_supervision_audit(tk: &ContinuousTask, fire_token: &str, now: u64) {
    if let Err(e) = ContinuousRunLog::append(&RunLogLine {
        seq: tk.run_count as u64,
        ts: now as f64,
        task_id: tk.task_id.clone(),
        event: "supervised_restart".to_string(),
        fire_token: Some(fire_token.to_string()),
        session_uid: tk.current_session_uid.clone(),
        run_mode: Some("persistent".to_string()),
        trigger_source: Some(SCHEDULER_CALLER_TOKEN.to_string()),
        status: None,
        detail: None,
    }) {
        eprintln!(
            "cm-daemon: continuous scheduler failed to append \
             \"supervised_restart\" audit line for task={}: {}",
            tk.task_id, e,
        );
    }
}

/// Phase (d) due predicate: the set of task_ids that should fire this tick.
/// Common gate: `enabled && !paused && in_flight.is_none() && next_fire_at <=
/// now`. Then per schedule:
///   - `Periodic` — due (the gate IS the cadence).
///   - `Consumer` (Phase 4) — due iff the queue has pending items AND (depth ≥
///     `depth_threshold` (burst arm; a 0 threshold disables it) OR the OLDEST
///     PENDING ITEM has waited ≥ `window_secs`). A never-fired task
///     (`last_fired_at == 0`) satisfies the window arm outright, so the first
///     item ever enqueued fires without a full window wait. `queue_depths` is
///     the (c.4) snapshot; a queue missing from it, or one whose snapshot is
///     older than [`QUEUE_DEPTH_MAX_STALE_SECS`], reads as unknown (not due).
///   - `Cron` / `OnDemand` — never due here.
///
/// WINDOW ARM = ITEM AGE, NOT FIRE AGE. `window_secs` is a latency bound on a
/// queued item ("nothing waits longer than an hour"), so it is measured from
/// `oldest_pending_at` — the API already reports it (`QueueStats`), it was just
/// never read. Measuring from `last_fired_at` instead (the old approximation)
/// made a long run cost the queue a second full window: items that arrived
/// during a 4000 s run had already waited past a 3600 s window, but the clock
/// restarted at the run's end. `last_fired_at` remains the fallback for a queue
/// whose timestamp we could not read.
///
/// Pure read — no DaemonState lock, no I/O.
fn collect_due(
    tasks: &[ContinuousTask],
    now: u64,
    queue_depths: &HashMap<String, QueueDepth>,
) -> Vec<String> {
    tasks
        .iter()
        .filter(|t| {
            t.adoption_pending.is_none() && t.enabled && !t.paused && t.in_flight.is_none() && t.next_fire_at <= now
        })
        .filter(|t| match &t.schedule {
            Schedule::Periodic { .. } => true,
            Schedule::Consumer {
                queue,
                window_secs,
                depth_threshold,
                ..
            } => {
                let Some(d) = queue_depths.get(queue).copied() else {
                    return false; // never polled this tick — unknown, not due
                };
                if !d.usable(now) {
                    return false; // snapshot too old to act on
                }
                // The oldest item's wait; `last_fired_at` only as a fallback.
                let waiting_since = d.oldest_pending_at.unwrap_or(t.last_fired_at);
                d.pending > 0
                    && ((*depth_threshold > 0 && d.pending >= *depth_threshold as u64)
                        || t.last_fired_at == 0
                        || now.saturating_sub(waiting_since) >= *window_secs)
            }
            _ => false,
        })
        .map(|t| t.task_id.clone())
        .collect()
}

/// A file's mtime as unix seconds, or `None` if it can't be stat'd (missing /
/// permission / pre-epoch). Same wall-clock as [`task::now_unix`], so it
/// compares directly against a task's `last_fired_at`. Used by
/// [`ContinuousScheduler::persistent_stall_pass`] to read transcript growth.
fn mtime_unix(path: &std::path::Path) -> Option<u64> {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// Exponential, capped backoff (seconds) after `consecutive_failures` failed
/// fires: `every_secs * 2^failures`, clamped to [`BACKOFF_CAP_SECS`]. Keeps a
/// persistently-failing task from hot-looping.
fn backoff_secs(every_secs: u64, consecutive_failures: u32) -> u64 {
    let base = every_secs.max(1);
    let shift = consecutive_failures.min(16);
    let mult = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
    base.saturating_mul(mult).min(BACKOFF_CAP_SECS)
}

/// Mint a fresh idempotency token for a scheduler-driven fire. A FRESH token
/// every tick keeps `trigger`'s duplicate-fire-token guard from ever tripping
/// for a periodic fire (idempotency keys are for caller-supplied retries);
/// overlapping fires are blocked by the `in_flight` guard instead. Mirrors
/// `methods::new_fire_token`'s scheme (private there, so re-minted here).
fn mint_fire_token() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("ft_sched_{:x}-{:x}", nanos, n)
}

/// Best-effort decode of a `catch_unwind` payload. Copied verbatim from
/// `workflow::poller::panic_payload_to_string` (private there, not importable).
fn panic_payload_to_string(payload: &Box<dyn std::any::Any + Send + 'static>) -> String {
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
    use crate::continuous::task::{Engine, InFlight, RunMode, RunRecord};

    /// Serialize HOME env mutation across the whole crate (cargo runs tests
    /// from different modules in parallel). Mirror of the helper in
    /// `continuous::task` / `continuous::runlog` tests.
    fn with_temp_home<F: FnOnce()>(f: F) -> tempfile::TempDir {
        let _guard = crate::test_support::env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let orig = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", tmp.path());
        }
        f();
        if let Some(o) = orig {
            unsafe {
                std::env::set_var("HOME", o);
            }
        }
        tmp
    }

    fn scheduler() -> Arc<ContinuousScheduler> {
        Arc::new(ContinuousScheduler::new(Arc::new(Mutex::new(
            DaemonState::default(),
        ))))
    }

    fn periodic_task(id: &str, every_secs: u64, next_fire_at: u64) -> ContinuousTask {
        let mut t = ContinuousTask::new(
            id.to_string(),
            id.to_string(),
            format!("ws-{}", id),
            "/tmp/repo".to_string(),
            Engine::Claude,
            RunMode::Fresh,
            Schedule::Periodic { every_secs },
            "go".to_string(),
        );
        t.next_fire_at = next_fire_at;
        t
    }

    // ----- (a) restart reconciliation -----

    /// A leaked `in_flight` guard (armed long ago, session never in the
    /// registry) is reconciled: `last_run.status` → Orphaned, guard cleared, an
    /// `"orphaned"` audit line appended. Closes the Phase-2 in_flight residual.
    #[test]
    fn reconcile_orphans_marks_leaked_in_flight_and_clears_guard() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            let now = 10_000u64;
            let mut t = periodic_task("recon", 100, now);
            t.in_flight = Some(InFlight {
                fire_token: "ft-leak".into(),
                session_uid: "ts-dead-uid".into(),
                started_at: now - 1000, // past the grace window
            });
            t.last_run = Some(RunRecord {
                seq: 1,
                fire_token: "ft-leak".into(),
                started_at: now - 1000,
                finished_at: None,
                session_uid: Some("ts-dead-uid".into()),
                status: RunStatus::Running,
                trigger_source: "operator".into(),
            });
            task::save(&t).expect("save");

            sched.reconcile_orphans(now);

            let reloaded = task::load_one("recon").expect("load");
            assert!(reloaded.in_flight.is_none(), "leaked guard cleared");
            assert_eq!(
                reloaded.last_run.as_ref().unwrap().status,
                RunStatus::Orphaned,
            );
            let runs =
                std::fs::read_to_string(task::runs_log_path("recon")).expect("runs.jsonl");
            assert!(runs.contains("\"orphaned\""), "orphan audit line: {}", runs);
        });
    }

    #[test]
    fn reconcile_orphans_recovers_dead_but_running_run_with_no_in_flight() {
        // The restart-mid-run wedge (both HIGH findings): the record step
        // already cleared in_flight, but last_run is still Running against a
        // session that died with the daemon. Without reconciliation this stays
        // Running forever -> fresh_run_active true -> every due tick SkipActives
        // -> the task never fires again.
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            let now = 10_000u64;
            let mut t = periodic_task("wedge", 100, now);
            t.in_flight = None; // record step cleared it; the run outlived it
            t.last_run = Some(RunRecord {
                seq: 1,
                fire_token: "ft-wedge".into(),
                started_at: now - 1000, // past RECONCILE_GRACE_SECS
                finished_at: None,
                session_uid: Some("ts-dead-uid".into()), // absent from registry => dead
                status: RunStatus::Running,
                trigger_source: "operator".into(),
            });
            task::save(&t).expect("save");

            assert!(fresh_run_active(&t), "precondition: wedged Running run");
            sched.reconcile_orphans(now);

            let reloaded = task::load_one("wedge").expect("load");
            let lr = reloaded.last_run.as_ref().unwrap();
            assert_eq!(lr.status, RunStatus::Orphaned, "dead-but-Running run orphaned");
            assert_eq!(lr.finished_at, Some(now), "orphan stamps finished_at");
            assert!(!fresh_run_active(&reloaded), "schedule is un-wedged");
            let runs =
                std::fs::read_to_string(task::runs_log_path("wedge")).expect("runs.jsonl");
            assert!(runs.contains("\"orphaned\""), "orphan audit line: {}", runs);
        });
    }

    /// A freshly-armed guard (within the spawn-window grace) is a healthy
    /// mid-spawn fire — reconciliation must NOT orphan it.
    #[test]
    fn reconcile_respects_spawn_window_grace() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            let now = 10_000u64;
            let mut t = periodic_task("grace", 100, now);
            t.in_flight = Some(InFlight {
                fire_token: "ft-fresh".into(),
                session_uid: "ts-spawning".into(),
                started_at: now - 5, // < RECONCILE_GRACE_SECS
            });
            task::save(&t).expect("save");

            sched.reconcile_orphans(now);

            let reloaded = task::load_one("grace").expect("load");
            assert!(reloaded.in_flight.is_some(), "mid-spawn guard preserved");
        });
    }

    // ----- (d) due check -----

    /// The due predicate selects EXACTLY the eligible Periodic tasks: due, not
    /// future / paused / disabled / in-flight / non-Periodic.
    #[test]
    fn collect_due_selects_only_eligible_periodic_tasks() {
        let now = 1000u64;
        let mk = |id: &str,
                  sched: Schedule,
                  next: u64,
                  enabled: bool,
                  paused: bool,
                  inflight: bool| {
            let mut t = ContinuousTask::new(
                id.into(),
                id.into(),
                format!("ws-{}", id),
                "/tmp/r".into(),
                Engine::Claude,
                RunMode::Fresh,
                sched,
                "go".into(),
            );
            t.next_fire_at = next;
            t.enabled = enabled;
            t.paused = paused;
            if inflight {
                t.in_flight = Some(InFlight {
                    fire_token: "f".into(),
                    session_uid: "u".into(),
                    started_at: now,
                });
            }
            t
        };
        let tasks = vec![
            mk("due", Schedule::Periodic { every_secs: 60 }, 1000, true, false, false),
            mk("future", Schedule::Periodic { every_secs: 60 }, 2000, true, false, false),
            mk("paused", Schedule::Periodic { every_secs: 60 }, 0, true, true, false),
            mk("disabled", Schedule::Periodic { every_secs: 60 }, 0, false, false, false),
            mk("busy", Schedule::Periodic { every_secs: 60 }, 0, true, false, true),
            mk("ondemand", Schedule::OnDemand, 0, true, false, false),
            mk(
                "consumer",
                Schedule::Consumer {
                    queue: "q".into(),
                    batch_max: 1,
                    window_secs: 1,
                    depth_threshold: 1,
                },
                0,
                true,
                false,
                false,
            ),
        ];
        // Empty depth snapshot: the Consumer task reads depth 0 -> not due.
        assert_eq!(
            collect_due(&tasks, now, &HashMap::new()),
            vec!["due".to_string()],
        );
    }

    // ----- (d) due check: Consumer (Phase 4) -----

    fn consumer_task(id: &str, queue: &str, window_secs: u64, depth_threshold: u32) -> ContinuousTask {
        let mut t = ContinuousTask::new(
            id.into(),
            id.into(),
            format!("ws-{}", id),
            "/tmp/r".into(),
            Engine::Claude,
            RunMode::Persistent,
            Schedule::Consumer {
                queue: queue.into(),
                batch_max: 10,
                window_secs,
                depth_threshold,
            },
            "drain the batch".into(),
        );
        t.next_fire_at = 0;
        t
    }

    /// A fresh depth reading with no oldest-wait — the window arm then falls
    /// back to `last_fired_at`.
    fn depth_only(now: u64, pending: u64) -> QueueDepth {
        QueueDepth {
            pending,
            oldest_pending_at: None,
            fetched_at: now,
        }
    }

    /// Consumer due arms: depth ≥ threshold fires regardless of window; below
    /// threshold the window decides (here via the `last_fired_at` fallback —
    /// these queues report no oldest-wait); an empty queue never fires; a 0
    /// threshold disables the burst arm.
    #[test]
    fn collect_due_consumer_depth_and_window_arms() {
        let now = 10_000u64;
        let depths: HashMap<String, QueueDepth> =
            [("q".to_string(), depth_only(now, 2))].into_iter().collect();

        // Burst arm: threshold 2 met by depth 2 — due even mid-window.
        let mut burst = consumer_task("burst", "q", 100_000, 2);
        burst.last_fired_at = now - 10;
        // Below threshold (3 > 2) + mid-window — not due.
        let mut waiting = consumer_task("waiting", "q", 100_000, 3);
        waiting.last_fired_at = now - 10;
        // Below threshold but window elapsed — due (straggler drain).
        let mut straggler = consumer_task("straggler", "q", 50, 3);
        straggler.last_fired_at = now - 60;
        // Empty queue — never due, even with the window long elapsed.
        let mut empty = consumer_task("empty", "empty-q", 50, 1);
        empty.last_fired_at = now - 60;
        // Never fired (last_fired_at 0) + any depth — window arm satisfied
        // immediately (first item fires without waiting a full window).
        let first = consumer_task("first", "q", 100_000, 99);
        // 0 threshold disables the burst arm; window still works.
        let mut zero_thresh = consumer_task("zero-thresh", "q", 100_000, 0);
        zero_thresh.last_fired_at = now - 10;
        // next_fire_at gate (spacing/backoff) blocks even a deep queue.
        let mut gated = consumer_task("gated", "q", 50, 1);
        gated.last_fired_at = now - 60;
        gated.next_fire_at = now + 30;

        let tasks = vec![burst, waiting, straggler, empty, first, zero_thresh, gated];
        let due = collect_due(&tasks, now, &depths);
        assert_eq!(
            due,
            vec!["burst".to_string(), "straggler".to_string(), "first".to_string()],
        );
    }

    /// (b) The window arm measures the OLDEST PENDING ITEM's wait, not the time
    /// since the last fire. Both branches:
    ///   - `hour-old-item`: fired 10 s ago, but an item has waited 4000 s past a
    ///     3600 s window → DUE. Under the old `last_fired_at` approximation this
    ///     task waited another full window after every run.
    ///   - `fresh-item`: last fired 4000 s ago but the only item arrived 10 s
    ///     ago → NOT due. The old approximation fired here on a wait that had
    ///     not happened.
    /// Plus the fallback pair: a queue reporting no `oldest_pending_at` still
    /// decides on `last_fired_at`.
    #[test]
    fn collect_due_consumer_window_measures_oldest_pending_item() {
        let now = 100_000u64;
        let window = 3600u64;
        let depths: HashMap<String, QueueDepth> = [
            (
                "old-item".to_string(),
                QueueDepth {
                    pending: 1,
                    oldest_pending_at: Some(now - 4000),
                    fetched_at: now,
                },
            ),
            (
                "new-item".to_string(),
                QueueDepth {
                    pending: 1,
                    oldest_pending_at: Some(now - 10),
                    fetched_at: now,
                },
            ),
            ("no-ts".to_string(), depth_only(now, 1)),
        ]
        .into_iter()
        .collect();

        // Just fired; an item has nonetheless waited past the window.
        let mut hour_old_item = consumer_task("hour-old-item", "old-item", window, 0);
        hour_old_item.last_fired_at = now - 10;
        // Long since fired, but the queued item is seconds old.
        let mut fresh_item = consumer_task("fresh-item", "new-item", window, 0);
        fresh_item.last_fired_at = now - 4000;
        // No timestamp from the API → fall back to last_fired_at (elapsed).
        let mut fallback_due = consumer_task("fallback-due", "no-ts", window, 0);
        fallback_due.last_fired_at = now - 4000;
        // Same fallback, window not elapsed.
        let mut fallback_waiting = consumer_task("fallback-waiting", "no-ts", window, 0);
        fallback_waiting.last_fired_at = now - 10;

        let tasks = vec![hour_old_item, fresh_item, fallback_due, fallback_waiting];
        assert_eq!(
            collect_due(&tasks, now, &depths),
            vec!["hour-old-item".to_string(), "fallback-due".to_string()],
        );
    }

    /// (c) A failed depth poll must not erase what we knew. First poll succeeds
    /// (stub API answers once, then the port closes); the next poll fails and
    /// the snapshot survives with its ORIGINAL `fetched_at` — so the consumer
    /// keeps firing through a blip instead of reading depth 0 ("empty queue,
    /// not due") and parking for the cache TTL. Once the surviving snapshot
    /// passes [`QUEUE_DEPTH_MAX_STALE_SECS`] it stops being actionable.
    #[test]
    fn consumer_depth_snapshot_keeps_last_good_reading_on_fetch_failure() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            // Answers exactly one request, then the listener is dropped —
            // every later poll is a transport failure.
            let (port, _captured) = crate::planning_client::spawn_stub_api_for_test(
                200,
                r#"{"queue":"proposals","pending":5,"claimed":0,"oldest_pending_at":"2026-07-04T00:00:00+00:00"}"#,
            );
            {
                let mut s = state.lock().unwrap();
                s.config.api_url = format!("http://127.0.0.1:{}", port);
                s.config.api_token = "depth-token".to_string();
            }
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let tasks = vec![consumer_task("depth", "proposals", 3_600, 0)];
            let t0 = 2_000_000u64;

            let first = sched.consumer_depth_snapshot(&tasks, t0);
            let good = *first.get("proposals").expect("first poll answered");
            assert_eq!(good.pending, 5);
            assert_eq!(
                good.oldest_pending_at,
                Some(1_783_123_200),
                "oldest_pending_at decoded, not dropped",
            );
            assert_eq!(good.fetched_at, t0);

            // Past the TTL the scheduler re-polls; the API is gone.
            let t1 = t0 + QUEUE_DEPTH_CACHE_TTL_SECS;
            let after_failure = sched.consumer_depth_snapshot(&tasks, t1);
            let kept = *after_failure
                .get("proposals")
                .expect("failure keeps the last good snapshot, not depth 0");
            assert_eq!(kept, good, "unchanged reading, original age");
            assert!(kept.usable(t1), "still actionable through a blip");
            assert_eq!(
                collect_due(&tasks, t1, &after_failure),
                vec!["depth".to_string()],
                "the consumer keeps firing across an API blip",
            );

            // Far enough out, the surviving reading is no longer actionable.
            let t2 = t0 + QUEUE_DEPTH_MAX_STALE_SECS + 1;
            let expired = sched.consumer_depth_snapshot(&tasks, t2);
            let stale = *expired.get("proposals").expect("still remembered");
            assert!(!stale.usable(t2), "bounded staleness");
            assert!(
                collect_due(&tasks, t2, &expired).is_empty(),
                "unknown depth holds the consumer",
            );
        });
    }

    /// (c) A snapshot the API has not confirmed recently still drives fires
    /// while it is within [`QUEUE_DEPTH_MAX_STALE_SECS`]; past that the depth is
    /// unknown and the consumer holds. A queue absent from the snapshot (never
    /// polled / never answered) is never due.
    #[test]
    fn collect_due_consumer_honors_depth_snapshot_staleness_bound() {
        let now = 1_000_000u64;
        let stale_ok = QueueDepth {
            pending: 4,
            oldest_pending_at: Some(now - 9_000),
            fetched_at: now - (QUEUE_DEPTH_MAX_STALE_SECS - 1),
        };
        let too_stale = QueueDepth {
            fetched_at: now - (QUEUE_DEPTH_MAX_STALE_SECS + 1),
            ..stale_ok
        };
        let depths: HashMap<String, QueueDepth> = [
            ("stale-ok".to_string(), stale_ok),
            ("too-stale".to_string(), too_stale),
        ]
        .into_iter()
        .collect();

        let usable = consumer_task("usable", "stale-ok", 3600, 0);
        let unusable = consumer_task("unusable", "too-stale", 3600, 0);
        let unknown = consumer_task("unknown", "never-polled", 3600, 0);

        let tasks = vec![usable, unusable, unknown];
        assert_eq!(
            collect_due(&tasks, now, &depths),
            vec!["usable".to_string()],
            "a stale-but-known depth fires; an expired or absent one holds",
        );
        assert!(stale_ok.usable(now) && !too_stale.usable(now));
    }

    // ----- (e) advance: catch-up-once + backoff -----

    /// CATCH-UP-ONCE: after a long downtime (next_fire_at way in the past), a
    /// fire advances next_fire_at to a SINGLE slot from `now` — never `overdue +
    /// every` (which would re-fire immediately = a backfill storm).
    #[test]
    fn advance_catch_up_once_recomputes_next_from_now() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            let mut t = periodic_task("catchup", 100, 0); // overdue since epoch
            t.last_fired_at = 0;
            task::save(&t).expect("save");

            let now = 5_000u64;
            sched.advance_after_fire("catchup", FireOutcome::Fired, now);

            let r = task::load_one("catchup").unwrap();
            assert_eq!(r.next_fire_at, now + 100, "single slot from now");
            assert!(r.next_fire_at > now, "next fire is in the future, not a re-fire");
            assert_eq!(r.last_fired_at, now);
            assert_eq!(r.consecutive_failures, 0);
        });
    }

    /// A failed fire backs the next fire off exponentially and bumps the
    /// counter; a subsequent success resets both.
    #[test]
    fn backoff_grows_then_resets_on_success() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            task::save(&periodic_task("backoff", 100, 0)).expect("save");
            let now = 1_000u64;

            sched.advance_after_fire("backoff", FireOutcome::Failed, now);
            let a = task::load_one("backoff").unwrap();
            assert_eq!(a.consecutive_failures, 1);
            let delta1 = a.next_fire_at - now;
            assert!(delta1 > 0, "backed off into the future");

            sched.advance_after_fire("backoff", FireOutcome::Failed, now);
            let b = task::load_one("backoff").unwrap();
            assert_eq!(b.consecutive_failures, 2);
            let delta2 = b.next_fire_at - now;
            assert!(delta2 > delta1, "backoff grows: {} !> {}", delta2, delta1);

            sched.advance_after_fire("backoff", FireOutcome::Fired, now);
            let c = task::load_one("backoff").unwrap();
            assert_eq!(c.consecutive_failures, 0, "reset on success");
            assert_eq!(c.next_fire_at, now + 100, "back to one period");
        });
    }

    #[test]
    fn circuit_breaker_auto_pauses_at_consecutive_failure_limit() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            task::save(&periodic_task("cb", 100, 0)).expect("save");
            let now = 1_000u64;
            // Below the limit: keeps retrying with backoff, NOT paused.
            for _ in 0..(CONSECUTIVE_FAILURE_LIMIT - 1) {
                sched.advance_after_fire("cb", FireOutcome::Failed, now);
            }
            let before = task::load_one("cb").unwrap();
            assert!(!before.paused, "not paused below the limit");
            assert_eq!(before.consecutive_failures, CONSECUTIVE_FAILURE_LIMIT - 1);
            // The failure that reaches the limit trips the breaker.
            sched.advance_after_fire("cb", FireOutcome::Failed, now);
            let tripped = task::load_one("cb").unwrap();
            assert!(tripped.paused, "auto-paused at the failure limit");
            assert_eq!(tripped.consecutive_failures, CONSECUTIVE_FAILURE_LIMIT);
            let runs = std::fs::read_to_string(task::runs_log_path("cb")).expect("runs.jsonl");
            assert!(runs.contains("\"auto_paused\""), "auto_paused audit line: {}", runs);
        });
    }

    /// `backoff_secs` grows exponentially and clamps to the cap.
    #[test]
    fn backoff_secs_caps() {
        assert_eq!(backoff_secs(100, 1), 200);
        assert_eq!(backoff_secs(100, 2), 400);
        assert_eq!(backoff_secs(100, 5), 3200);
        assert_eq!(backoff_secs(100, 6), BACKOFF_CAP_SECS); // 6400 -> capped
        assert_eq!(backoff_secs(100, 30), BACKOFF_CAP_SECS); // no overflow panic
    }

    #[test]
    fn bound_queue_is_handed_to_lead_and_wake_retries_back_off() {
        let unbound: crate::continuous::queue::QueueStats = serde_json::from_value(serde_json::json!({
            "pending": 1, "claimed": 0, "oldest_pending_at": null
        })).unwrap();
        let bound: crate::continuous::queue::QueueStats = serde_json::from_value(serde_json::json!({
            "pending": 1, "claimed": 0, "oldest_pending_at": null,
            "binding": {"consumer": "ingest"}
        })).unwrap();
        assert!(scheduler_should_consume_queue(&unbound));
        assert!(!scheduler_should_consume_queue(&bound));
        assert_eq!(queue_wake_backoff(1), QUEUE_WAKE_SWEEP_SECS * 2);
        assert_eq!(queue_wake_backoff(99), QUEUE_WAKE_BACKOFF_CAP_SECS);
    }

    #[test]
    fn monitor_alert_transitions_raise_once_and_clear_once() {
        let old = HashMap::new();
        let current = HashMap::from([(String::from("late:one"), String::from("late"))]);
        let (raised, cleared) = monitor_alert_transitions(&old, &current);
        assert_eq!(raised, vec!["late:one"]);
        assert!(cleared.is_empty());
        let (raised, cleared) = monitor_alert_transitions(&current, &current);
        assert!(raised.is_empty());
        assert!(cleared.is_empty());
        let (raised, cleared) = monitor_alert_transitions(&current, &HashMap::new());
        assert!(raised.is_empty());
        assert_eq!(cleared, vec!["late:one"]);
    }

    #[test]
    fn monitor_does_not_mark_running_or_live_current_runs_late() {
        assert!(!overdue_alerts_allowed(Some(RunStatus::Running), false));
        // A persistent lead remains live between runs; once its last run is
        // terminal, that session is not a current run and overdue math is
        // allowed again.
        assert!(overdue_alerts_allowed(Some(RunStatus::Done), false));
        assert!(!overdue_alerts_allowed(None, true));
        assert!(owns_continuous_scheduler(true, false));
        assert!(!owns_continuous_scheduler(false, false));
        assert!(!owns_continuous_scheduler(true, true));
    }

    #[test]
    fn continuous_marker_health_is_detected_without_next_fire_math() {
        let team = serde_json::json!({
            "id": "ingest",
            "continuous": {
                "lead_member_id": "mem-ingest",
                "lead_session_uid": "ts-ingest",
                "health": "missed",
                "queues": [{"queue": "momentum", "pending": 1, "oldest_item_age_seconds": 4000.0}]
            }
        });
        let marker = continuous_team_marker(&team).expect("marker");
        assert_eq!(marker["health"], "missed");
        assert_eq!(marker["queues"][0]["queue"], "momentum");
        assert!(continuous_team_marker(&serde_json::json!({"id":"ordinary"})).is_none());
    }

    #[test]
    fn raw_marker_without_live_projection_does_not_page_dead_lead() {
        let raw = serde_json::json!({
            "id": "ingest",
            "continuous": {"lead_member_id": "mem-ingest", "host_id": "cm-manager"}
        });
        let marker = continuous_team_marker(&raw).expect("marker");
        assert!(marker["lead_session_uid"].is_null());
        assert!(!should_alert_missing_lead(marker, None));
    }

    #[test]
    fn monitor_latch_survives_restart_and_episode_keys_change() {
        let _tmp = with_temp_home(|| {
            let active = HashMap::from([(String::from("late:ingest"), String::from("old text"))]);
            let episodes = HashMap::from([(String::from("late:ingest"), 3u64)]);
            save_monitor_latch(&active, &episodes);
            let (loaded_active, loaded_episodes) = load_monitor_latch();
            assert_eq!(loaded_active, active);
            assert_eq!(loaded_episodes, episodes);
            let first = format!("continuous-alert:late:ingest:{}", loaded_episodes["late:ingest"] + 1);
            let second = format!("continuous-alert:late:ingest:{}", loaded_episodes["late:ingest"] + 2);
            assert_ne!(first, second);
            assert!(monitor_latch_path().exists());
        });
    }

    /// A compact-only fire (`FiredCompact`) advances like a success but floors
    /// the spacing at [`COMPACT_SETTLE_SPACING_SECS`]: the next fire must not
    /// paste a prompt into the PTY while `/compact`'s async summarization turn
    /// is still running (the paste would be dropped — for a Consumer that
    /// strands the batch as consumed-but-unprocessed). A cadence LONGER than
    /// the floor keeps its own spacing.
    #[test]
    fn fired_compact_floors_next_fire_at_settle_spacing() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            let now = 1_000u64;

            // Consumer spacing (60s) is well under the settle floor → floored.
            let mut c = consumer_task("compact-consumer", "q", 50, 1);
            c.consecutive_failures = 3;
            task::save(&c).expect("save");
            sched.advance_after_fire("compact-consumer", FireOutcome::FiredCompact, now);
            let r = task::load_one("compact-consumer").unwrap();
            assert_eq!(
                r.next_fire_at,
                now + COMPACT_SETTLE_SPACING_SECS,
                "consumer spacing floored to the compact settle window",
            );
            assert_eq!(r.consecutive_failures, 0, "a compact fire is a success");
            assert_eq!(r.last_fired_at, now);

            // A Periodic cadence longer than the floor keeps its own spacing.
            let every = COMPACT_SETTLE_SPACING_SECS + 100;
            task::save(&periodic_task("compact-periodic", every, 0)).expect("save");
            sched.advance_after_fire("compact-periodic", FireOutcome::FiredCompact, now);
            let p = task::load_one("compact-periodic").unwrap();
            assert_eq!(p.next_fire_at, now + every, "longer cadence unfloored");
        });
    }

    /// A benign skip (busy/paused/duplicate) neither bumps failures nor moves
    /// next_fire_at — the task retries next due tick — and does NOT stamp
    /// `last_fired_at`: nothing was delivered.
    #[test]
    fn skipped_fire_does_not_bump_failures_or_advance() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            let mut t = periodic_task("skip", 100, 7);
            t.last_fired_at = 400;
            task::save(&t).expect("save");
            sched.advance_after_fire("skip", FireOutcome::Skipped, 1000);
            let r = task::load_one("skip").unwrap();
            assert_eq!(r.consecutive_failures, 0);
            assert_eq!(r.last_fired_at, 400, "a skip is not a fire");
            assert_eq!(r.next_fire_at, 7, "next_fire_at left to retry");
        });
    }

    /// (a) `last_fired_at` means "a prompt was DELIVERED". Only real fires
    /// stamp it; a `SkipActive` (run still Running) and a failed launch leave it
    /// alone, because the queue's wait and the wedge closer's quiet clock both
    /// keep running through them.
    #[test]
    fn only_real_fires_stamp_last_fired_at() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            let mut t = consumer_task("stamp", "q", 3600, 0);
            t.last_fired_at = 5_000;
            task::save(&t).expect("save");

            sched.advance_after_fire("stamp", FireOutcome::SkipActive, 9_000);
            assert_eq!(
                task::load_one("stamp").unwrap().last_fired_at,
                5_000,
                "a run-active skip is not a fire",
            );
            sched.advance_after_fire("stamp", FireOutcome::Failed, 9_100);
            assert_eq!(
                task::load_one("stamp").unwrap().last_fired_at,
                5_000,
                "a failed launch delivered nothing",
            );
            sched.advance_after_fire("stamp", FireOutcome::Fired, 9_200);
            assert_eq!(
                task::load_one("stamp").unwrap().last_fired_at,
                9_200,
                "an actual fire stamps",
            );
            sched.advance_after_fire("stamp", FireOutcome::FiredCompact, 9_300);
            assert_eq!(
                task::load_one("stamp").unwrap().last_fired_at,
                9_300,
                "a compact fire is a delivery too",
            );
        });
    }

    // ----- full tick_once integration (fire spied) -----

    /// A due Periodic task fires exactly once through `tick_once` and advances
    /// catch-up-once. The fire spy stands in for `methods::trigger` so no real
    /// agent spawns.
    #[test]
    fn tick_once_fires_due_periodic_task_and_advances() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            sched.arm_fire_spy(FireOutcome::Fired);
            task::save(&periodic_task("ticked", 3600, 1)).expect("save"); // overdue

            let t0 = task::now_unix();
            sched.tick_once();
            let t1 = task::now_unix();

            assert_eq!(sched.fire_spy_calls(), vec!["ticked".to_string()]);
            let r = task::load_one("ticked").unwrap();
            assert!(
                r.next_fire_at >= t0 + 3600 && r.next_fire_at <= t1 + 3600,
                "advanced catch-up-once from now: {}",
                r.next_fire_at,
            );
            assert!(r.next_fire_at > t1, "next fire is in the future (no immediate re-fire)");
        });
    }

    /// A Consumer task fires through `tick_once` when its queue is deep enough
    /// (depth override stands in for the API poll) and advances by the small
    /// Consumer spacing, not a periodic cadence.
    #[test]
    fn tick_once_fires_due_consumer_task_and_advances_by_spacing() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            sched.arm_fire_spy(FireOutcome::Fired);
            sched.set_depth_override(
                [("proposals".to_string(), 5u64)].into_iter().collect(),
            );
            task::save(&consumer_task("consumer-fire", "proposals", 21_600, 3))
                .expect("save");

            let t0 = task::now_unix();
            sched.tick_once();
            let t1 = task::now_unix();

            assert_eq!(sched.fire_spy_calls(), vec!["consumer-fire".to_string()]);
            let r = task::load_one("consumer-fire").unwrap();
            assert!(
                r.next_fire_at >= t0 + CONSUMER_REFIRE_SPACING_SECS
                    && r.next_fire_at <= t1 + CONSUMER_REFIRE_SPACING_SECS,
                "advanced by the Consumer spacing (not the window): {}",
                r.next_fire_at,
            );
            assert_eq!(r.consecutive_failures, 0);
        });
    }

    /// A Consumer task with an empty queue never fires, whatever the window.
    #[test]
    fn tick_once_skips_consumer_with_empty_queue() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            sched.arm_fire_spy(FireOutcome::Fired);
            sched.set_depth_override(HashMap::new()); // all queues read depth 0
            let mut t = consumer_task("consumer-empty", "proposals", 60, 1);
            t.last_fired_at = 1; // window long elapsed
            task::save(&t).expect("save");

            sched.tick_once();

            assert!(sched.fire_spy_calls().is_empty(), "empty queue never fires");
        });
    }

    /// A Consumer whose last run is still Running is NOT re-fired — even in
    /// Persistent run_mode (unlike Periodic-Persistent) — but its not-before
    /// gate advances so the due check doesn't hot-loop. The batch waits for
    /// `report_done`.
    #[test]
    fn tick_once_consumer_run_active_skips_both_run_modes() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            sched.arm_fire_spy(FireOutcome::Fired);
            sched.set_depth_override(
                [("proposals".to_string(), 50u64)].into_iter().collect(),
            );
            let mut t = consumer_task("consumer-active", "proposals", 60, 1);
            assert_eq!(t.run_mode, RunMode::Persistent, "the harder case");
            t.last_run = Some(RunRecord {
                seq: 3,
                fire_token: "ft-live".into(),
                started_at: task::now_unix(),
                finished_at: None,
                session_uid: Some("ts-live".into()),
                status: RunStatus::Running,
                trigger_source: "operator".into(),
            });
            task::save(&t).expect("save");

            let t0 = task::now_unix();
            sched.tick_once();

            assert!(sched.fire_spy_calls().is_empty(), "run-active Consumer must not re-fire");
            let r = task::load_one("consumer-active").unwrap();
            assert!(
                r.next_fire_at >= t0 + CONSUMER_REFIRE_SPACING_SECS,
                "SkipActive advances the not-before gate: {}",
                r.next_fire_at,
            );
            assert_eq!(r.consecutive_failures, 0, "benign skip, not a failure");
        });
    }

    /// (a) THE REGRESSION: a run that outlives `window_secs` must not cost the
    /// consumer a second window. Window 3600, a run active for 4000 s (skipped
    /// every 60 s by the run-active gate), then the run completes → the very
    /// next due check FIRES. The old unconditional `last_fired_at = now` in
    /// `advance_after_fire` restarted the window at each skip, so this consumer
    /// sat idle for another full hour with a non-empty queue — and with
    /// `depth_threshold = 0` (the live `scraper-creation` shape) there is no
    /// burst arm to rescue it, which halves throughput.
    #[test]
    fn long_run_skip_does_not_restart_the_consumer_window() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            // A LIVE session so the 4000s-old run is genuinely in flight and
            // `reconcile_orphans` leaves it alone. No transcript is bound, so
            // the wedge pass has nothing to judge and skips it too.
            insert_live_session(&state, "ts-long");
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            sched.arm_fire_spy(FireOutcome::Fired);
            // Queue holds items, but reports no oldest-wait, so the window arm
            // rides on `last_fired_at` alone — isolating THIS fix from (b).
            sched.set_depth_override([("proposals".to_string(), 3u64)].into_iter().collect());

            let now = task::now_unix();
            let fired_at = now - 4_000; // the run has been going 4000 s
            let mut t = consumer_task("long-run", "proposals", 3_600, 0);
            t.last_fired_at = fired_at;
            t.last_run = Some(RunRecord {
                seq: 9,
                fire_token: "ft-long".into(),
                started_at: fired_at,
                finished_at: None,
                session_uid: Some("ts-long".into()),
                status: RunStatus::Running,
                trigger_source: SCHEDULER_CALLER_TOKEN.into(),
            });
            task::save(&t).expect("save");

            // The due loop selects it (queue deep, window long past) but the
            // run-active gate skips the fire.
            sched.tick_once();
            assert!(sched.fire_spy_calls().is_empty(), "run active: no fire");
            let skipped = task::load_one("long-run").unwrap();
            assert_eq!(
                skipped.last_fired_at, fired_at,
                "the skip must NOT restart the window",
            );

            // The run completes; its 60 s not-before gate elapses.
            let _ = task::modify("long-run", |t| {
                if let Some(r) = t.last_run.as_mut() {
                    r.status = RunStatus::Done;
                    r.finished_at = Some(task::now_unix());
                }
                t.next_fire_at = 0;
            });

            sched.tick_once();
            assert_eq!(
                sched.fire_spy_calls(),
                vec!["long-run".to_string()],
                "fires immediately once the run ends — no second window wait",
            );
            assert!(
                task::load_one("long-run").unwrap().last_fired_at > fired_at,
                "the real fire restamps the window",
            );
        });
    }

    /// (b) end-to-end through `tick_once`: a consumer that fired seconds ago is
    /// STILL due when the queue holds an item older than the window — the arm
    /// reads `oldest_pending_at` off the snapshot.
    #[test]
    fn tick_once_fires_consumer_on_an_hour_old_item_after_a_recent_fire() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            sched.arm_fire_spy(FireOutcome::Fired);
            let now = task::now_unix();
            sched.set_depth_override_entries(
                [(
                    "proposals".to_string(),
                    QueueDepth {
                        pending: 1,
                        oldest_pending_at: Some(now - 4_000),
                        fetched_at: now,
                    },
                )]
                .into_iter()
                .collect(),
            );
            let mut t = consumer_task("aged-item", "proposals", 3_600, 0);
            t.last_fired_at = now - 10; // fired seconds ago
            task::save(&t).expect("save");

            sched.tick_once();

            assert_eq!(sched.fire_spy_calls(), vec!["aged-item".to_string()]);
        });
    }

    /// A disabled scheduler's `tick_once` is a total no-op — no fire, no advance.
    #[test]
    fn tick_once_noop_when_scheduler_disabled() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            state.lock().unwrap().config.scheduler.enabled = false;
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            sched.arm_fire_spy(FireOutcome::Fired);
            task::save(&periodic_task("disabled-tick", 3600, 1)).expect("save");

            sched.tick_once();

            assert!(sched.fire_spy_calls().is_empty(), "disabled scheduler fires nothing");
            let r = task::load_one("disabled-tick").unwrap();
            assert_eq!(r.next_fire_at, 1, "next_fire_at untouched when disabled");
        });
    }

    // ----- (c) supervision -----

    /// A supervised Persistent task whose pinned session is dead
    /// (registry-absent) is respawned via the fire funnel + gets a
    /// `"supervised_restart"` audit line.
    #[test]
    fn supervision_respawns_dead_persistent_session() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            sched.arm_fire_spy(FireOutcome::Fired);
            let mut t = ContinuousTask::new(
                "sup".into(),
                "sup".into(),
                "ws-sup".into(),
                "/tmp/r".into(),
                Engine::Claude,
                RunMode::Persistent,
                Schedule::OnDemand, // not Periodic — only supervision can fire it
                "go".into(),
            );
            t.supervise = true;
            t.current_session_uid = Some("ts-dead".into()); // absent from registry => dead
            task::save(&t).expect("save");

            sched.tick_once();

            assert_eq!(sched.fire_spy_calls(), vec!["sup".to_string()]);
            let runs = std::fs::read_to_string(task::runs_log_path("sup")).unwrap();
            assert!(
                runs.contains("\"supervised_restart\""),
                "supervised_restart audit line: {}",
                runs,
            );
        });
    }

    /// A supervised Persistent task that never fired (no current_session_uid) is
    /// NOT bootstrapped by supervision — it waits for an explicit fire.
    #[test]
    fn supervision_skips_task_with_no_session() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            sched.arm_fire_spy(FireOutcome::Fired);
            let mut t = ContinuousTask::new(
                "sup-none".into(),
                "sup-none".into(),
                "ws".into(),
                "/tmp/r".into(),
                Engine::Claude,
                RunMode::Persistent,
                Schedule::OnDemand,
                "go".into(),
            );
            t.supervise = true; // but current_session_uid stays None
            task::save(&t).expect("save");

            sched.tick_once();

            assert!(sched.fire_spy_calls().is_empty(), "no session to restart");
        });
    }

    // ----- (c.2) watchdog (Phase 3b: fresh-hang detection) -----

    /// Insert a LIVE `/bin/sleep` DaemonSession under `uid` — the registry entry
    /// the watchdog's liveness probe (`session_is_dead`) + the auto-escalate kill
    /// path read (no real claude). `DaemonSession::spawn` arms its reaper with
    /// `on_exit=None`, so a killed session is LEFT in the registry (the
    /// kill_session-semantics assertion relies on that). The session's
    /// `DaemonSession` drops with `state` at end of test, SIGKILLing the child.
    fn insert_live_session(state: &Arc<Mutex<DaemonState>>, uid: &str) {
        let mut sp = crate::session::SpawnParams::new(uid, "worker", "/bin/sleep");
        sp.args = vec!["60".to_string()];
        sp.session_type = "claude-code".to_string();
        let ds = crate::session::DaemonSession::spawn(sp).expect("spawn /bin/sleep");
        state.lock().unwrap().sessions.insert(uid.to_string(), ds);
    }

    /// A FRESH `OnDemand` task with a `Running` `last_run` pinned to `stuck_uid`
    /// and a tiny `max_runtime_secs`. `started_at = 1` makes the elapsed against
    /// the real `now_unix()` enormous, so the run is unconditionally past budget.
    /// `OnDemand` keeps it out of `collect_due`, isolating the watchdog from the
    /// due loop.
    fn fresh_running_task(id: &str, stuck_uid: &str, max_runtime_secs: u32) -> ContinuousTask {
        let mut t = ContinuousTask::new(
            id.into(),
            id.into(),
            format!("ws-{}", id),
            "/tmp/repo".into(),
            Engine::Claude,
            RunMode::Fresh,
            Schedule::OnDemand,
            "go".into(),
        );
        t.max_runtime_secs = Some(max_runtime_secs);
        t.last_run = Some(RunRecord {
            seq: 1,
            fire_token: "ft-stuck-1".into(),
            started_at: 1,
            finished_at: None,
            session_uid: Some(stuck_uid.into()),
            status: RunStatus::Running,
            trigger_source: "operator".into(),
        });
        t.run_count = 1;
        t
    }

    /// A PERSISTENT orchestrator whose session is ALIVE but whose transcript has
    /// not grown since the last fire (fired > budget ago) is STALLED: the pass
    /// SURFACES it (a `"stalled"` runs.jsonl line) exactly once per fire episode
    /// and does NOT mutate the run/task (surface-only — no pause, no spawn). A
    /// second pass in the same episode does not re-alert (the in-memory latch).
    #[test]
    fn persistent_stall_pass_surfaces_wedged_orchestrator_once() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            state.lock().unwrap().config.scheduler.persistent_max_stall_secs = Some(100);
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let uid = "ts-persistent-stall-0";
            insert_live_session(&state, uid);

            // A transcript file whose mtime is the ground-truth "last output".
            let home = std::env::var("HOME").expect("HOME");
            let transcript = std::path::Path::new(&home).join("stall-transcript.jsonl");
            std::fs::write(&transcript, b"{}\n").expect("write transcript");
            state
                .lock()
                .unwrap()
                .sessions
                .get_mut(uid)
                .unwrap()
                .transcript_path = Some(transcript.to_string_lossy().into_owned());
            let mtime = mtime_unix(&transcript).expect("mtime");

            // A persistent orchestrator fired 1000s AFTER that last write, so the
            // transcript has NOT grown since the fire.
            let fired_at = mtime + 1000;
            let mut t = ContinuousTask::new(
                "pstall".into(),
                "pstall".into(),
                "ws-pstall".into(),
                "/tmp/repo".into(),
                Engine::Claude,
                RunMode::Persistent,
                Schedule::Periodic { every_secs: 3600 },
                "go".into(),
            );
            t.last_fired_at = fired_at;
            t.current_session_uid = Some(uid.into());
            t.run_count = 5;
            t.last_run = Some(RunRecord {
                seq: 5,
                fire_token: "ft-p-5".into(),
                started_at: fired_at,
                finished_at: None,
                session_uid: Some(uid.into()),
                status: RunStatus::Running,
                trigger_source: "scheduler".into(),
            });
            task::save(&t).expect("save");

            // now = past the budget after the fire.
            let now = fired_at + 100 + 1;
            let tasks = task::load_all();
            sched.persistent_stall_pass(&tasks, now);

            let runs =
                std::fs::read_to_string(task::runs_log_path("pstall")).expect("runs.jsonl");
            assert_eq!(runs.matches("\"stalled\"").count(), 1, "one stalled line: {}", runs);

            // Surface-only: the run/task are untouched.
            let reloaded = task::load_one("pstall").expect("load");
            assert_eq!(
                reloaded.last_run.as_ref().unwrap().status,
                RunStatus::Running,
                "surface-only: run stays Running",
            );
            assert!(!reloaded.paused, "surface-only: not auto-paused");

            // Idempotent within the episode: a second pass does NOT re-alert.
            sched.persistent_stall_pass(&tasks, now + 1);
            let runs2 =
                std::fs::read_to_string(task::runs_log_path("pstall")).expect("runs.jsonl");
            assert_eq!(runs2.matches("\"stalled\"").count(), 1, "no re-alert: {}", runs2);
        });
    }

    /// A fresh run ALIVE past its `max_runtime_secs` (and under the investigation
    /// cap) is STUCK: the watchdog snapshots the evidence and spawns a fresh
    /// investigator, binding `investigator_uid` + bumping `investigation_count`.
    /// The spawn boundary is spied so no real claude launches; the stuck run
    /// stays `Running` (the investigator decides its fate).
    #[test]
    fn watchdog_spawns_investigator_when_alive_past_max_runtime() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let stuck_uid = "ts-stuck-aaaa-0";
            insert_live_session(&state, stuck_uid);
            task::save(&fresh_running_task("wd-spawn", stuck_uid, 1)).expect("save");

            crate::control::methods::arm_continuous_spawn_spy_for_test();
            sched.tick_once();

            // Exactly one investigator spawn reached the (spied) boundary, tagged.
            let captured = crate::control::methods::take_continuous_spawn_spy_for_test();
            assert_eq!(captured.len(), 1, "exactly one investigator spawn");
            assert_eq!(captured[0]["label"], serde_json::json!("investigator"));
            assert_eq!(captured[0]["continuous_task_id"], serde_json::json!("wd-spawn"));
            assert_eq!(captured[0]["session_type"], serde_json::json!("claude-code"));

            let reloaded = task::load_one("wd-spawn").unwrap();
            assert_eq!(reloaded.investigation_count, 1, "one investigation recorded");
            assert!(reloaded.investigator_uid.is_some(), "investigator bound");
            assert_eq!(
                reloaded.last_run.as_ref().unwrap().status,
                RunStatus::Running,
                "the stuck run stays Running — the investigator decides",
            );

            // The snapshot landed (metadata.json at minimum — no transcript bound
            // on the /bin/sleep session, so that artifact is skipped best-effort).
            let meta = task::task_dir("wd-spawn")
                .join("stuck")
                .join("1")
                .join("metadata.json");
            assert!(meta.exists(), "snapshot metadata.json written: {}", meta.display());

            // spawn_investigator appended a "stuck" audit line.
            let runs = std::fs::read_to_string(task::runs_log_path("wd-spawn")).unwrap();
            assert!(runs.contains("\"stuck\""), "stuck audit line: {}", runs);
        });
    }

    /// While a LIVE investigator is already on the stuck run, the watchdog does
    /// NOTHING this tick — no second investigator, no escalation, counters
    /// untouched.
    #[test]
    fn watchdog_skips_when_live_investigator_present() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let stuck_uid = "ts-stuck-bbbb-0";
            let inv_uid = "ts-inv-bbbb-0";
            insert_live_session(&state, stuck_uid);
            insert_live_session(&state, inv_uid); // investigator is ALIVE
            let mut t = fresh_running_task("wd-skip", stuck_uid, 1);
            t.investigator_uid = Some(inv_uid.to_string());
            t.investigation_count = 1;
            task::save(&t).expect("save");

            crate::control::methods::arm_continuous_spawn_spy_for_test();
            sched.tick_once();

            let captured = crate::control::methods::take_continuous_spawn_spy_for_test();
            assert!(captured.is_empty(), "no new investigator while one is alive");

            let reloaded = task::load_one("wd-skip").unwrap();
            assert_eq!(reloaded.investigation_count, 1, "count unchanged");
            assert_eq!(reloaded.investigator_uid.as_deref(), Some(inv_uid));
            assert_eq!(
                reloaded.last_run.as_ref().unwrap().status,
                RunStatus::Running,
                "stuck run untouched while the investigator works",
            );
            let runs =
                std::fs::read_to_string(task::runs_log_path("wd-skip")).unwrap_or_default();
            assert!(!runs.contains("\"escalated\""), "must not escalate: {}", runs);
        });
    }

    #[test]
    fn drain_prevents_watchdog_intervention_from_a_stale_snapshot() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = ContinuousScheduler::new(Arc::clone(&state));
            let uid = "drain-stale-worker";
            insert_live_session(&state, uid);
            for count in [0, 100] {
                let mut snapshot = fresh_running_task("drain-watchdog", uid, 1);
                snapshot.investigation_count = count;
                task::save(&snapshot).unwrap();
                crate::control::methods::continuous_drain(
                    &state,
                    &serde_json::json!({"task_id": snapshot.task_id}),
                )
                .unwrap();
                crate::control::methods::arm_continuous_spawn_spy_for_test();
                sched.watchdog_pass(&[snapshot], task::now_unix());
                assert!(crate::control::methods::take_continuous_spawn_spy_for_test().is_empty());
                let current = task::load_one("drain-watchdog").unwrap();
                assert_eq!(current.last_run.unwrap().status, RunStatus::Running);
                assert_eq!(current.investigation_count, count);
                assert!(!sched.session_is_dead(uid));
            }
        });
    }

    #[test]
    fn codex_watchdog_spawns_a_codex_investigator() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = ContinuousScheduler::new(Arc::clone(&state));
            let uid = "codex-watchdog-worker";
            insert_live_session(&state, uid);
            let mut t = fresh_running_task("codex-watchdog", uid, 1);
            t.engine = Engine::Codex;
            task::save(&t).unwrap();
            crate::control::methods::arm_continuous_spawn_spy_for_test();
            sched.watchdog_pass(&[t], task::now_unix());
            let spawns = crate::control::methods::take_continuous_spawn_spy_for_test();
            assert_eq!(spawns.len(), 1);
            assert_eq!(spawns[0]["session_type"], "codex");
            let current = task::load_one("codex-watchdog").unwrap();
            assert_eq!(current.investigation_count, 1);
            assert!(current.investigator_uid.is_some());
            assert_eq!(current.last_run.unwrap().status, RunStatus::Running);
        });
    }

    /// At the investigation cap (`investigation_count == max_investigations`,
    /// default 2) the watchdog AUTO-ESCALATES: it kills the stuck session via
    /// kill_session semantics (left in registry, operator-kill flag set), flips
    /// `last_run` to Stuck, clears the investigator, and writes an "escalated"
    /// audit line — and spawns NO further investigator.
    #[test]
    fn watchdog_auto_escalates_when_investigation_cap_reached() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let stuck_uid = "ts-stuck-cccc-0";
            insert_live_session(&state, stuck_uid);
            // default max_investigations == 2; count == 2 => cap reached.
            let mut t = fresh_running_task("wd-cap", stuck_uid, 1);
            t.investigation_count = 2;
            task::save(&t).expect("save");

            crate::control::methods::arm_continuous_spawn_spy_for_test();
            sched.tick_once();

            let captured = crate::control::methods::take_continuous_spawn_spy_for_test();
            assert!(captured.is_empty(), "cap reached => no investigator spawn");

            let reloaded = task::load_one("wd-cap").unwrap();
            assert_eq!(
                reloaded.last_run.as_ref().unwrap().status,
                RunStatus::Stuck,
                "auto-escalate flips last_run to Stuck",
            );
            assert!(
                reloaded.investigator_uid.is_none(),
                "investigator cleared on escalate",
            );

            // kill_session semantics: the stuck session is killed but LEFT in the
            // registry with the operator-kill flag set (so the reaper broadcasts
            // ManifestDiff::Exited — never a bare sessions.remove()).
            {
                let s = state.lock().unwrap();
                let stuck = s
                    .sessions
                    .get(stuck_uid)
                    .expect("stuck session left in registry");
                assert!(
                    stuck.last_exit.operator_kill_requested(),
                    "escalate killed via kill_session semantics",
                );
            }

            let runs = std::fs::read_to_string(task::runs_log_path("wd-cap")).unwrap();
            assert!(runs.contains("\"escalated\""), "escalated audit line: {}", runs);
        });
    }

    /// A LIVE investigator that has blown its OWN runtime budget
    /// (`default_investigator_runtime_secs`, default 600s) is ABANDONED: killed
    /// via kill_session semantics, its binding cleared, an "investigator_timeout"
    /// audit written — and NO new investigator spawned this tick (next tick the
    /// count check re-investigates or escalates). Without this a wedged-but-alive
    /// investigator would pin the stuck run forever.
    #[test]
    fn watchdog_abandons_timed_out_investigator() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let stuck_uid = "ts-stuck-dddd-0";
            let inv_uid = "ts-inv-dddd-0";
            insert_live_session(&state, stuck_uid);
            insert_live_session(&state, inv_uid); // investigator ALIVE but wedged
            let mut t = fresh_running_task("wd-invtimeout", stuck_uid, 1);
            t.investigator_uid = Some(inv_uid.to_string());
            t.investigation_count = 1;
            // Spawned well past the default 600s investigator budget => over budget.
            t.investigator_started_at = Some(task::now_unix().saturating_sub(700));
            task::save(&t).expect("save");

            crate::control::methods::arm_continuous_spawn_spy_for_test();
            sched.tick_once();

            // No NEW investigator this tick (abandon -> continue; re-eval next tick).
            let captured = crate::control::methods::take_continuous_spawn_spy_for_test();
            assert!(captured.is_empty(), "abandon spawns no new investigator this tick");

            let reloaded = task::load_one("wd-invtimeout").unwrap();
            assert!(reloaded.investigator_uid.is_none(), "wedged investigator binding cleared");
            assert!(reloaded.investigator_started_at.is_none(), "investigator clock cleared");
            assert_eq!(reloaded.investigation_count, 1, "count NOT bumped by abandon");
            assert_eq!(
                reloaded.last_run.as_ref().unwrap().status,
                RunStatus::Running,
                "the stuck WORKER run stays Running — only the investigator is abandoned",
            );

            // The INVESTIGATOR (not the worker) was killed via kill_session
            // semantics: left in the registry with the operator-kill flag set.
            {
                let s = state.lock().unwrap();
                let inv = s.sessions.get(inv_uid).expect("investigator left in registry");
                assert!(
                    inv.last_exit.operator_kill_requested(),
                    "investigator killed via kill_session semantics",
                );
                let worker = s.sessions.get(stuck_uid).expect("worker still present");
                assert!(
                    !worker.last_exit.operator_kill_requested(),
                    "the worker is NOT killed by abandon",
                );
            }

            let runs = std::fs::read_to_string(task::runs_log_path("wd-invtimeout")).unwrap();
            assert!(runs.contains("\"investigator_timeout\""), "timeout audit: {}", runs);
            assert!(!runs.contains("\"escalated\""), "abandon is not an escalation: {}", runs);
        });
    }

    /// `fresh_run_active` is FRESH-only: a Persistent task with a Running
    /// `last_run` is EXEMPT from DUE-SKIP-ACTIVE (it reuses one live session, so
    /// re-delivery is the intended persistent behavior).
    #[test]
    fn fresh_run_active_is_fresh_only() {
        let mut fresh = fresh_running_task("fra-fresh", "ts-x", 60);
        assert!(fresh_run_active(&fresh), "fresh + Running => active");
        fresh.run_mode = RunMode::Persistent;
        assert!(!fresh_run_active(&fresh), "persistent is exempt");
        fresh.run_mode = RunMode::Fresh;
        fresh.last_run.as_mut().unwrap().status = RunStatus::Done;
        assert!(!fresh_run_active(&fresh), "a finished run is not active");
    }

    // ----- (e) DUE-SKIP-ACTIVE (Phase 3b) -----

    /// A FRESH Periodic task that is DUE but whose prior run is still `Running`
    /// is NOT re-fired (no overlapping fresh runs) — yet `next_fire_at` STILL
    /// advances catch-up-once and `consecutive_failures` is NOT bumped.
    /// (`max_runtime_secs=None` keeps the watchdog OFF so only DUE-SKIP-ACTIVE
    /// is exercised.)
    #[test]
    fn due_check_skips_active_fresh_run_but_advances() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            sched.arm_fire_spy(FireOutcome::Fired); // would record a fire if one happened
            // A genuinely-ACTIVE run has a LIVE session in the registry. Without
            // one, reconcile_orphans now (correctly) treats the run as a dead
            // stranded run and recovers it — so register a live session to
            // isolate DUE-SKIP-ACTIVE from restart-reconciliation.
            insert_live_session(&state, "ts-active-0");
            let mut t = periodic_task("skip-active", 100, 1); // due (next_fire_at=1)
            t.last_run = Some(RunRecord {
                seq: 1,
                fire_token: "ft-active-1".into(),
                started_at: 1,
                finished_at: None,
                session_uid: Some("ts-active-0".into()),
                status: RunStatus::Running,
                trigger_source: "operator".into(),
            });
            t.run_count = 1;
            task::save(&t).expect("save");

            let t0 = task::now_unix();
            sched.tick_once();
            let t1 = task::now_unix();

            assert!(
                sched.fire_spy_calls().is_empty(),
                "an active fresh run must not be re-fired",
            );
            let r = task::load_one("skip-active").unwrap();
            assert!(
                r.next_fire_at >= t0 + 100 && r.next_fire_at <= t1 + 100,
                "next_fire_at advanced catch-up-once: {}",
                r.next_fire_at,
            );
            assert!(r.next_fire_at > t1, "advanced into the future, not a re-fire");
            assert_eq!(
                r.consecutive_failures, 0,
                "skip-active is benign — does not bump failures",
            );
            assert_eq!(
                r.last_run.as_ref().unwrap().status,
                RunStatus::Running,
                "the active run is left untouched",
            );
        });
    }

    /// `advance_after_fire(SkipActive)` advances `next_fire_at` catch-up-once
    /// (like Fired) but — unlike Fired — does NOT reset `consecutive_failures`,
    /// and — unlike Skipped — DOES advance the not-before gate. It advances
    /// only that gate: `last_fired_at` tracks DELIVERIES and a skip is not one
    /// (see `only_real_fires_stamp_last_fired_at`).
    #[test]
    fn advance_skip_active_advances_without_touching_failures() {
        let _tmp = with_temp_home(|| {
            let sched = scheduler();
            let mut t = periodic_task("sa-advance", 100, 7);
            t.consecutive_failures = 3; // pre-existing streak must be preserved
            t.last_fired_at = 600;
            task::save(&t).expect("save");

            sched.advance_after_fire("sa-advance", FireOutcome::SkipActive, 1000);

            let r = task::load_one("sa-advance").unwrap();
            assert_eq!(r.next_fire_at, 1100, "advanced now + every");
            assert_eq!(r.last_fired_at, 600, "the fire clock is untouched");
            assert_eq!(r.consecutive_failures, 3, "neither bumped nor reset");
        });
    }

    // ----- panic safety (twin of the poller's hand-rolled test) -----

    /// Mirrors `WorkflowPoller::panic_in_poll_once_is_captured_into_panic_record`:
    /// drive the `catch_unwind` + `panic_record` machinery inline (same code
    /// path shape) so the assertions are deterministic without fighting
    /// libtest's stderr capture.
    #[test]
    fn panic_in_tick_once_is_captured_into_panic_record() {
        let sched = ContinuousScheduler::new(Arc::new(Mutex::new(DaemonState::default())));
        assert!(sched.panic_record().is_none(), "no panics before any tick");
        for (i, msg) in ["first synthetic panic", "second synthetic panic"]
            .iter()
            .enumerate()
        {
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| panic!("{}", *msg)));
            if let Err(panic) = result {
                let extracted = panic_payload_to_string(&panic);
                let mut rec = sched.panic_record.lock().unwrap();
                let count = rec.as_ref().map(|r| r.count + 1).unwrap_or(1);
                *rec = Some(PanicRecord {
                    message: extracted,
                    count,
                });
            }
            let rec = sched.panic_record().expect("record set after panic");
            assert_eq!(rec.count, (i + 1) as u64);
            assert_eq!(rec.message, *msg);
        }
    }

    /// `panic_payload_to_string` recovers the message from a `&'static str`
    /// panic and from a `String` panic.
    #[test]
    fn panic_payload_extracts_static_str_and_string() {
        let s = std::panic::catch_unwind(|| panic!("static str panic")).unwrap_err();
        assert_eq!(panic_payload_to_string(&s), "static str panic");

        let owned = "owned string panic".to_string();
        let p = std::panic::catch_unwind(move || panic!("{}", owned)).unwrap_err();
        assert_eq!(panic_payload_to_string(&p), "owned string panic");
    }

    // ----- lifecycle -----

    /// Shutdown latency is bounded by the (small, test) tick interval — pins the
    /// chunked-sleep shutdown check. Wrapped in a temp HOME so the loop thread's
    /// `tick_once` reads an EMPTY continuous-tasks dir (no real fires).
    #[test]
    fn shutdown_latency_bounded_by_tick_interval() {
        let _tmp = with_temp_home(|| {
            let sched = Arc::new(ContinuousScheduler::new(Arc::new(Mutex::new(
                DaemonState::default(),
            ))));
            sched.set_tick_interval_for_test(10_000); // 10ms
            sched.start().expect("spawn scheduler thread under test load");
            let t0 = Instant::now();
            sched.shutdown(); // joins the thread before returning
            assert!(
                t0.elapsed() < Duration::from_millis(200),
                "shutdown should be prompt, took {:?}",
                t0.elapsed(),
            );
        });
    }

    /// The loop parks for the whole tick, so `shutdown` must unpark it.
    #[test]
    fn shutdown_unparks_a_long_tick() {
        let _tmp = with_temp_home(|| {
            let sched = Arc::new(ContinuousScheduler::new(Arc::new(Mutex::new(
                DaemonState::default(),
            ))));
            sched.set_tick_interval_for_test(30_000_000); // 30s
            sched.start().expect("spawn scheduler thread under test load");
            std::thread::sleep(Duration::from_millis(100)); // let it park
            let t0 = Instant::now();
            sched.shutdown();
            assert!(t0.elapsed() < Duration::from_secs(2), "shutdown took {:?}", t0.elapsed());
        });
    }

    /// `start` is idempotent — a second call doesn't spawn a second thread.
    #[test]
    fn start_is_idempotent() {
        let _tmp = with_temp_home(|| {
            let sched = Arc::new(ContinuousScheduler::new(Arc::new(Mutex::new(
                DaemonState::default(),
            ))));
            sched.set_tick_interval_for_test(10_000);
            sched.start().expect("first start");
            sched.start().expect("second start is a no-op");
            sched.shutdown();
        });
    }

    // ----- (c.3b) auth-expiry + consumer-wedge pass -----

    // Transcript fixture lines — the shapes `continuous::probe` classifies
    // (mirrors of the real 2026-08-03 incident records).
    const T_USER: &str = r#"{"type":"user","message":{"role":"user","content":"go"}}"#;
    const T_ASSISTANT: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"done."}]}}"#;
    const T_TOOL_USE: &str = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}}]}}"#;
    const T_TURN_END: &str = r#"{"type":"system","subtype":"turn_duration","durationMs":10}"#;
    const T_AUTH_401: &str = r#"{"type":"assistant","error":"authentication_failed","isApiErrorMessage":true,"message":{"model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"Login expired · Please run /login"}]}}"#;
    const T_WEEKLY_LIMIT: &str = r#"{"type":"assistant","message":{"model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"You've hit your weekly limit · resets Aug 25, 3pm (UTC)"}]}}"#;

    /// Live session + transcript with the given lines; binds the transcript to
    /// the session and returns the file's real mtime (unix secs) — test `now`
    /// values are derived from it, mirroring the stall-pass test.
    fn bind_transcript(
        state: &Arc<Mutex<DaemonState>>,
        uid: &str,
        name: &str,
        lines: &[&str],
    ) -> u64 {
        insert_live_session(state, uid);
        let home = std::env::var("HOME").expect("HOME");
        let path = std::path::Path::new(&home).join(name);
        std::fs::write(&path, lines.join("\n") + "\n").expect("write transcript");
        state
            .lock()
            .unwrap()
            .sessions
            .get_mut(uid)
            .unwrap()
            .transcript_path = Some(path.to_string_lossy().into_owned());
        mtime_unix(&path).expect("mtime")
    }

    /// A Consumer task (given run mode) with a `Running` run pinned to `uid`,
    /// with run start / last fire stamped at `at`.
    fn running_consumer(
        id: &str,
        uid: &str,
        run_mode: RunMode,
        seq: u64,
        at: u64,
    ) -> ContinuousTask {
        let mut t = consumer_task(id, "q", 3600, 1);
        t.run_mode = run_mode;
        t.current_session_uid = Some(uid.into());
        t.last_fired_at = at;
        t.run_count = seq as u32;
        t.last_run = Some(RunRecord {
            seq,
            fire_token: format!("ft-{}-{}", id, seq),
            started_at: at,
            finished_at: None,
            session_uid: Some(uid.into()),
            status: RunStatus::Running,
            trigger_source: "operator".into(),
        });
        t
    }

    /// The incident shape: a persistent Consumer whose session ended its turn
    /// with the synthetic 401 record. The pass surfaces `auth_expired` ONCE
    /// per cooldown window (re-alerting after it elapses) and deliberately
    /// leaves the run Running — the blocked due-gate is what keeps future
    /// fires from claiming+acking queue items into a dead session.
    #[test]
    fn auth_wedge_pass_surfaces_auth_expiry_and_leaves_run_running() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let uid = "ts-auth-dead-0";
            let mtime = bind_transcript(
                &state,
                uid,
                "auth.jsonl",
                &[T_USER, T_AUTH_401, T_TURN_END],
            );
            // Quiet WAY past the wedge grace: proves auth wins over the close.
            let now = mtime + 10_000;
            let t = running_consumer("authdead", uid, RunMode::Persistent, 5, mtime);
            task::save(&t).expect("save");

            sched.auth_wedge_pass(&task::load_all(), now);

            let runs = std::fs::read_to_string(task::runs_log_path("authdead")).unwrap();
            assert_eq!(runs.matches("\"auth_expired\"").count(), 1, "{}", runs);
            assert!(runs.contains("Login expired"), "banner in detail: {}", runs);
            let reloaded = task::load_one("authdead").unwrap();
            assert_eq!(
                reloaded.last_run.as_ref().unwrap().status,
                RunStatus::Running,
                "auth-dead run stays Running (due-gate protects the queue)",
            );
            assert_eq!(reloaded.consecutive_wedge_closes, 0, "not a wedge close");

            // Within the cooldown (past the probe throttle): no re-alert.
            sched.auth_wedge_pass(&task::load_all(), now + TAIL_PROBE_INTERVAL_SECS + 1);
            let runs2 = std::fs::read_to_string(task::runs_log_path("authdead")).unwrap();
            assert_eq!(runs2.matches("\"auth_expired\"").count(), 1, "{}", runs2);

            // Past the cooldown: one re-alert (the condition persists).
            sched.auth_wedge_pass(&task::load_all(), now + AUTH_REALERT_SECS + 1);
            let runs3 = std::fs::read_to_string(task::runs_log_path("authdead")).unwrap();
            assert_eq!(runs3.matches("\"auth_expired\"").count(), 2, "{}", runs3);
        });
    }

    #[test]
    fn drain_keeps_account_diagnostics_but_prevents_stale_recovery() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = ContinuousScheduler::new(Arc::clone(&state));
            let uid = "drain-account-worker";
            let mtime = bind_transcript(
                &state,
                uid,
                "drain-auth.jsonl",
                &[T_USER, T_AUTH_401, T_TURN_END],
            );
            let t = fresh_running_task("drain-account", uid, 1);
            task::save(&t).unwrap();
            // Ordinary pause retains its existing diagnostic skip.
            crate::control::methods::continuous_pause(
                &state,
                &serde_json::json!({"task_id": t.task_id, "paused": true}),
            )
            .unwrap();
            sched.auth_wedge_pass(&task::load_all(), mtime + 100);
            assert!(task::load_one(&t.task_id)
                .unwrap()
                .account_blocked
                .is_none());
            crate::control::methods::continuous_drain(
                &state,
                &serde_json::json!({"task_id": t.task_id}),
            )
            .unwrap();
            sched.auth_wedge_pass(&task::load_all(), mtime + 101);
            let current = task::load_one(&t.task_id).unwrap();
            let block = current
                .account_blocked
                .as_ref()
                .expect("diagnostics continue during drain");
            // Pretend an earlier pass already proved account health. The
            // recovery helper must reload before any replay or retirement.
            let mut stale = current.clone();
            stale.paused = false;
            stale.drain = None;
            sched.recover_account_block(&stale, 1, uid, block, None, mtime + 102);
            let current = task::load_one(&t.task_id).unwrap();
            assert!(current.paused && current.drain.is_some());
            assert!(current.account_blocked.is_some());
            assert_eq!(current.last_run.unwrap().status, RunStatus::Running);
            assert!(!sched.session_is_dead(uid));
        });
    }

    #[test]
    fn a_session_mid_rotation_is_not_dead() {
        let _serial = crate::rotation::test_registry_lock();
        // #24: supervision must not respawn over a rotation (the process is
        // stopped and comes back at the same uid).
        let state = Arc::new(Mutex::new(DaemonState::default()));
        let sched = ContinuousScheduler::new(Arc::clone(&state));
        assert!(sched.session_is_dead("ts-rot-sched"), "absent = dead");
        crate::rotation::test_set_running("ts-rot-sched", true);
        assert!(!sched.session_is_dead("ts-rot-sched"));
        crate::rotation::test_set_running("ts-rot-sched", false);
        assert!(sched.session_is_dead("ts-rot-sched"));
    }

    #[test]
    fn drain_surfaces_missing_completion_without_closing_the_run() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = ContinuousScheduler::new(Arc::clone(&state));
            let uid = "drain-wedge-worker";
            let mtime = bind_transcript(
                &state,
                uid,
                "drain-wedge.jsonl",
                &[T_USER, T_ASSISTANT, T_TURN_END],
            );
            let mut snapshot = running_consumer("drain-wedge", uid, RunMode::Persistent, 5, mtime);
            snapshot.wedge_grace_secs = Some(1);
            task::save(&snapshot).unwrap();
            crate::control::methods::continuous_drain(
                &state,
                &serde_json::json!({"task_id": snapshot.task_id}),
            )
            .unwrap();
            sched.auth_wedge_pass(&[snapshot], mtime + 10_000);
            let t = task::load_one("drain-wedge").unwrap();
            assert!(t.drain.as_ref().unwrap().diagnostic.is_some());
            assert_eq!(t.last_run.as_ref().unwrap().status, RunStatus::Running);
            assert_eq!(t.consecutive_wedge_closes, 0);
            assert!(!sched.session_is_dead(uid));
            let response =
                crate::control::methods::continuous_list(&state, &serde_json::json!({})).unwrap();
            assert_eq!(response["tasks"][0]["drain_status"]["state"], "blocked");
            // Its own healthy completion still closes the run normally.
            state
                .lock()
                .unwrap()
                .sessions
                .get_mut(uid)
                .unwrap()
                .continuous_task_id = Some(t.task_id.clone());
            crate::control::methods::report_done(
                &state,
                &crate::control::protocol::Caller::session(uid),
                &serde_json::json!({}),
            )
            .unwrap();
            let t = task::load_one("drain-wedge").unwrap();
            assert_eq!(t.last_run.as_ref().unwrap().status, RunStatus::Done);
            assert!(t.drain.as_ref().unwrap().diagnostic.is_none());
            let audit = std::fs::read_to_string(task::runs_log_path(&t.task_id)).unwrap();
            let completed: serde_json::Value = audit
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .find(|line| line["event"] == "report_done")
                .unwrap();
            assert_eq!(completed["run_mode"], "persistent");
        });
    }

    /// The 2026-08-22 incident shape was NOT `authentication_failed`: Claude
    /// emitted an ordinary assistant weekly-limit banner. It must create a
    /// durable account hold immediately, block both due-fire and persistent
    /// supervision, and remain held while the end-to-end probe is limited.
    /// Once a later probe records OK (the fresh-account `/login` path), the
    /// poisoned run/session are retired automatically and scheduling reopens.
    #[test]
    fn weekly_limit_holds_until_newer_probe_ok_then_recovers() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let uid = "ts-weekly-limited-0";
            let mtime = bind_transcript(
                &state,
                uid,
                "weekly.jsonl",
                &[T_USER, T_WEEKLY_LIMIT, T_TURN_END],
            );
            let detected_at = mtime + 10;
            let mut t = running_consumer("weekly", uid, RunMode::Persistent, 12, mtime);
            t.supervise = true;
            let worktree = std::path::Path::new(&std::env::var("HOME").unwrap()).join("worktree");
            t.worktree_path = worktree.to_string_lossy().into_owned();
            let batch_dir = worktree.join(".queue");
            std::fs::create_dir_all(&batch_dir).unwrap();
            std::fs::write(
                batch_dir.join("batch-12.json"),
                r#"{
                    "queue":"q",
                    "task_id":"weekly",
                    "seq":12,
                    "items":[{
                        "id":"11111111-1111-1111-1111-111111111111",
                        "payload":{"event":"must-not-be-lost"},
                        "dedupe_key":"event-1",
                        "source":"producer",
                        "enqueued_at":"2026-08-22T00:00:00+00:00"
                    }]
                }"#,
            )
            .unwrap();
            task::save(&t).expect("save");

            let held = sched.auth_wedge_pass(&task::load_all(), detected_at);
            assert!(held.contains("weekly"), "same-tick fire must be suppressed");
            let blocked = task::load_one("weekly").unwrap();
            assert_eq!(
                blocked.last_run.as_ref().unwrap().status,
                RunStatus::Running,
                "limited run remains Running to protect the queue",
            );
            let block = blocked.account_blocked.as_ref().expect("durable hold");
            assert_eq!(block.kind, AccountBlockKind::UsageLimited);
            assert_eq!(block.detected_at, detected_at);
            assert!(run_active_blocks_fire(&blocked));
            assert!(!should_supervise(&blocked));
            let runs = std::fs::read_to_string(task::runs_log_path("weekly")).unwrap();
            assert_eq!(runs.matches("\"usage_limited\"").count(), 1, "{}", runs);

            let probe_state = crate::path::dot_cm_dir().join("claude-probe-state.json");
            std::fs::create_dir_all(probe_state.parent().unwrap()).unwrap();
            std::fs::write(
                &probe_state,
                format!(
                    r#"{{"status":"USAGE_LIMITED","checked_at":{}}}"#,
                    detected_at + 1,
                ),
            )
            .unwrap();
            sched.auth_wedge_pass(
                &task::load_all(),
                detected_at + TAIL_PROBE_INTERVAL_SECS + 1,
            );
            assert_eq!(
                task::load_one("weekly").unwrap().last_run.unwrap().status,
                RunStatus::Running,
                "a newer but still-limited probe is not recovery proof",
            );

            let recovered_at = detected_at + 2 * TAIL_PROBE_INTERVAL_SECS + 2;
            let (port, replay_request) = crate::planning_client::spawn_stub_api_for_test(
                200,
                r#"{"enqueued":true,"deduped":false,"id":"replay-1","depth":1}"#,
            );
            {
                let mut s = state.lock().unwrap();
                s.config.api_url = format!("http://127.0.0.1:{}", port);
                s.config.api_token = "replay-token".to_string();
            }
            std::fs::write(
                &probe_state,
                format!(
                    r#"{{"status":"OK","checked_at":{}}}"#,
                    recovered_at,
                ),
            )
            .unwrap();
            let held = sched.auth_wedge_pass(&task::load_all(), recovered_at);
            assert!(held.contains("weekly"), "recovery tick also suppresses due-fire");

            let recovered = task::load_one("weekly").unwrap();
            assert_eq!(recovered.last_run.as_ref().unwrap().status, RunStatus::Failed);
            assert_eq!(
                recovered.last_run.as_ref().unwrap().finished_at,
                Some(recovered_at),
            );
            assert!(recovered.account_blocked.is_none());
            assert!(!run_active_blocks_fire(&recovered));
            assert!(should_supervise(&recovered));
            assert!(
                recovered.next_fire_at >= recovered_at + ACCOUNT_RECOVERY_SETTLE_SECS,
                "old PTY gets a kill/reap settle window",
            );
            let runs = std::fs::read_to_string(task::runs_log_path("weekly")).unwrap();
            assert_eq!(runs.matches("\"account_recovered\"").count(), 1, "{}", runs);
            assert!(runs.contains("replayed 1 staged Consumer item"), "{}", runs);
            let request = replay_request.lock().unwrap();
            let (method, path) = request.method_and_path();
            assert_eq!(method, "POST");
            assert_eq!(path, "/queues/q/items");
            assert_eq!(request.auth_header().as_deref(), Some("Bearer replay-token"));
            let body: serde_json::Value = serde_json::from_str(
                request.raw.split("\r\n\r\n").nth(1).unwrap_or("{}"),
            )
            .unwrap();
            assert_eq!(body["payload"]["event"], "must-not-be-lost");
            assert_eq!(body["dedupe_key"], "event-1");
        });
    }

    /// The 3.5-day wedge shape: a Consumer run still `Running` while its live
    /// session's transcript ends in a COMPLETED healthy turn and nothing has
    /// happened past the grace. Auto-closed `Running → Failed` (due-gate
    /// unblocked), counter bumped, `"wedge_closed"` audited.
    #[test]
    fn codex_wedge_requires_delivery_evidence_and_holds_consumer_batch() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = ContinuousScheduler::new(Arc::clone(&state));
            let uid = "codex-wedge-root";
            let mtime = bind_transcript(&state, uid, "codex.jsonl", &[include_str!("../../tests/fixtures/codex-0.153.4/success.jsonl")]);
            state.lock().unwrap().sessions.get_mut(uid).unwrap().session_type = "codex".into();
            let mut t = running_consumer("codex-wedge", uid, RunMode::Persistent, 1, 1);
            t.engine = Engine::Codex;
            task::save(&t).unwrap();
            let now = mtime + state.lock().unwrap().config.scheduler.consumer_wedge_grace_secs + 1;
            sched.auth_wedge_pass(&task::load_all(), now);
            assert_eq!(task::load_one(&t.task_id).unwrap().last_run.unwrap().status, RunStatus::Running, "missing journal cannot prove an abandoned run");
            let journal = crate::path::dot_cm_dir().join("monitor-state").join(format!("{uid}.json"));
            std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
            std::fs::write(&journal, serde_json::json!({"schema_version":1,"coverage_version":1,"session_uid":uid,"revision":1,"producers":{"p":{"records":{}}}}).to_string()).unwrap();
            let tick = now + TAIL_PROBE_INTERVAL_SECS + 1;
            let cell = Arc::clone(&state.lock().unwrap().sessions[uid].agent_state);
            cell.lock().unwrap().inputs.relay = Some(crate::agent_state::RelaySnapshot {
                backend_connected: true, foreground: crate::agent_state::RelayStatus::Active,
                observed_at: tick as f64,
                last_turn: crate::agent_state::LastTurn { ended_at: Some(tick as f64 - 1.0), status: Some(crate::agent_state::TurnStatus::Completed) },
                ..Default::default()
            });
            sched.auth_wedge_pass(&task::load_all(), now + TAIL_PROBE_INTERVAL_SECS + 1);
            assert_eq!(task::load_one(&t.task_id).unwrap().last_run.unwrap().status, RunStatus::Running, "active relay overrides old rollout completion");
            let tick = tick + TAIL_PROBE_INTERVAL_SECS + 1;
            {
                let mut cell = cell.lock().unwrap();
                let relay = cell.inputs.relay.as_mut().unwrap();
                relay.foreground = crate::agent_state::RelayStatus::Idle;
                relay.observed_at = tick as f64;
            }
            sched.auth_wedge_pass(&task::load_all(), tick);
            let closed = task::load_one(&t.task_id).unwrap();
            assert_eq!(closed.last_run.as_ref().unwrap().status, RunStatus::Failed);
            assert_eq!(closed.recovery_hold.as_ref().unwrap().run_seq, 1);
            assert!(run_active_blocks_fire(&closed));
            assert!(!should_supervise(&closed));
            let response = crate::control::methods::continuous_run_now(&state, &crate::control::protocol::Caller::operator("test"), &serde_json::json!({"task_id":t.task_id})).unwrap();
            assert_eq!(response["reason"], "reconciliation_required");
            assert!(!state.lock().unwrap().sessions[uid].last_exit.operator_kill_requested(), "wedge close never interrupts the session");
        });
    }

    #[test]
    fn codex_account_errors_and_unknown_runtime_keep_run_and_batch_held() {
        let _tmp = with_temp_home(|| {
            for (name, fixture, expected) in [
                ("codex-auth", include_str!("../../tests/fixtures/codex-0.153.4/invalid_api_key.jsonl"), Some(AccountBlockKind::AuthExpired)),
                ("codex-usage", include_str!("../../tests/fixtures/codex-0.153.4/usage_limit_reached.jsonl"), Some(AccountBlockKind::UsageLimited)),
                ("codex-unknown", include_str!("../../tests/fixtures/codex-0.153.4/model_not_found.jsonl"), None),
            ] {
                let state = Arc::new(Mutex::new(DaemonState::default()));
                let sched = ContinuousScheduler::new(Arc::clone(&state));
                let mtime = bind_transcript(&state, name, &format!("{name}.jsonl"), &[fixture]);
                state.lock().unwrap().sessions.get_mut(name).unwrap().session_type = "codex".into();
                let mut t = running_consumer(name, name, RunMode::Persistent, 1, 1);
                t.engine = Engine::Codex;
                crate::continuous::drain::request(&mut t, 2);
                task::save(&t).unwrap();
                let held = sched.auth_wedge_pass(&[t.clone()], mtime + 3600);
                assert!(held.contains(name));
                let current = task::load_one(name).unwrap();
                assert_eq!(current.last_run.unwrap().status, RunStatus::Running);
                assert_eq!(current.account_blocked.map(|b| b.kind), expected);
                assert!(current.paused);
                assert!(!state.lock().unwrap().sessions[name].last_exit.operator_kill_requested());
                if expected.is_none() { assert!(current.drain.unwrap().diagnostic.unwrap().contains("unclassified")); }
            }
        });
    }

    #[test]
    fn pool_failure_durably_holds_all_schedules_without_interrupting_sessions() {
        let _tmp = with_temp_home(|| {
            for fixture in [
                include_str!("../../tests/fixtures/codex-0.153.4/pool_unavailable.jsonl"),
            ] {
            for name in ["consumer", "periodic", "on-demand"] {
                let state = Arc::new(Mutex::new(DaemonState::default()));
                let sched = ContinuousScheduler::new(Arc::clone(&state));
                let id = format!("pool-{name}");
                let mtime = bind_transcript(&state, &id, &format!("{id}.jsonl"),
                    &[fixture]);
                state.lock().unwrap().sessions.get_mut(&id).unwrap().session_type = "codex".into();
                let mut t = running_consumer(&id, &id, RunMode::Persistent, 1, 1);
                t.engine = Engine::Codex;
                if name == "periodic" { t.schedule = Schedule::Periodic { every_secs: 3600 }; }
                if name == "on-demand" { t.schedule = Schedule::OnDemand; }
                task::save(&t).unwrap();
                assert!(sched.auth_wedge_pass(&[t], mtime + 1).contains(&id));
                let current = task::load_one(&id).unwrap();
                assert_eq!(current.last_run.as_ref().unwrap().status, RunStatus::Failed);
                assert!(current.account_blocked.is_none());
                assert!(current.recovery_hold.as_ref().unwrap().detail.contains("continuation ownership"));
                assert!(run_active_blocks_fire(&current));
                assert!(!should_supervise(&current));
                let response = crate::control::methods::continuous_run_now(&state,
                    &crate::control::protocol::Caller::operator("test"), &serde_json::json!({"task_id":id})).unwrap();
                assert_eq!(response["reason"], "reconciliation_required");
                assert!(!state.lock().unwrap().sessions[&id].last_exit.operator_kill_requested());
                assert!(std::fs::read_to_string(task::runs_log_path(&id)).unwrap().contains("pool_unavailable"));
            }
            }
        });
    }

    #[test]
    fn transient_bridge_cooldown_redrives_twice_before_holding() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = ContinuousScheduler::new(Arc::clone(&state));
            let id = "pool-transient".to_string();
            let mtime = bind_transcript(&state, &id, &format!("{id}.jsonl"),
                &[include_str!("../../tests/fixtures/codex-0.153.4/bridge_cooldown.jsonl")]);
            state.lock().unwrap().sessions.get_mut(&id).unwrap().session_type = "codex".into();
            let mut t = running_consumer(&id, &id, RunMode::Persistent, 1, 1);
            t.engine = Engine::Codex;
            task::save(&t).unwrap();
            let t0 = mtime + 1;
            // First sighting: held (no refire) but NO recovery hold and the run stays Running.
            assert!(sched.auth_wedge_pass(&[t.clone()], t0).contains(&id));
            let cur = task::load_one(&id).unwrap();
            assert_eq!(cur.last_run.as_ref().unwrap().status, RunStatus::Running);
            assert!(cur.recovery_hold.is_none());
            assert!(!std::fs::read_to_string(task::runs_log_path(&id)).unwrap_or_default().contains("pool_unavailable"));
            // Inside the grace: still no hold, no re-drive yet.
            assert!(sched.auth_wedge_pass(&[t.clone()], t0 + TAIL_PROBE_INTERVAL_SECS + 1).contains(&id));
            assert!(task::load_one(&id).unwrap().recovery_hold.is_none());
            assert!(!std::fs::read_to_string(task::runs_log_path(&id)).unwrap_or_default().contains("pool_transient_redrive"));
            // Past the grace: re-drive 1 (delivery may fail in this fixture; it still counts) and
            // last_fired_at moves so the probe cutoff passes the error record.
            let t1 = t0 + TRANSIENT_POOL_RETRY_AFTER_SECS + 1;
            assert!(sched.auth_wedge_pass(&[t.clone()], t1).contains(&id));
            let cur = task::load_one(&id).unwrap();
            assert!(cur.recovery_hold.is_none());
            assert_eq!(cur.last_fired_at, t1);
            let log = std::fs::read_to_string(task::runs_log_path(&id)).unwrap();
            assert_eq!(log.matches("pool_transient_redrive").count(), 1);
            // The transcript did not advance (still the same error, now BEFORE the cutoff): the
            // probe has no evidence, so the pass holds without touching the ledger. Simulate the
            // thread failing again after the re-drive by rewinding the fire stamp so the same
            // cooldown error is once more the newest record after the cutoff.
            let mut t = task::load_one(&id).unwrap();
            t.last_fired_at = 1; // back to the fixture's fire stamp: the error record is newer again
            task::save(&t).unwrap();
            let t2 = t1 + TRANSIENT_POOL_RETRY_AFTER_SECS + 1;
            assert!(sched.auth_wedge_pass(&[t.clone()], t2).contains(&id));
            let cur = task::load_one(&id).unwrap();
            assert!(cur.recovery_hold.is_none(), "second re-drive, not yet a hold");
            assert_eq!(std::fs::read_to_string(task::runs_log_path(&id)).unwrap().matches("pool_transient_redrive").count(), 2);
            // Third failure after two re-drives: the durable hold is raised as before.
            let mut t = task::load_one(&id).unwrap();
            t.last_fired_at = 1; // back to the fixture's fire stamp: the error record is newer again
            task::save(&t).unwrap();
            let t3 = t2 + TRANSIENT_POOL_RETRY_AFTER_SECS + 1;
            assert!(sched.auth_wedge_pass(&[t], t3).contains(&id));
            let cur = task::load_one(&id).unwrap();
            assert_eq!(cur.last_run.as_ref().unwrap().status, RunStatus::Failed);
            assert!(cur.recovery_hold.as_ref().unwrap().detail.contains("continuation ownership"));
            assert!(!cur.recovery_hold.as_ref().unwrap().auto_releasable(), "a bridge-cooldown hold still needs reconcile");
            assert!(std::fs::read_to_string(task::runs_log_path(&id)).unwrap().contains("pool_unavailable"));
            assert!(!state.lock().unwrap().sessions[&id].last_exit.operator_kill_requested());
            // A healthy new run seq resets the ledger.
            assert!(sched.transient_pool.lock().unwrap().get(&id).is_none());
        });
    }

    const OVERLOADED_TURN: &str = r#"{"timestamp":"2026-09-17T15:47:16.289Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"t","last_agent_message":null,"error":{"message":"Selected model is at capacity. Please try a different model.","codex_error_info":"server_overloaded"}}}"#;

    /// A healthy Codex pool probe (same shape `migration` tests use) that
    /// started at `started` and was checked at `checked`.
    fn write_codex_probe(started: f64, checked: f64) {
        use sha2::{Digest, Sha256};
        let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
        let root = home.join(".cm");
        std::fs::create_dir_all(&root).unwrap();
        let binary = home.join("fixture-codex");
        std::fs::write(&binary, "test runtime").unwrap();
        let config = serde_json::json!({"schema_version":1,"executable":binary,"executable_hash":format!("{:x}",Sha256::digest(b"test runtime")),
            "cli_version":"0.153.4","requested_model":"gpt-5.6-sol","model_provider":"openai","configuration_id":"fixture","codex_home":home.join(".codex")});
        let mut proof = config.clone();
        proof.as_object_mut().unwrap().extend(serde_json::json!({"engine":"codex","status":"OK","started_at":started,"checked_at":checked,"observed_model":"gpt-5.6-sol"}).as_object().unwrap().clone());
        std::fs::write(root.join("codex-probe-config.json"), config.to_string()).unwrap();
        std::fs::write(root.join("codex-probe-state.json"), proof.to_string()).unwrap();
    }

    /// A Codex Consumer whose run seq 1 on live session `id` is Failed behind
    /// a recovery hold raised at `detected_at`.
    fn held_codex_task(state: &Arc<Mutex<DaemonState>>, id: &str, detected_at: u64, detail: &str, capacity: bool) -> ContinuousTask {
        insert_live_session(state, id);
        state.lock().unwrap().sessions.get_mut(id).unwrap().session_type = "codex".into();
        let mut t = running_consumer(id, id, RunMode::Persistent, 1, 1);
        t.engine = Engine::Codex;
        let run = t.last_run.as_mut().unwrap();
        run.status = RunStatus::Failed;
        run.finished_at = Some(detected_at);
        t.recovery_hold = Some(task::RecoveryHold {
            run_seq: 1,
            session_uid: id.into(),
            fire_token: run.fire_token.clone(),
            detected_at,
            detail: detail.into(),
            capacity,
        });
        task::save(&t).unwrap();
        t
    }

    #[test]
    fn capacity_hold_backoff_doubles_to_cap() {
        assert_eq!(capacity_hold_backoff(0), CAPACITY_HOLD_RELEASE_BASE_SECS);
        assert_eq!(capacity_hold_backoff(1), 2 * CAPACITY_HOLD_RELEASE_BASE_SECS);
        assert_eq!(capacity_hold_backoff(3), CAPACITY_HOLD_RELEASE_MAX_SECS);
        assert_eq!(capacity_hold_backoff(u32::MAX), CAPACITY_HOLD_RELEASE_MAX_SECS);
    }

    #[test]
    fn legacy_overloaded_hold_is_auto_releasable_and_others_are_not() {
        // Holds written before the `capacity` field existed (the 2026-09-17 shape).
        let legacy: task::RecoveryHold = serde_json::from_value(serde_json::json!({"run_seq":664,"session_uid":"u","fire_token":"f","detected_at":1,
            "detail":"Upstream reported the selected model at capacity (server_overloaded) for this turn. Transient: the scheduler re-drives the thread; a persisting refusal becomes a recovery hold."})).unwrap();
        assert!(!legacy.capacity);
        assert!(legacy.auto_releasable());
        let ownership: task::RecoveryHold = serde_json::from_value(serde_json::json!({"run_seq":1,"session_uid":"u","fire_token":"f","detected_at":1,
            "detail":"Codex pool cannot serve this request. Check pool capacity and continuation ownership; work reconciliation is required before recovery."})).unwrap();
        assert!(!ownership.auto_releasable());
    }

    #[test]
    fn exhausted_overloaded_redrives_raise_a_capacity_hold() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = ContinuousScheduler::new(Arc::clone(&state));
            let id = "overloaded".to_string();
            let mtime = bind_transcript(&state, &id, &format!("{id}.jsonl"), &[OVERLOADED_TURN]);
            state.lock().unwrap().sessions.get_mut(&id).unwrap().session_type = "codex".into();
            let mut t = running_consumer(&id, &id, RunMode::Persistent, 1, 1);
            t.engine = Engine::Codex;
            task::save(&t).unwrap();
            // Both re-drives already spent for this seq.
            sched.transient_pool.lock().unwrap().insert(id.clone(), (1, mtime, mtime, TRANSIENT_POOL_MAX_RETRIES));
            assert!(sched.auth_wedge_pass(&[t], mtime + 1).contains(&id));
            let hold = task::load_one(&id).unwrap().recovery_hold.unwrap();
            assert!(hold.capacity);
            assert!(hold.auto_releasable());
        });
    }

    #[test]
    fn capacity_hold_resumes_same_run_after_backoff_and_healthy_probe() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = ContinuousScheduler::new(Arc::clone(&state));
            let id = "cap-hold";
            let detected = 1_000;
            held_codex_task(&state, id, detected, "Upstream reported the selected model at capacity (server_overloaded) for this turn.", true);
            // Before the backoff: still held, run_now still refused.
            let early = detected + CAPACITY_HOLD_RELEASE_BASE_SECS - 1;
            assert!(sched.auth_wedge_pass(&task::load_all(), early).contains(id));
            assert!(task::load_one(id).unwrap().recovery_hold.is_some());
            // Past the backoff but no post-hold probe proof: still held.
            let due = detected + CAPACITY_HOLD_RELEASE_BASE_SECS + 1;
            sched.auth_wedge_pass(&task::load_all(), due);
            assert!(task::load_one(id).unwrap().recovery_hold.is_some(), "no probe, no release");
            // A probe that started BEFORE the hold proves nothing.
            write_codex_probe(detected as f64 - 10.0, detected as f64 - 5.0);
            let later = due + HOLD_RELEASE_CHECK_INTERVAL_SECS;
            sched.auth_wedge_pass(&task::load_all(), later);
            assert!(task::load_one(id).unwrap().recovery_hold.is_some(), "stale probe, no release");
            // Healthy post-hold probe: the SAME run is reopened on the same thread.
            let now = later + HOLD_RELEASE_CHECK_INTERVAL_SECS;
            write_codex_probe(now as f64 - 20.0, now as f64 - 5.0);
            assert!(sched.auth_wedge_pass(&task::load_all(), now).contains(id), "the release tick itself admits nothing");
            let cur = task::load_one(id).unwrap();
            assert!(cur.recovery_hold.is_none());
            let run = cur.last_run.as_ref().unwrap();
            assert_eq!((run.seq, run.status, run.finished_at), (1, RunStatus::Running, None));
            assert_eq!(run.session_uid.as_deref(), Some(id));
            assert_eq!(cur.current_session_uid.as_deref(), Some(id), "thread kept");
            assert_eq!(cur.capacity_hold_releases, 1);
            assert_eq!(cur.last_fired_at, now, "tail probe judges only the resumed turn");
            assert!(run_active_blocks_fire(&cur), "a Consumer's reopened run still gates new claims");
            assert!(std::fs::read_to_string(task::runs_log_path(id)).unwrap().contains("\"capacity_hold_released\""));
            assert!(!state.lock().unwrap().sessions[id].last_exit.operator_kill_requested());
            // A second hold on the same task waits twice as long.
            assert_eq!(capacity_hold_backoff(cur.capacity_hold_releases), 2 * CAPACITY_HOLD_RELEASE_BASE_SECS);
        });
    }

    #[test]
    fn capacity_release_reopens_periodic_without_stacking_an_overdue_fire() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = ContinuousScheduler::new(Arc::clone(&state));
            let id = "cap-periodic";
            let detected = 1_000;
            let mut t = held_codex_task(&state, id, detected, "(server_overloaded)", true);
            t.schedule = Schedule::Periodic { every_secs: 21_600 };
            t.next_fire_at = detected + 60; // long overdue by release time
            task::save(&t).unwrap();
            let now = detected + CAPACITY_HOLD_RELEASE_BASE_SECS + 1;
            write_codex_probe(now as f64 - 20.0, now as f64 - 5.0);
            sched.auth_wedge_pass(&task::load_all(), now);
            let cur = task::load_one(id).unwrap();
            assert!(cur.recovery_hold.is_none());
            assert_eq!(cur.next_fire_at, now + 21_600);
        });
    }

    #[test]
    fn non_capacity_or_dead_thread_holds_stay_held_and_page_when_stale() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = ContinuousScheduler::new(Arc::clone(&state));
            let detected = 1_000;
            held_codex_task(&state, "ownership", detected,
                "Codex pool cannot serve this request. Check pool capacity and continuation ownership; work reconciliation is required before recovery.", false);
            held_codex_task(&state, "dead-thread", detected, "(server_overloaded)", true);
            state.lock().unwrap().sessions.remove("dead-thread");
            let now = detected + STALE_HOLD_ALERT_SECS + 1;
            write_codex_probe(now as f64 - 20.0, now as f64 - 5.0);
            sched.auth_wedge_pass(&task::load_all(), now);
            for id in ["ownership", "dead-thread"] {
                let cur = task::load_one(id).unwrap();
                assert!(cur.recovery_hold.is_some(), "{id} needs reconcile");
                assert_eq!(cur.last_run.unwrap().status, RunStatus::Failed);
                // Stale hold paged once, latched until the re-alert window.
                assert_eq!(sched.hold_alerts.lock().unwrap().get(id), Some(&(detected, now)));
            }
            sched.auth_wedge_pass(&task::load_all(), now + 60);
            assert_eq!(sched.hold_alerts.lock().unwrap().get("ownership"), Some(&(detected, now)), "no re-page inside the window");
            sched.auth_wedge_pass(&task::load_all(), now + STALE_HOLD_REALERT_SECS);
            assert_eq!(sched.hold_alerts.lock().unwrap().get("ownership"), Some(&(detected, now + STALE_HOLD_REALERT_SECS)));
        });
    }

    #[test]
    fn capacity_hold_is_not_released_under_operator_recovery_or_pause() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = ContinuousScheduler::new(Arc::clone(&state));
            let detected = 1_000;
            let mut t = held_codex_task(&state, "drained", detected, "(server_overloaded)", true);
            crate::continuous::drain::request(&mut t, 2);
            task::save(&t).unwrap();
            let now = detected + CAPACITY_HOLD_RELEASE_BASE_SECS + 1;
            write_codex_probe(now as f64 - 20.0, now as f64 - 5.0);
            sched.auth_wedge_pass(&task::load_all(), now);
            assert!(task::load_one("drained").unwrap().recovery_hold.is_some());
        });
    }

    #[test]
    fn auth_wedge_pass_closes_wedged_consumer_run() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let grace = {
                let s = state.lock().unwrap();
                s.config.scheduler.consumer_wedge_grace_secs
            };
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let uid = "ts-wedged-0";
            let mtime = bind_transcript(
                &state,
                uid,
                "wedge.jsonl",
                &[T_USER, T_ASSISTANT, T_TURN_END],
            );
            let now = mtime + grace + 1;
            let t = running_consumer("wedged", uid, RunMode::Persistent, 7, mtime);
            task::save(&t).expect("save");

            sched.auth_wedge_pass(&task::load_all(), now);

            let reloaded = task::load_one("wedged").unwrap();
            let lr = reloaded.last_run.as_ref().unwrap();
            assert_eq!(lr.status, RunStatus::Failed, "wedged run auto-closed");
            assert_eq!(lr.finished_at, Some(now));
            assert_eq!(reloaded.consecutive_wedge_closes, 1);
            let runs = std::fs::read_to_string(task::runs_log_path("wedged")).unwrap();
            assert_eq!(runs.matches("\"wedge_closed\"").count(), 1, "{}", runs);
            // The due-gate is unblocked again.
            assert!(!run_active_blocks_fire(&reloaded), "consumer can refire");
        });
    }

    /// (a) THE WEDGE INTERACTION: the run-active due-skip must not refresh the
    /// wedge closer's quiet clock. `quiet_since` is
    /// `mtime.max(run.started_at).max(last_fired_at)`, and a wedged Consumer
    /// with a non-empty queue re-qualifies as due every
    /// [`CONSUMER_REFIRE_SPACING_SECS`] — so while `advance_after_fire` stamped
    /// `last_fired_at` on `SkipActive`, the quiet window was reset every 60 s
    /// and the grace could NEVER elapse. The closer was structurally unable to
    /// fire for exactly the wedge shape it exists to catch (2026-08-03: 3.5 d
    /// invisible).
    #[test]
    fn skip_active_no_longer_defeats_the_wedge_closer() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let grace = {
                let s = state.lock().unwrap();
                s.config.scheduler.consumer_wedge_grace_secs
            };
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let uid = "ts-wedged-skip";
            let mtime = bind_transcript(
                &state,
                uid,
                "wedge-skip.jsonl",
                &[T_USER, T_ASSISTANT, T_TURN_END],
            );
            let now = mtime + grace + 1;
            task::save(&running_consumer("wedge-skip", uid, RunMode::Persistent, 4, mtime))
                .expect("save");

            // The due loop has been skipping this task once a minute the whole
            // time the run has been wedged — including right now.
            sched.advance_after_fire("wedge-skip", FireOutcome::SkipActive, now);
            sched.auth_wedge_pass(&task::load_all(), now);

            let reloaded = task::load_one("wedge-skip").unwrap();
            assert_eq!(
                reloaded.last_run.as_ref().unwrap().status,
                RunStatus::Failed,
                "the skip must not hold the quiet clock open",
            );
            assert!(!run_active_blocks_fire(&reloaded), "consumer can refire");
        });
    }

    /// F2: the closer covers EVERY schedule. The exact restart-orphan /
    /// forgot-report_done shape that had no closer for six of nine live
    /// orchestrators: a PERIODIC persistent run left `Running` while its live
    /// session's transcript ends in a completed turn, quiet past the grace —
    /// auto-closed with the same `wedge_closed` attribution consumers get.
    #[test]
    fn auth_wedge_pass_closes_wedged_periodic_run() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let grace = {
                let s = state.lock().unwrap();
                s.config.scheduler.consumer_wedge_grace_secs
            };
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let uid = "ts-per-wedged-0";
            let mtime = bind_transcript(
                &state,
                uid,
                "perwedge.jsonl",
                &[T_USER, T_ASSISTANT, T_TURN_END],
            );
            let now = mtime + grace + 1;
            let mut t = periodic_task("perwedged", 3600, 0);
            t.run_mode = RunMode::Persistent;
            t.current_session_uid = Some(uid.into());
            t.last_fired_at = mtime;
            t.last_run = Some(RunRecord {
                seq: 9,
                fire_token: "ft-pw".into(),
                started_at: mtime,
                finished_at: None,
                session_uid: Some(uid.into()),
                status: RunStatus::Running,
                trigger_source: "continuous-scheduler".into(),
            });
            task::save(&t).expect("save");

            sched.auth_wedge_pass(&task::load_all(), now);

            let reloaded = task::load_one("perwedged").unwrap();
            let lr = reloaded.last_run.as_ref().unwrap();
            assert_eq!(lr.status, RunStatus::Failed, "periodic wedge auto-closed");
            assert_eq!(lr.finished_at, Some(now));
            assert_eq!(reloaded.consecutive_wedge_closes, 1);
            let runs = std::fs::read_to_string(task::runs_log_path("perwedged")).unwrap();
            assert_eq!(runs.matches("\"wedge_closed\"").count(), 1, "{}", runs);
        });
    }

    /// F2: the per-task `wedge_grace_secs` budget overrides the fleet grace in
    /// both directions — a shorter budget closes earlier than the fleet
    /// default would, a longer one holds a slow task open past it.
    #[test]
    fn auth_wedge_pass_honors_per_task_grace() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let fleet_grace = {
                let s = state.lock().unwrap();
                s.config.scheduler.consumer_wedge_grace_secs
            };
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));

            // (a) Short per-task budget: closed WELL before the fleet grace.
            let m1 = bind_transcript(
                &state,
                "ts-g-short",
                "gshort.jsonl",
                &[T_USER, T_ASSISTANT, T_TURN_END],
            );
            let mut short = running_consumer("gshort", "ts-g-short", RunMode::Persistent, 1, m1);
            short.wedge_grace_secs = Some(120);
            task::save(&short).unwrap();

            // (b) Long per-task budget: NOT closed even past the fleet grace.
            let m2 = bind_transcript(
                &state,
                "ts-g-long",
                "glong.jsonl",
                &[T_USER, T_ASSISTANT, T_TURN_END],
            );
            let mut long = running_consumer("glong", "ts-g-long", RunMode::Persistent, 1, m2);
            long.wedge_grace_secs = Some(fleet_grace * 10);
            task::save(&long).unwrap();

            let now = m1.max(m2) + fleet_grace + 1; // past fleet grace, under 10x
            sched.auth_wedge_pass(&task::load_all(), now);

            assert_eq!(
                task::load_one("gshort").unwrap().last_run.unwrap().status,
                RunStatus::Failed,
                "short per-task grace closes",
            );
            assert_eq!(
                task::load_one("glong").unwrap().last_run.unwrap().status,
                RunStatus::Running,
                "long per-task grace holds",
            );
        });
    }

    /// Within the grace, mid-turn tails (long tool call), and per-task
    /// opted-out (`wedge_grace_secs = 0`) tasks are never closed.
    #[test]
    fn auth_wedge_pass_skips_healthy_and_non_consumer_shapes() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let grace = {
                let s = state.lock().unwrap();
                s.config.scheduler.consumer_wedge_grace_secs
            };
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));

            // (a) turn-complete but WITHIN the grace.
            let m1 = bind_transcript(
                &state,
                "ts-w-recent",
                "recent.jsonl",
                &[T_USER, T_ASSISTANT, T_TURN_END],
            );
            task::save(&running_consumer("recent", "ts-w-recent", RunMode::Persistent, 1, m1))
                .unwrap();
            // (b) MID-TURN (trailing tool_use) long past the grace.
            let m2 = bind_transcript(
                &state,
                "ts-w-midturn",
                "midturn.jsonl",
                &[T_USER, T_TOOL_USE],
            );
            task::save(&running_consumer(
                "midturn",
                "ts-w-midturn",
                RunMode::Fresh,
                1,
                m2,
            ))
            .unwrap();
            // (c) Per-task OPT-OUT (`wedge_grace_secs = 0`), turn-complete +
            // stale — the closer now covers every schedule (F2), so the
            // never-close guarantee moves to the explicit per-task opt-out.
            let m3 = bind_transcript(
                &state,
                "ts-w-periodic",
                "periodic.jsonl",
                &[T_USER, T_ASSISTANT, T_TURN_END],
            );
            let mut periodic = periodic_task("periodic", 3600, 0);
            periodic.run_mode = RunMode::Persistent;
            periodic.current_session_uid = Some("ts-w-periodic".into());
            periodic.last_fired_at = m3;
            periodic.wedge_grace_secs = Some(0);
            periodic.last_run = Some(RunRecord {
                seq: 1,
                fire_token: "ft-p".into(),
                started_at: m3,
                finished_at: None,
                session_uid: Some("ts-w-periodic".into()),
                status: RunStatus::Running,
                trigger_source: "operator".into(),
            });
            task::save(&periodic).unwrap();

            // One pass, stale for everyone by mtime — but (a)'s quiet window
            // is refreshed via last_fired_at (a fire just delivered, its
            // paste not yet in the transcript), exercising the grace guard.
            let now = m1.max(m2).max(m3) + grace + 1;
            let _ = task::modify("recent", |t| t.last_fired_at = now - 10);
            sched.auth_wedge_pass(&task::load_all(), now);

            for id in ["recent", "midturn", "periodic"] {
                let t = task::load_one(id).unwrap();
                assert_eq!(
                    t.last_run.as_ref().unwrap().status,
                    RunStatus::Running,
                    "{} must not be closed",
                    id,
                );
                assert_eq!(t.consecutive_wedge_closes, 0, "{}", id);
                let runs = std::fs::read_to_string(task::runs_log_path(id)).unwrap_or_default();
                assert!(
                    !runs.contains("wedge_closed"),
                    "{} must not wedge-close: {}",
                    id,
                    runs,
                );
            }
        });
    }

    /// At the close limit the pass escalates ONCE per run (audit + alert),
    /// leaving the run Running so a chronically-wedging consumer stops
    /// burning queue items via close→refire churn.
    #[test]
    fn auth_wedge_pass_escalates_at_close_limit() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let (grace, limit) = {
                let s = state.lock().unwrap();
                (
                    s.config.scheduler.consumer_wedge_grace_secs,
                    s.config.scheduler.wedge_close_limit,
                )
            };
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let uid = "ts-chronic-0";
            let mtime = bind_transcript(
                &state,
                uid,
                "chronic.jsonl",
                &[T_USER, T_ASSISTANT, T_TURN_END],
            );
            let now = mtime + grace + 1;
            let mut t = running_consumer("chronic", uid, RunMode::Persistent, 9, mtime);
            t.consecutive_wedge_closes = limit; // streak already exhausted
            task::save(&t).expect("save");

            sched.auth_wedge_pass(&task::load_all(), now);

            let reloaded = task::load_one("chronic").unwrap();
            assert_eq!(
                reloaded.last_run.as_ref().unwrap().status,
                RunStatus::Running,
                "escalated run is deliberately left Running",
            );
            let runs = std::fs::read_to_string(task::runs_log_path("chronic")).unwrap();
            assert_eq!(runs.matches("\"wedge_escalated\"").count(), 1, "{}", runs);

            // Idempotent for the same run seq.
            sched.auth_wedge_pass(&task::load_all(), now + TAIL_PROBE_INTERVAL_SECS + 1);
            let runs2 = std::fs::read_to_string(task::runs_log_path("chronic")).unwrap();
            assert_eq!(runs2.matches("\"wedge_escalated\"").count(), 1, "{}", runs2);
        });
    }

    // ----- (c.3c) credentials preflight -----

    /// Exists-but-broken credentials alert once per episode (cooldown), gated
    /// on having an enabled claude continuous task; a healthy file (or a
    /// missing one) never alerts and re-arms the latch.
    #[test]
    fn credentials_preflight_alerts_once_per_bad_episode() {
        let _tmp = with_temp_home(|| {
            let state = Arc::new(Mutex::new(DaemonState::default()));
            let sched = Arc::new(ContinuousScheduler::new(Arc::clone(&state)));
            let home = std::env::var("HOME").unwrap();
            let dir = std::path::Path::new(&home).join(".claude");
            std::fs::create_dir_all(&dir).unwrap();
            let creds = dir.join(".credentials.json");
            let tasks = vec![periodic_task("ct", 60, 0)]; // enabled claude task
            let mut now = 100_000u64;

            // Missing file: healthy.
            assert!(!sched.credentials_preflight(&tasks, now));

            // Truncated file: one alert...
            now += CREDS_CHECK_INTERVAL_SECS + 1;
            std::fs::write(&creds, r#"{"claudeAiOauth":{"accessToken":"sk-an"#).unwrap();
            assert!(sched.credentials_preflight(&tasks, now));
            // ...throttled within the check interval...
            assert!(!sched.credentials_preflight(&tasks, now + 1));
            // ...and cooldown-latched past it.
            now += CREDS_CHECK_INTERVAL_SECS + 1;
            assert!(!sched.credentials_preflight(&tasks, now));

            // Healthy again: no alert, latch re-armed.
            now += CREDS_CHECK_INTERVAL_SECS + 1;
            std::fs::write(&creds, r#"{"claudeAiOauth":{"accessToken":"sk-ant-ok"}}"#)
                .unwrap();
            assert!(!sched.credentials_preflight(&tasks, now));

            // Broken AGAIN (new episode): immediate re-alert, no 6h wait.
            now += CREDS_CHECK_INTERVAL_SECS + 1;
            std::fs::write(&creds, b"").unwrap();
            assert!(sched.credentials_preflight(&tasks, now));

            // No claude tasks → never alerts even with a broken file.
            now += CREDS_CHECK_INTERVAL_SECS + 1;
            assert!(!sched.credentials_preflight(&[], now));
        });
    }
}
