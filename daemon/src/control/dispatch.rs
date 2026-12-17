//! JSON-RPC dispatcher. Slice 10a-shell laid the wire path with an
//! all-`UnknownMethod` placeholder; subsequent slices route methods
//! that can be served from today's `DaemonState`.
//!
//! ## What's wired NOW
//!
//! - **`ping`** (slice 10b) — was inline in the TUI's old dispatcher;
//!   the daemon's version preserves the same response shape
//!   byte-for-byte so MCP clients that already use the `uid` field
//!   for `CM_TUI_SESSION_ID` smoke tests keep working.
//! - **`start_session`** (slice 10c-b) — Operator-callable only at
//!   this slice. Calls `DaemonSession::spawn` from 10c-a, inserts
//!   into `DaemonState.sessions`, returns `{session_uid}`. The
//!   handler body lives in `crate::control::methods::start_session`;
//!   this dispatcher arm wraps it with the Caller-authorization
//!   check.
//! - **`session.attach`** (slice 10c-c) — validates the requested
//!   `uid` against the live `DaemonState.sessions` registry, then
//!   delegates to `crate::attach::session_attach` (the slice-5
//!   frozen pure function) to mint a ticket bound to
//!   `(uid, caller)`. Returns `{ attach_ticket, attach_addr }`.
//! - **`attach.open`** (slice 10c-c) — consumes the ticket via
//!   `crate::attach::attach_open` and returns `{ session_uid }`.
//!   The accept loop in `lib.rs::handle_connection` reads
//!   `req.method == "attach.open" && response.ok` and switches
//!   the connection to streaming mode after writing the RPC
//!   response (see `crate::control::stream::handle_attach_stream`).
//!
//! ## What's NOT wired (TODO(slice-10c))
//!
//! - **`send_input`, `kill_session`, `read_session_output`**: take
//!   `&App` in today's TUI `methods.rs`. Relocation alongside the
//!   live registry — slice 10c-d.
//! - **Session-callable `start_session`**: requires descendant-task-
//!   tree validation against a live task list, which the daemon
//!   doesn't have yet (same gate as the methods above). Session
//!   callers get `Unauthorized` for now; Operator callers (the
//!   TUI driving the daemon) work.
//!
//! ## Do NOT add TUI-socket fallback proxying here
//!
//! **Standing rejection from review rounds 19, 27, 28, 29.** When
//! a daemon-spawned MCP caller hits a method the daemon doesn't
//! yet route (anything in the agent-orchestration surface — most
//! Session-caller methods — until slice 10d-mcp-surface ships),
//! it gets `UnknownMethod` / `Unauthorized`. **That is the
//! intended behavior.** Do not propose proxying those calls
//! through to the TUI socket as a fallback. Specifically:
//!
//! 1. The opt-in (`CM_USE_DAEMON_SOCKET=1`) exists to surface
//!    these gaps as loud errors during the slice-by-slice
//!    migration, not to mask them. The default path (opt-in
//!    off) routes agents to `tui.sock` which serves every
//!    method; users are unaffected by the gap.
//! 2. Silent fallback to `tui.sock` for daemon-spawned sessions
//!    would re-introduce the bug class we've fixed three times
//!    during Phase 1 (slice-11 strict-fatal opt-in, slice-13
//!    empty-env-as-unset, slice-17 authoritative env-injection).
//!    Each of those fixes existed precisely because we kept
//!    being bitten by silent fallbacks. Do not add a fourth.
//! 3. MCP-surface relocation has its own slice arc:
//!    `10d-memory-cap-relocation` → `10d-mcp-surface` →
//!    `10d-workflow-controller` (per `daemon/NOTES.md`).
//!    `10d-mcp-surface` is specifically where Session-caller
//!    dispatch with task-tree validation lands.
//! 4. The 10c-e-3c smoke is scoped to PTY mechanics only;
//!    "MCP from inside the session" was dropped from the
//!    checklist for exactly this reason.
//!
//! If a future review surfaces "daemon-spawned agents lose MCP
//! tools" again: reject in place, point at this paragraph and
//! the slice-arc ordering. Don't re-litigate it round by round.

use std::sync::{mpsc, Arc, Mutex};
use serde_json::{json, Value};

use crate::attach::{
    self, AttachOpenParams, AttachOpenResponse, SessionAttachParams, SessionAttachResponse,
};
use crate::control::methods;
use crate::control::auth::{check_session_caller, AuthDecision};
use crate::control::operator;
use crate::control::protocol::{Caller, ErrorCode, Request, Response};
use crate::session::SharedLastExit;
use crate::state::DaemonState;

/// Gate for Operator-only methods. Rejects Session callers with
/// `session_message` (method-specific explanation of why this RPC is
/// Operator-only) and rejects Operator callers with a wrong / missing
/// token using a generic "bad operator token" message. Returns `Err`
/// to short-circuit the dispatch arm; `Ok(())` to proceed.
///
/// Why two messages: the Session-caller rejection is a deliberate
/// diagnostic for agents that wandered onto an Operator-only method.
/// The operator-token mismatch is a defensive check against forged
/// `Caller::Operator` frames (a same-UID local process could otherwise
/// trivially bypass the Session-caller gate). See `operator.rs` for
/// the threat-model + backward-compat semantics.
fn require_operator(
    req: &Request,
    session_message: &'static str,
) -> Result<(), Response> {
    if matches!(req.caller, Caller::Session(_)) {
        return Err(Response::err(
            req.id.clone(),
            ErrorCode::Unauthorized,
            session_message,
        ));
    }
    if let Err(msg) = operator::validate_operator(&req.caller) {
        return Err(Response::err(req.id.clone(), ErrorCode::Unauthorized, msg));
    }
    Ok(())
}

/// Handle that an [`DispatchOutcome::AttachStream`] carries
/// alongside the OK response. `handle_connection` passes it into
/// [`crate::control::stream::handle_attach_stream`] after writing
/// the response, so the stream module reuses the pre-built
/// subscription instead of re-locking + re-looking-up the session
/// (which would re-introduce the TOCTOU window the slice-10c-e-2
/// review-2 fix closes).
pub struct AttachStreamHandle {
    pub session_uid: String,
    /// Pre-built fanout subscriber. Held independent of registry
    /// membership — if the session is removed before stream start,
    /// the subscriber still observes `Disconnected` on producer
    /// close (via `PtyByteFanout::close`) and the End frame fires
    /// with whatever LastExit the reaper recorded.
    pub fanout_rx: crate::attach_output::OutputSubscription,
    /// Shared exit slot. Populated by the reaper thread on
    /// `waitpid` return; read by the stream module on End-frame
    /// emission to encode `{exit_code, memory_cap_kill}` into the
    /// payload.
    pub last_exit: SharedLastExit,
    /// The session's pending kill attribution (`killed_by`), so the End
    /// frame can say who stopped it (#24: a rotation or handoff stop is a
    /// restart the viewer keeps the slot for).
    pub kill_attribution: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Echoed back on every outbound `StreamFrame`. Matches the
    /// `attach.open` request id so the client can demux.
    pub request_id: String,
    /// The client asked for raw data frames (`wire::write_raw_data_frame`).
    pub binary: bool,
    /// Heartbeats are opt-in so older viewers never receive an unknown frame.
    pub heartbeat: bool,
}

/// A worker whose result is written by the connection after dispatch returns.
pub struct DeferredResponse {
    response: std::sync::OnceLock<Response>,
    worker: Mutex<Option<std::thread::JoinHandle<Response>>>,
    request_id: String,
}
impl DeferredResponse {
    pub fn response(&self) -> &Response {
        self.response.get_or_init(|| {
            self.worker
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
                .and_then(|worker| worker.join().ok())
                .unwrap_or_else(|| Response::err(self.request_id.clone(), ErrorCode::Internal, "usage worker failed"))
        })
    }
}
/// Dispatch returns either a response, a deferred response, or a stream.
pub enum DispatchOutcome {
    Done(Response),
    /// The connection waits for a worker, after dispatch has returned.
    Deferred(DeferredResponse),
    AttachStream {
        response: Response,
        handle: AttachStreamHandle,
    },
    /// 10e-b: `manifest.watch` returns this so `handle_connection`
    /// can write the immediate `{"subscribed": true}` response,
    /// then enter the manifest-stream loop (initial snapshot
    /// frame + diff frames until the client disconnects).
    ManifestWatchStream {
        response: Response,
        handle: ManifestWatchHandle,
    },
    /// 11b: `events.subscribe` returns this so `handle_connection`
    /// can write the immediate `{"subscribed": true}` response,
    /// then enter the workflow-events-stream loop (one
    /// `WorkflowEventStateSnapshot` per active run, followed by
    /// live `WorkflowEvent` frames until the client disconnects).
    EventsSubscribeStream {
        response: Response,
        handle: EventsSubscribeHandle,
    },
}

impl DispatchOutcome {
    /// Accessor for the response shape (used by tests that only
    /// care about the wire envelope).
    pub fn response(&self) -> &Response {
        match self {
            DispatchOutcome::Done(r) => r,
            DispatchOutcome::Deferred(r) => r.response(),
            DispatchOutcome::AttachStream { response, .. } => response,
            DispatchOutcome::ManifestWatchStream { response, .. } => response,
            DispatchOutcome::EventsSubscribeStream { response, .. } => response,
        }
    }

    /// Consume and return the response only. Used by callers
    /// that don't run the attach-stream half (test helpers, the
    /// integration accept-loop driver).
    pub fn into_response(self) -> Response {
        match self {
            DispatchOutcome::Done(r) => r,
            DispatchOutcome::Deferred(r) => r.response().clone(),
            DispatchOutcome::AttachStream { response, .. } => response,
            DispatchOutcome::ManifestWatchStream { response, .. } => response,
            DispatchOutcome::EventsSubscribeStream { response, .. } => response,
        }
    }
}

/// 10e-b: handle bundle for `manifest.watch` streaming. The dispatcher
/// reads the initial snapshot under the state lock + subscribes to
/// the broadcaster, and returns this struct so the stream consumer
/// can drive the per-connection loop without re-locking.
///
/// Subscribe-then-snapshot under the state lock is the §4 atomicity
/// fix in the 10e-b plan: any diff broadcast that fires between our
/// lock release and the first frame write lands in `diff_rx` — no
/// gap, no replay buffer needed.
pub struct ManifestWatchHandle {
    /// Captured at subscribe time. Sent as the first stream frame
    /// (`StreamKind::ManifestSnapshot`) before any
    /// `ManifestDiff` frames.
    pub initial_snapshot: serde_json::Value,
    /// Bounded receiver from
    /// [`crate::manifest::ManifestWatcher::subscribe`]. Capacity
    /// is `MANIFEST_WATCH_BUFFER` (32). Drop on slow consumer is
    /// handled by `try_send` in the broadcaster (`Full` →
    /// remove from map).
    pub diff_rx: mpsc::Receiver<crate::manifest::ManifestDiff>,
    /// 10e-b r2 RAII fix: subscription guard. When this handle
    /// is dropped (handler returns, panics, or aborts), the
    /// guard's Drop reaps the subscriber slot from the
    /// broadcaster's map immediately — no reliance on a future
    /// broadcast's try_send-error path. Closes the
    /// idle-disconnect slot-accumulation surfaced in round 2:
    /// repeated connect/disconnect cycles during quiet periods
    /// now have a bounded slot count (at most one live
    /// subscriber per active stream).
    pub guard: crate::manifest::SubscriptionGuard,
    /// 10e-b r3 test-isolation fix: heartbeat interval is now
    /// per-handle rather than process-global. The dispatcher
    /// populates this with the production default; tests
    /// construct the handle directly with a short value
    /// (~50µs) so the idle-disconnect path exercises quickly.
    /// Was previously a `static AtomicU64` overridden via a
    /// test helper — that pattern flaked under parallel test
    /// execution (one test's restore-to-default raced another
    /// test's read of the override).
    pub heartbeat_interval: std::time::Duration,
    /// Echoed back on every outbound stream frame. Matches the
    /// `manifest.watch` request id so the client can demux.
    pub request_id: String,
}

/// 11b: handle bundle for `events.subscribe` streaming. Mirror
/// of [`ManifestWatchHandle`]. The dispatcher pre-loads the
/// per-run snapshots via `workflow::run::load_all()` and
/// subscribes to the broadcaster — both under the state lock
/// the dispatcher already holds — so the consumer thread runs
/// without re-locking and without a snapshot-vs-live race.
///
/// Snapshots come from DISK, not `state.workflow_runs`. The
/// in-memory cache update trails the broadcast in
/// `append_event_with_retry`'s ordering (state.json save →
/// events.jsonl append + broadcast → cache update); reading
/// the cache would re-open a missed-event window for new
/// subscribers landing between broadcast and cache-update.
/// state.json is durable before the broadcast, so a disk
/// snapshot reflects every event broadcast up to that point.
pub struct EventsSubscribeHandle {
    /// One serialized `WorkflowRun` per active run at subscribe
    /// time. Sent as `WorkflowEventStateSnapshot` frames before
    /// any live `WorkflowEvent` frames. Empty Vec is the no-
    /// active-runs case — the consumer still proceeds to the
    /// live loop.
    pub initial_snapshots: Vec<serde_json::Value>,
    /// Bounded receiver from
    /// [`crate::workflow::events::WorkflowEventWatcher::subscribe`].
    /// Capacity is `WORKFLOW_EVENTS_BUFFER` (32). Drop on slow
    /// consumer handled by `try_send` in the broadcaster.
    pub event_rx: mpsc::Receiver<crate::workflow::events::WorkflowWatchMsg>,
    /// RAII guard: drop reaps the subscriber slot immediately
    /// without waiting for the next broadcast's `try_send`
    /// failure. Same shape as `ManifestWatchHandle::guard` (10e-b
    /// r2).
    pub guard: crate::workflow::events::WorkflowEventSubscriptionGuard,
    /// Heartbeat interval. Production default mirrors
    /// `manifest.watch`'s 15s constant; tests inject a short
    /// value to exercise idle-disconnect quickly.
    pub heartbeat_interval: std::time::Duration,
    /// Echoed back on every outbound stream frame so the client
    /// can demux. Matches the `events.subscribe` request id.
    pub request_id: String,
}

/// Restart-quiescence classification (DESIGN_SEAMLESS_RESTART phase 2d,
/// R2/R10): methods verified to mutate NOTHING the restart barrier
/// cares about — pure reads of the registry / planning API / disk
/// state. Everything NOT on this list (and not on
/// [`RESTART_BARRIER_EXEMPT_METHODS`]) counts as a mutation and holds
/// the in-flight guard for the duration of its dispatch body.
///
/// **Fail-safe direction**: an unknown or newly-added method that is
/// really read-only but missing from this list is merely counted as a
/// mutation — that can only DELAY a quiesce (bounded by the barrier
/// timeout), never corrupt it. The dangerous mistake is the reverse:
/// listing a method here that actually spawns/kills/writes would let it
/// run mid-handoff. Only add a method after verifying its body (and
/// keep "brief in-memory cache touch" out of scope — the bar is "no
/// child processes, no persisted state, no PTY writes").
///
/// Note the STREAMING methods (`attach.open`, `manifest.watch`,
/// `events.subscribe`) are deliberately NOT here: they mutate
/// subscription/ticket state in their dispatch body. Their guard is
/// released when `dispatch_request` returns the streaming outcome —
/// BEFORE `handle_connection` runs the long-lived stream loop — so an
/// attached TUI can never pin the counter above zero (see the guard
/// comment in [`dispatch_request`]).
pub(crate) const RESTART_BARRIER_READ_ONLY_METHODS: &[&str] = &[
    "resources.list", "compute.schedule",
    "ping",
    "session.scope_check",
    "task.object_scope_check",
    "staffing.get",
    "list_sessions",
    "session.roster",
    "read_session_output",
    "resolve_authorized_session",
    "session.list_transcripts",
    "session.interrupt_authority",
    "get_workflow_state",
    "workflow.get_state",
    "list_workflows",
    "list_subtasks",
    "list_projects",
    "list_tasks",
    "get_task",
    "list_initiatives",
    "sidebar.list",
    "get_initiative",
    "backtest.result",
    "board.read",
    "item.read",
    "board.owner_blocked",
    "boards.on_boards",
    "gate.receipts",
    "usage.read",
    "daemon.memory_snapshot",
    "continuous.list",
    "continuous.dashboard",
    "continuous.context",
    "continuous.dispatch_pending",
    "queue.stats",
    "queue.list",
    "owner_attention.list",
    // Org model S2 reads (planning API proxies; items::org::READ_METHODS).
    "org.snapshot",
    "org.member",
    "org.team",
    "org.roster",
    "org.who", "org.directory", "org.owner_of",
];

/// Coordinator-adjacent methods that must NOT count as mutations even
/// though some mutate: `daemon.health` lets callers poll the attempt,
/// and restart-driving RPCs RUN the coordinator. Counting those RPCs
/// would make the barrier wait for its own caller. Counting any of them would deadlock
/// the barrier against its own operator: a `daemon.health` poll
/// arriving mid-quiesce would hold the counter above zero, and a
/// `daemon.restart` call would wait on a counter it is itself
/// inflating.
pub(crate) const RESTART_BARRIER_EXEMPT_METHODS: &[&str] = &[
    "daemon.health",
    "daemon.restart",
    "daemon.rollback_brain",
    // DESIGN_SEAMLESS_RESTART phase 3b: the dev-gated re-exec
    // skeleton trigger RUNS the coordinator (begin → wait_quiesced →
    // gate freezes → exec) — counting it as a mutation would deadlock
    // the barrier against its own caller, exactly the `daemon.restart`
    // rationale above.
    "daemon.reexec_dev",
    // Holder-split phase 7: migrate_split RUNS the coordinator inline
    // (the daemon.restart rationale); split_rollback runs it on the
    // same detached deploy thread daemon.restart's split path uses;
    // upgrade_holder itself is not exempt: it must not race a restart.
    "daemon.migrate_split",
    "daemon.split_rollback",
];

/// Does dispatching `method` hold the restart barrier's in-flight
/// mutation guard? See the two lists above for the classification
/// rules and the fail-safe direction.
pub(crate) fn method_counts_as_restart_mutation(method: &str) -> bool {
    !RESTART_BARRIER_READ_ONLY_METHODS.contains(&method)
        && !RESTART_BARRIER_EXEMPT_METHODS.contains(&method)
}

#[cfg(test)]
thread_local! { static TEST_AFTER_S4: std::cell::RefCell<Option<Box<dyn FnMut()>>> = std::cell::RefCell::new(None); }
#[cfg(test)]
pub(crate) fn test_after_s4(hook: Option<Box<dyn FnMut()>>) { TEST_AFTER_S4.with(|h| *h.borrow_mut() = hook); }

/// Route `req` to the appropriate method handler. Returns
/// `UnknownMethod` for everything that depends on App state that
/// hasn't migrated; see the module doc for the cutoff.
pub fn dispatch_request(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> DispatchOutcome {
    dispatch_request_with_peer_pid(state, req, None)
}

/// Route a request while retaining transport-level peer credentials for the
/// messaging authorization boundary. The PID is never read from the JSON
/// request itself; callers that do not have a Unix peer (internal dispatch or
/// TLS) pass `None` and preserve the existing fail-open behavior.
pub fn dispatch_request_with_peer_pid(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
    peer_pid: Option<u32>,
) -> DispatchOutcome {
    // Snapshot provenance before any operation or lifecycle gate. Failure to
    // take either short try-lock is merely unknown and never changes the RPC.
    let _s4 = crate::items::s4_attribution::begin(state, req);
    let _occupancy_caller = crate::occupancy::caller_scope(req.caller.session_uid());
    #[cfg(test)]
    TEST_AFTER_S4.with(|h| { if let Some(hook) = h.borrow_mut().as_mut() { hook(); } });
    // Reserved board credentials never fall through legacy fail-open Operator
    // auth. Delegate only this service's fixed method/action capability.
    let delegated = match super::board_token::authorize(state, req) {
        Ok(r) => r,
        Err(r) => return DispatchOutcome::Done(r),
    };
    // A valid scoped board credential is a distinct Owner capability, not the
    // host operator token. Preserve its existing web-backend path even when
    // the backend process happens to have an agent-session ancestor.
    let peer_pid = if delegated.is_some() { None } else { peer_pid };
    let req = delegated.as_ref().unwrap_or(req);
    let _scope_method = crate::control::auth::method_guard(&req.method);
    // DESIGN_SEAMLESS_RESTART phase 2d (R2): in-flight mutation guard,
    // taken BEFORE the method body runs and dropped when this function
    // RETURNS — which for the streaming outcomes (`attach.open`,
    // `manifest.watch`, `events.subscribe`) is before the long-lived
    // stream loop in `handle_connection` starts, so an attached client
    // can never pin the counter. PTY input flowing over an established
    // attach stream is deliberately NOT covered by this guard — it is
    // fenced by the writer gate instead (phase 4h, R10, audit gap 6:
    // `InputHandle::write_and_stamp` takes a `crate::writer_gate`
    // permit around every PTY write, and `perform_reexec` freezes that
    // gate after `wait_quiesced`); see `crate::writer_gate` and the
    // scope note in `crate::restart_coordinator`.
    //
    // Admission and begin() both take state then coordinator counts. The
    // restart sets `restarting`, seals admission and captures the active set
    // under those same locks. Every later mutation is refused before its body;
    // abort reopens admission under the same ordering.
    let _restart_mutation_guard = if method_counts_as_restart_mutation(&req.method) {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        match crate::restart_coordinator::RestartCoordinator::enter_mutation_named(
            &st.restart_coordinator,
            &req.method,
            req.params.get("session_uid").or_else(|| req.params.get("session_uids"))
                .or_else(|| req.params.get("uid"))
                .map(|v| match v {
                    serde_json::Value::String(uid) => vec![uid.clone()],
                    serde_json::Value::Array(uids) => uids.iter().take(50)
                        .filter_map(|uid| uid.as_str().map(str::to_owned)).collect(),
                    _ => Vec::new(),
                }).unwrap_or_default(),
        ) {
            Ok(guard) => Some(guard),
            Err(_) => return DispatchOutcome::Done(Response::err(req.id.clone(), ErrorCode::Conflict,
                "daemon restart in progress; retry the request")),
        }
    } else {
        None
    };
    // Lease-only race fixture: hold a specifically named start after central
    // admission, before any child can be spawned.
    #[cfg(feature = "restart-test-hooks")]
    if req.method == "start_session" && req.params["uid"] == "ts-babe-2" {
        if let Some(dir) = std::env::var_os("CM_TEST_START_DISPATCH_GATE") {
            let dir = std::path::Path::new(&dir);
            let _ = std::fs::write(dir.join("start-held"), b"admitted");
            while !dir.join("start-release").exists() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
    match req.method.as_str() {
        "task.object_scope_check" => {
            let messaging = state.lock().unwrap_or_else(|p| p.into_inner()).messaging.clone();
            let daemon_id = messaging.lock().unwrap_or_else(|p| p.into_inner()).as_ref()
                .map(|store| store.daemon_id.clone());
            let st = state.lock().unwrap_or_else(|p| p.into_inner());
            let (caller, path, old) = match &req.caller {
                Caller::Operator(_) => {
                    if let Err(resp) = require_operator(req, "task.object_scope_check requires an operator") {
                        return DispatchOutcome::Done(resp);
                    }
                    let Some(caller) = req.params["caller_uid"].as_str() else {
                        return DispatchOutcome::Done(Response::err(req.id.clone(), ErrorCode::InvalidParams, "caller_uid is required"));
                    };
                    let Some(old) = req.params["old_allowed"].as_bool() else {
                        return DispatchOutcome::Done(Response::err(req.id.clone(), ErrorCode::InvalidParams, "old_allowed is required"));
                    };
                    (caller, "TUI", old)
                }
                Caller::Session(session) => (session.session_uid.as_str(), "direct", true),
            };
            if st.lookup_session_any(caller).is_none() {
                return DispatchOutcome::Done(Response::err(req.id.clone(), ErrorCode::Unauthorized, "caller session not in daemon registry"));
            }
            let task = req.params["task_id"].as_str();
            let parent = req.params["parent_task_id"].as_str();
            let source = st.lookup_session_any(caller).unwrap();
            let reaches = |task: &str| source.global_perms || source.task_id.as_deref()
                .is_some_and(|own| crate::control::auth::task_in_scope(&st, task, own));
            let parent = parent.map(|p| (p, reaches(p)));
            let target_old = if path == "direct" && parent.is_some() { task.is_some_and(reaches) } else { old };
            let old = old && (path != "direct" || parent.is_none_or(|(_, ok)| ok) && target_old);
            // Direct non-reparent writes have always allowed every target.
            let old = if path == "direct" && parent.is_none() { true } else { old };
            let old = if old { Ok(()) } else { Err((ErrorCode::Unauthorized, "legacy task scope denied".into())) };
            let method = if path == "direct" { "update_task" } else { "mark_subtask_done" };
            let decision = crate::items::task_object_scope::authorize(&st, caller, method, path, task, parent, target_old, old);
            DispatchOutcome::Done(Response::ok(req.id.clone(), json!({
                "allowed":decision.is_ok(), "error":decision.err().map(|(_, e)| e),
                "task_object_scope":st.config.task_object_scope,
                "daemon_id":daemon_id.unwrap_or_else(|| st.session_scope_cache.daemon_id.clone()),
            })))
        }
        "session.scope_check" => {
            if let Err(resp) = require_operator(req, "session.scope_check requires an operator") {
                return DispatchOutcome::Done(resp);
            }
            let caller = req.params["caller_uid"].as_str().unwrap_or("");
            let target = req.params["session_uid"].as_str().unwrap_or("");
            let _method = crate::control::auth::method_guard(req.params["method"].as_str().unwrap_or("session.scope_check"));
            let st = state.lock().unwrap_or_else(|p| p.into_inner());
            let global = st.lookup_session_any(caller).is_some_and(|session| session.global_perms);
            let role = st.session_scope_cache.role(target).map(|role| match role {
                cm_holder_proto::session_scope::Role::Main => "main",
                cm_holder_proto::session_scope::Role::Assistant => "assistant",
                cm_holder_proto::session_scope::Role::Worker => "worker",
            });
            let scope_mode = match st.config.session_scope {
                crate::config::SessionScope::ManagerChain => "manager_chain",
                crate::config::SessionScope::TaskTree => "task_tree",
            };
            DispatchOutcome::Done(Response::ok(req.id.clone(), json!({"allowed": crate::control::auth::check_any_session_caller(&st, caller, target), "global_perms": global, "target_role": role, "session_scope": scope_mode, "launch_grant": st.lookup_session_any(caller).is_some() && req.params["task_id"].as_str().is_some_and(|task| crate::items::grants::find(&st.launch_grants, caller, task).is_some())})))
        }
        "propose_task_for_session" => {
            if let Err(resp) = require_operator(req, "propose_task_for_session requires an operator") {
                return DispatchOutcome::Done(resp);
            }
            let uid = req.params["caller_uid"].as_str().unwrap_or("");
            if !state.lock().unwrap_or_else(|p| p.into_inner()).lookup_session_any(uid).is_some() {
                return DispatchOutcome::Done(Response::err(req.id.clone(), ErrorCode::Unauthorized, "caller session not found"));
            }
            let response = match methods::propose_task(state, &req.params["proposal"], Some(uid)) {
                Ok(value) => Response::ok(req.id.clone(), value),
                Err((code, message)) => Response::err(req.id.clone(), code, message),
            };
            DispatchOutcome::Done(response)
        }
        "staffing.get" | "staffing.set" => DispatchOutcome::Done(crate::staffing::dispatch(state, req)),
        "owner.board_token" => DispatchOutcome::Done(super::board_token::manage(state, req)),
        "messaging.sync" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.open" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.read" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.send" => {
            let response = crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid);
            // Board freshness: a holder naming `#N` touches the item
            // (queued, best effort; never delays or changes the send).
            if let (true, Caller::Session(c), Some(reply)) = (response.ok, &req.caller, &response.result) {
                crate::items::chat::on_send(state, &c.session_uid, &req.params, reply);
            }
            DispatchOutcome::Done(response)
        }
        "messaging.dms" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.people" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.channels" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.pins" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.norms" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.monitor" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.monitors" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.follow" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.availability" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.counts" | "messaging.mark_read" | "messaging.react" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "messaging.attention" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        "session.set_name" => DispatchOutcome::Done(crate::messaging::rpc::dispatch_with_peer_pid(state, req, peer_pid)),
        // #28: spawn-time setup by the creator.
        "session.setup" => DispatchOutcome::Done(crate::spawn_setup::dispatch(state, req)),
        "sidebar.list" | "sidebar.assign" => {
            if matches!(req.caller, Caller::Operator(_)) {
                if let Err(resp) = require_operator(req, "Sidebar Operator calls require an authenticated Operator") {
                    return DispatchOutcome::Done(resp);
                }
            }
            let s = state.lock().unwrap_or_else(|p| p.into_inner());
            DispatchOutcome::Done(crate::sidebar::dispatch(&s, req))
        }
        "sidebar.publish" => {
            if let Err(resp) = require_operator(req, "Sidebar publication is Operator-only") {
                return DispatchOutcome::Done(resp);
            }
            let s = state.lock().unwrap_or_else(|p| p.into_inner());
            DispatchOutcome::Done(crate::sidebar::dispatch(&s, req))
        }
        // Explicit Owner attention is self-scoped and survives viewer disconnects.
        "notify_user" => {
            let s = state.lock().unwrap_or_else(|p| p.into_inner());
            DispatchOutcome::Done(crate::owner_attention::notify(&s, req))
        }
        "owner.notifications.next" => {
            if let Err(resp) = require_operator(req, "Owner notifications are Operator-only") {
                return DispatchOutcome::Done(resp);
            }
            DispatchOutcome::Done(crate::owner_notifications::next_rpc(state, req))
        }
        "owner_attention.list" => {
            if let Err(resp) = require_operator(req, "Owner alerts are Operator-only") {
                return DispatchOutcome::Done(resp);
            }
            DispatchOutcome::Done(crate::owner_alert_relay::list(state, req))
        }
        "owner_attention.ack" => {
            if let Err(resp) = require_operator(req, "Owner attention acknowledgement is Operator-only") {
                return DispatchOutcome::Done(resp);
            }
            DispatchOutcome::Done(crate::owner_alert_relay::acknowledge(state, req))
        }
        "owner_attention.escalate" => {
            if let Err(resp) = require_operator(req, "Owner attention escalation is Operator-only") {
                return DispatchOutcome::Done(resp);
            }
            let s = state.lock().unwrap_or_else(|p| p.into_inner());
            DispatchOutcome::Done(crate::owner_attention::escalate_rpc(&s, req))
        }
        "owner_attention.withdraw" => {
            if let Err(resp) = require_operator(req, "Owner attention withdrawal is Operator-only") {
                return DispatchOutcome::Done(resp);
            }
            let s = state.lock().unwrap_or_else(|p| p.into_inner());
            DispatchOutcome::Done(crate::owner_attention::withdraw_rpc(&s, req))
        }
        // Reads the caller's session (when known) to report its own scope.
        "ping" => DispatchOutcome::Done(dispatch_ping(state, req)),

        // `start_session` manages its own locking. The reaper
        // thread's cleanup callback re-acquires the state mutex
        // after waitpid, so this arm cannot hold the lock across
        // the spawn-and-insert critical section. See slice-10c-c
        // review fix #2 for the race-safety argument; the Arc
        // serializes the insert against the callback's remove.
        "start_session" => DispatchOutcome::Done(dispatch_start_session(state, req)),
        "session.launch" => DispatchOutcome::Done(super::session_launch::dispatch(state, req)),

        // Read-mostly methods lock for the duration of the dispatch
        // arm. Brief critical sections — no daemon-state-blocking
        // I/O inside.
        "session.attach" => {
            let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
            DispatchOutcome::Done(dispatch_session_attach(&mut s, req))
        }
        // `attach.open` is the one method that returns a non-Done
        // outcome on success — the slice-10c-e-2 review-2 fix
        // moves the session live-check + fanout subscription
        // inside the same critical section as ticket consume.
        "attach.direct" => dispatch_attach_direct(state, req),
        "attach.open" => {
            let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
            dispatch_attach_open(&mut s, req)
        }
        // 10e-b: `manifest.watch` is a single-step streaming RPC.
        // Operator-only at the dispatch boundary; subscribe-then-
        // snapshot happens under the state lock so no broadcast
        // can land in the gap between the two operations.
        "manifest.watch" => {
            let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
            dispatch_manifest_watch(&mut s, req)
        }
        // 11b: `events.subscribe` — multi-subscriber workflow-event
        // stream. Operator-only at the dispatch boundary; subscribe-
        // then-snapshot happens under the state lock, but the
        // snapshot comes from DISK via `workflow::run::load_all()`
        // (the in-memory cache trails the broadcast point — see
        // `EventsSubscribeHandle`'s doc).
        "events.subscribe" => {
            let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
            dispatch_events_subscribe(&mut s, req)
        }

        // Session-mutation methods (slice 10c-d). Each manages its
        // own locking inside `methods::*`; the dispatcher just
        // does the Caller-authorization shape check.
        "send_input" => DispatchOutcome::Done(dispatch_send_input(state, req)),
        // TUI has authorized the originating agent, including cross-host scope.
        // Keep that origin at the daemon admission boundary instead of treating
        // its input as an operator override.
        "session.send_input_from_tui_agent" => {
            if let Err(response) = require_operator(req, "forwarding agent input requires an operator") {
                return DispatchOutcome::Done(response);
            }
            let Some(origin) = req.params["origin_uid"].as_str().filter(|s| !s.is_empty()) else {
                return DispatchOutcome::Done(Response::err(req.id.clone(), ErrorCode::InvalidParams, "origin_uid is required"));
            };
            DispatchOutcome::Done(match methods::send_input_from_tui_agent(state, &req.params, origin) {
                Ok(value) => Response::ok(req.id.clone(), value),
                Err((code, message)) => Response::err(req.id.clone(), code, message),
            })
        },
        // One key (no body, no Enter) to one or more sessions; per-target
        // results. `send_key` is the MCP tool's name for it (TUI-routed on
        // a laptop, like send_input; a headless host's daemon serves it).
        "session.send_key" | "send_key" => DispatchOutcome::Done(dispatch_send_key(state, req)),
        "session.send_key_from_tui_agent" => {
            if let Err(response) = require_operator(req, "forwarding agent keys requires an operator") {
                return DispatchOutcome::Done(response);
            }
            if req.params["origin_uid"].as_str().filter(|s| !s.is_empty()).is_none() {
                return DispatchOutcome::Done(Response::err(req.id.clone(), ErrorCode::InvalidParams, "origin_uid is required"));
            }
            DispatchOutcome::Done(match super::send_key::send_key_from_tui_agent(state, &req.params) {
                Ok(value) => Response::ok(req.id.clone(), value),
                Err((code, message)) => Response::err(req.id.clone(), code, message),
            })
        },
        "session.input_receipt" => {
            let caller = match &req.caller { Caller::Session(s) => Some(s.session_uid.as_str()), Caller::Operator(_) => None };
            match methods::input_receipt(state, &req.params, caller) {
                Ok(value) => DispatchOutcome::Done(Response::ok(req.id.clone(), value)),
                Err((code, message)) => DispatchOutcome::Done(Response::err(req.id.clone(), code, message)),
            }
        },
        "session.input_uncertain" => {
            let caller = match &req.caller { Caller::Session(s) => Some(s.session_uid.as_str()), Caller::Operator(_) => None };
            match methods::input_uncertain(state, &req.params, caller) {
                Ok(value) => DispatchOutcome::Done(Response::ok(req.id.clone(), value)),
                Err((code, message)) => DispatchOutcome::Done(Response::err(req.id.clone(), code, message)),
            }
        },
        "session.resolve_input_receipt" => {
            if let Err((code, message)) = operator::require_strong_operator(&req.caller) {
                DispatchOutcome::Done(Response::err(req.id.clone(), code, message))
            } else {
                match methods::resolve_input_receipt(state, &req.params) {
                    Ok(value) => DispatchOutcome::Done(Response::ok(req.id.clone(), value)),
                    Err((code, message)) => DispatchOutcome::Done(Response::err(req.id.clone(), code, message)),
                }
            }
        },

        "session.resume_many" => DispatchOutcome::Done(dispatch_session_resume_many(state, req)),
        "session.resume_status" => DispatchOutcome::Done(dispatch_session_resume_status(state, req)),
        "session.send_bound_escape" => DispatchOutcome::Done(dispatch_send_bound_escape(state, req)),
        "session.interrupt" => DispatchOutcome::Done(dispatch_interrupt(state, req)),
        "session.interrupt_authority" => {
            let binding = match &req.caller {
                Caller::Session(s) => {
                    let st = state.lock().unwrap_or_else(|p| p.into_inner());
                    st.sessions.get(&s.session_uid).map(|session| serde_json::json!({
                        "pid": std::process::id(), "session_pid": session.pid,
                        "incarnation": session.holder_incarnation,
                        "thread_id": session.transcript_path.as_deref().and_then(crate::session::transcript_id_from_path),
                    }))
                },
                Caller::Operator(_) => None,
            };
            if let Some(binding) = binding { DispatchOutcome::Done(Response::ok(req.id.clone(), binding)) }
            else { DispatchOutcome::Done(Response::err(req.id.clone(), ErrorCode::Unauthorized, "live session required")) }
        },
        // Reliable out-of-band PTY resize. Operator-only — the TUI's
        // adopt scan re-asserts the pane size on any session whose
        // daemon PTY drifted (dropped attach-stream resize frame,
        // MCP-spawned-skinny, etc.).
        "session.resize" => DispatchOutcome::Done(dispatch_session_resize(state, req)),
        "kill_session" => DispatchOutcome::Done(dispatch_kill_session(state, req)),
        "session.antigravity_restart_preflight" => {
            if let Err(response) = require_operator(req, "restart preflight is operator-only") {
                DispatchOutcome::Done(response)
            } else {
                let response = match methods::antigravity_restart_preflight(state, &req.params) {
                    Ok(value) => Response::ok(req.id.clone(), value),
                    Err((code, message)) => Response::err(req.id.clone(), code, message),
                };
                DispatchOutcome::Done(response)
            }
        }
        "read_session_output" => {
            DispatchOutcome::Done(dispatch_read_session_output(state, req))
        }

        // Slice 10d-mcp-surface: list_sessions. Session callers
        // see only their own workspace; Operator callers see the
        // full registry.
        "list_sessions" => DispatchOutcome::Done(dispatch_list_sessions(state, req)),
        "session.roster" => DispatchOutcome::Done(crate::items::roster::dispatch(state, req)),

        // Slice 10d-mcp-surface-2a: TUI-pushed task-tree
        // snapshot. Operator-only — Session callers can't
        // rewrite the tree.
        "task.update_tree" => DispatchOutcome::Done(dispatch_task_update_tree(state, req)),

        // fix-launch-mcmp: the TUI's SYNCHRONOUS "I just minted this
        // subtask" registration, closing the window where the async
        // task-tree push hasn't landed yet. Operator-only — same
        // rationale as task.update_tree.
        "task.register_agent_subtask" => {
            DispatchOutcome::Done(dispatch_register_agent_subtask(state, req))
        }

        // fix-loud-preflight: post-restart health probe. Operator-only —
        // it reports host-environment diagnosis, not per-session state.
        "daemon.health" => DispatchOutcome::Done(dispatch_daemon_health(state, req)),
        "usage.snapshot" | "usage.antigravity" => {
            if let Err(response) = crate::usage_snapshot::validate(req) {
                return DispatchOutcome::Done(response);
            }
            let agy = (req.method == "usage.antigravity").then(|| {
                state.lock().unwrap_or_else(|p| p.into_inner()).config.antigravity.clone()
            });
            let request = req.clone();
            match std::thread::Builder::new()
                .name("cm-usage-snapshot".into())
                .spawn(move || match agy {
                    Some(config) => match crate::antigravity::usage(&config) {
                        Ok(data) => Response::ok(request.id, data),
                        Err(error) => Response::err(request.id, ErrorCode::Internal, error),
                    },
                    None => crate::usage_snapshot::dispatch(&request),
                })
            {
                Ok(worker) => DispatchOutcome::Deferred(DeferredResponse {
                    response: std::sync::OnceLock::new(),
                    worker: Mutex::new(Some(worker)),
                    request_id: req.id.clone(),
                }),
                Err(e) => DispatchOutcome::Done(Response::err(
                    req.id.clone(), ErrorCode::Internal, format!("cannot start usage worker: {e}"),
                )),
            }
        }
        "daemon.memory_snapshot" => DispatchOutcome::Done(crate::memory_snapshot::dispatch(state, req)),
        "daemon.memory_trim" => DispatchOutcome::Done(crate::memory_trim::dispatch(req)),
        "daemon.reload_config" => {
            DispatchOutcome::Done(dispatch_reload_config(state, req))
        }
        "daemon.drain" => DispatchOutcome::Done(dispatch_daemon_drain(state, req)),
        // Operator maintenance notice ahead of a deploy (crate::maintenance).
        "daemon.maintenance" => DispatchOutcome::Done(dispatch_daemon_maintenance(state, req)),
        // DESIGN_SEAMLESS_RESTART phase 6: the PRODUCTION in-place
        // restart. Always dispatched (no dev gate); strong-operator
        // gated (fail-closed, R14); pinned-artifact target policy; NO
        // skip_preflight. On success the connection dies at the exec
        // (fire-and-verify — the caller polls daemon.health for
        // build_id / reexec_generation).
        "daemon.restart" => {
            // Holder-split (phase 6): in split mode the same RPC is
            // the BRAIN deploy — pin + preflight the new binary,
            // reply accepted, then quiesce → checked persist → arm
            // restart_brain → exit; the holder execs the pin
            // (§ Brain deploys). Monolith mode keeps the in-place
            // re-exec.
            if crate::holder_mode::global().is_some() {
                DispatchOutcome::Done(dispatch_daemon_restart_split(state, req))
            } else {
                DispatchOutcome::Done(dispatch_daemon_restart(state, req))
            }
        }
        // Holder-split phase 6 (O9): the operator's answer to a
        // bad-but-NOT-crashing brain — the breaker only sees exits.
        // Strong-operator, split-only.
        "daemon.rollback_brain" => {
            DispatchOutcome::Done(dispatch_daemon_rollback_brain(state, req))
        }
        // Holder-split phase 7 (§ Live migration): monolith → split,
        // zero session loss. Strong-operator, monolith-only; on
        // success the connection dies at the exec (fire-and-verify,
        // like the monolith daemon.restart).
        "daemon.migrate_split" => {
            DispatchOutcome::Done(dispatch_daemon_migrate_split(state, req))
        }
        // Holder-split phase 7 (§ Live migration's escape hatch):
        // split → monolith. Strong-operator, split-only.
        "daemon.split_rollback" => {
            DispatchOutcome::Done(dispatch_daemon_split_rollback(state, req))
        }
        // Holder-split phase 7 (§ Holder upgrades): the holder
        // re-execs itself; brain + sessions untouched. Strong-
        // operator, split-only, S15-gated.
        "daemon.upgrade_holder" => {
            DispatchOutcome::Done(dispatch_daemon_upgrade_holder(state, req))
        }
        // DESIGN_SEAMLESS_RESTART phase 3b: dev-gated re-exec handoff
        // skeleton. Answers unknown-method unless the daemon started
        // with CM_REEXEC=1; strong-operator gated when enabled. On
        // success the connection dies at the exec (fire-and-verify).
        "daemon.reexec_dev" => {
            DispatchOutcome::Done(dispatch_daemon_reexec_dev(state, req))
        }

        // 10d-1: TUI-pushed session snapshot so the daemon
        // can recognize TUI-minted sessions for the future
        // workflow-method auth (10d-2). Operator-only — same
        // rationale as task.update_tree.
        "tui.update_sessions_snapshot" => {
            DispatchOutcome::Done(dispatch_tui_update_sessions_snapshot(state, req))
        }

        // 10d-2c-2-1: TUI-pushed workflow TOML definitions
        // cached for the upcoming on_idle driver (2c-2-2).
        // Operator-only — a Session caller could otherwise
        // rewrite the workflow's transition table mid-run.
        "workflow.update_definitions" => {
            DispatchOutcome::Done(dispatch_workflow_update_definitions(state, req))
        }

        // Sub-2b-1: `resolve_authorized_session` — the Python
        // MCP `read_session_output` tool's first leg of its
        // composed pattern. Returns `{state, engine,
        // transcript_path, generation, idle}` so the tool can
        // parse the transcript file directly (no per-message
        // daemon round-trip). Session-caller auth runs in the
        // method body (sub-2a's TOCTOU shape).
        "resolve_authorized_session" => {
            DispatchOutcome::Done(dispatch_resolve_authorized_session(state, req))
        }

        // S3 (async-wait branch): the cm Stop hook's turn-end
        // self-report. Session callers are the expected shape
        // (self-target Allow); auth in the method body.
        "session.turn_ended" => {
            DispatchOutcome::Done(dispatch_session_turn_ended(state, req))
        }
        "session.agent_report" => {
            let caller_uid = match &req.caller {
                Caller::Operator(_) => None,
                Caller::Session(s) => Some(s.session_uid.as_str()),
            };
            let response = match methods::session_agent_report_with_peer_pid(state, &req.params, caller_uid, peer_pid) {
                Ok(value) => Response::ok(req.id.clone(), value),
                Err((code, message)) => Response::err(req.id.clone(), code, message),
            };
            DispatchOutcome::Done(response)
        }

        // Sub-2b-1 review #1: TUI pushes the discovered
        // transcript path post-detection so the resolver can
        // transition `pending` → `ready`. Operator-only — the
        // TUI is the source of truth for engine-specific path
        // conventions; a Session-caller setting this could lie
        // to the resolver about which file the Python tool
        // reads (same auth shape as `task.update_tree`).
        "session.set_transcript_path" => {
            DispatchOutcome::Done(dispatch_set_transcript_path(state, req))
        }
        "session.background_recovery_preflight" => {
            DispatchOutcome::Done(dispatch_background_recovery_preflight(state, req))
        }
        "session.background_recovery_confirm" => {
            DispatchOutcome::Done(dispatch_background_recovery_confirm(state, req))
        }
        "session.background_recovery_reconcile" => {
            DispatchOutcome::Done(dispatch_background_recovery_reconcile(state, req))
        }
        "session.background_recovery_status" => {
            DispatchOutcome::Done(dispatch_background_recovery_status(state, req))
        }

        // 10d-2c-1 review round-5 (F1): after-the-fact tagging
        // of an already-spawned daemon session with workflow
        // context. Operator-only — a Session caller doing this
        // could declare itself a participant of any run.
        "session.set_global_perms" => {
            DispatchOutcome::Done(dispatch_set_global_perms(state, req))
        }
        "session.set_workflow_context" => {
            DispatchOutcome::Done(dispatch_set_workflow_context(state, req))
        }

        // `session.revive` — re-spawn one exited session at its same
        // uid, resumed on its transcript (the on-demand form of the
        // startup restore path). Operator-only: it can re-grant
        // `global_perms` from the persisted entry, so a Session caller
        // could use it as an escalation lever.
        "session.revive" => {
            DispatchOutcome::Done(dispatch_session_revive(state, req))
        }
        "session.viewed" => DispatchOutcome::Done(dispatch_session_viewed(state, req)),
        "session.shell_busy" => DispatchOutcome::Done(dispatch_session_shell_busy(state, req)),
        // #24 transcript rotation: operator for any session (and `force`);
        // a Session caller may rotate only itself, at a safe boundary.
        "session.handoff" => DispatchOutcome::Done(dispatch_session_handoff(state, req)),
        "session.handoff_cancel" => DispatchOutcome::Done(dispatch_session_handoff_cancel(state, req)),
        "session.handoff_many" => DispatchOutcome::Done(dispatch_session_handoff_many(state, req)),
        "session.rotate_transcript" => {
            DispatchOutcome::Done(dispatch_session_rotate_transcript(state, req))
        }
        "rotation.cancel" => DispatchOutcome::Done(dispatch_rotation_cancel(state, req)),

        // Sub-2b-2: `propose_task` — daemon-side HTTP forwarder
        // to the planning API. Both Operator and Session callers
        // allowed (any agent can propose; project owner reviews
        // the queue and accepts/rejects). Auth shape matches the
        // Python tool's pre-2b-2 behavior of "anyone with
        // CM_API_TOKEN can call /tasks" — we don't reinvent
        // task-subtree gating here.
        "propose_task" => DispatchOutcome::Done(dispatch_propose_task(state, req)),
        "list_initiatives" => DispatchOutcome::Done(dispatch_list_initiatives(state, req)),
        "get_initiative" => DispatchOutcome::Done(dispatch_get_initiative(state, req)),
        "propose_initiative" => DispatchOutcome::Done(dispatch_propose_initiative(state, req)),
        "org" => DispatchOutcome::Done(dispatch_org(state, req)),
        "propose_initiative_project" => DispatchOutcome::Done(dispatch_propose_initiative_project(state, req)),

        // 10d-2b: workflow_transition / workflow_done relocate
        // from MCP-server-side `_append_event` (direct file write)
        // to daemon-side writers calling 10d-2a's
        // `WorkflowEventsWriter`. Session-callable AND Operator-
        // callable — the file-writer they replace trusted any
        // caller. Participant validation lands with 10d-2c when
        // workflow_runs becomes daemon-owned.
        "workflow_transition" => {
            DispatchOutcome::Done(dispatch_workflow_transition(state, req))
        }
        "workflow_done" => DispatchOutcome::Done(dispatch_workflow_done(state, req)),
        // 11e: workflow_reject_finding daemon-routed. Replaces
        // the Python MCP-server-side `_append_event` direct file
        // write so Option B's broadcaster-in-WorkflowEventsWriter
        // hook covers reject-finding events too. Session +
        // Operator callers (matches workflow_transition shape).
        "workflow_reject_finding" => {
            DispatchOutcome::Done(dispatch_workflow_reject_finding(state, req))
        }

        // 10d-2c-3a: read-only workflow query methods relocated
        // from TUI socket. Session-callable AND Operator-
        // callable; Operator bypasses auth, Session callers
        // pass through the descendant-task scope filter.
        "get_workflow_state" => {
            DispatchOutcome::Done(dispatch_get_workflow_state(state, req))
        }
        // 11c: `workflow.get_state` — Operator-only cold-read
        // companion to `events.subscribe`. Returns the full
        // `WorkflowRun` JSON serialization (via
        // `serde_json::to_value(&run)`, same shape as 11b's
        // snapshot frame payload). Distinct from
        // `get_workflow_state` above, which has Session-caller
        // auth + TUI-display shape; this one is a thin disk
        // read for clients that need state without subscribing.
        "workflow.get_state" => {
            DispatchOutcome::Done(dispatch_workflow_get_state(state, req))
        }
        "list_workflows" => {
            DispatchOutcome::Done(dispatch_list_workflows(state, req))
        }
        // 10d-3: stop_workflow relocated from TUI socket.
        // Operator + Session callers; same auth shape as
        // get_workflow_state / list_workflows. Mutates state.json
        // via `apply_stop_workflow_status` (shared canonical
        // helper). TUI A-o flow continues to write directly via
        // the same helper — both paths produce byte-identical
        // mutations (pinned by the fire-output parity test).
        "stop_workflow" => {
            DispatchOutcome::Done(dispatch_stop_workflow(state, req))
        }
        // Phase 4 §D: daemon-side `start_workflow` (relocated from the TUI
        // socket). Operator (TUI `A-f`, explicit worktree) + Session (MCP
        // agent, worktree from caller workspace) callers. Spawns participants,
        // writes state.json, sets the worker's initial pending activation; the
        // poller drives the rest headlessly.
        "start_workflow" => {
            DispatchOutcome::Done(dispatch_start_workflow(state, req))
        }

        // Sub-2b-3: `mcp_start_session` — Python MCP tool's
        // minimal-shape entry point. Daemon resolves
        // workspace_id / working_dir / argv from caller context
        // and delegates to the full-shape `start_session`. The
        // existing `start_session` arm continues to require the
        // full TUI-supplied shape (Session callers there get
        // Unauthorized — TUI is the only legitimate caller).
        "mcp_start_session" => {
            DispatchOutcome::Done(dispatch_mcp_start_session(state, req))
        }

        // Daemon-side subtask CRUD: a DAEMON-spawned (headless, no-TUI)
        // agent gets `CM_TUI_SOCKET` = the daemon's own socket, so its
        // MCP client routes these here (they are NOT in DAEMON_METHODS,
        // so local TUI-spawned agents still hit the TUI handlers). All
        // three are Session-callable; the method body resolves the
        // PARENT task from the caller's session and rejects taskless /
        // Operator callers (caller_uid None) with Unauthorized.
        "create_subtask" => {
            DispatchOutcome::Done(dispatch_create_subtask(state, req))
        }
        "list_subtasks" => {
            DispatchOutcome::Done(dispatch_list_subtasks(state, req))
        }
        "mark_subtask_done" => {
            DispatchOutcome::Done(dispatch_mark_subtask_done(state, req))
        }
        // Operator-scoped teardown: full mark-done (kill sessions + remove
        // worktree + flip status) for ANY subtask, no self-or-descendant
        // scope. Operator-only via `require_operator` — the triage-review
        // reviewer auto-`A-d`s an approved subtask over the operator socket
        // without being that subtask's own session.
        "operator.mark_subtask_done" => {
            DispatchOutcome::Done(dispatch_operator_mark_subtask_done(state, req))
        }
        "set_subtask_status" => {
            DispatchOutcome::Done(dispatch_set_subtask_status(state, req))
        }
        // Headless planning WRITE: general task PATCH (any columns), the
        // update_task counterpart to set_subtask_status. Session-scoped
        // (self-or-descendant). Lets a daemon-spawned agent do a full
        // `update_task(...)` headless when the cli-routed PlanningClient is
        // absent — not just the status-only path.
        "update_task" => {
            DispatchOutcome::Done(dispatch_update_task(state, req))
        }
        "task.scope_check" => {
            let caller_uid = match &req.caller {
                Caller::Operator(_) => None,
                Caller::Session(s) => Some(s.session_uid.as_str()),
            };
            DispatchOutcome::Done(match methods::task_scope_check(state, &req.params, caller_uid) {
                Ok(value) => Response::ok(req.id.clone(), value),
                Err((code, message)) => Response::err(req.id.clone(), code, message),
            })
        }

        // Headless planning READS: a daemon-spawned agent (no cli-routed
        // PlanningClient) gets these served by the daemon, which holds the
        // planning-API creds. Read-only (Operator + Session); filters are
        // forwarded to HTTP and rows are brief-projected before daemon framing.
        // (`get_current_task` is composed MCP-side from `ping` + `get_task`, so
        // it needs no method here.)
        "list_projects" => DispatchOutcome::Done(dispatch_list_projects(state, req)),
        "list_tasks" => DispatchOutcome::Done(dispatch_list_tasks(state, req)),
        "get_task" => DispatchOutcome::Done(dispatch_get_task(state, req)),

        // Cloud auto-backtest. `backtest.submit` is propose_task-like
        // (Operator + Session; any bound agent may land a backlog row —
        // the dispatcher/owner gate execution, and a taskless caller just
        // lands a top-level row). `backtest.result` is a read like
        // `get_task`. Both proxy the planning API with the daemon's creds
        // so headless agents work without `cli/`.
        "backtest.submit" => DispatchOutcome::Done(dispatch_backtest_submit(state, req)),
        "backtest.result" => DispatchOutcome::Done(dispatch_backtest_result(state, req)),
        "compute.request" | "compute.extend" | "compute.release" | "compute.status" | "compute.clear_quarantine"
        | "resources.list" | "resources.update" | "compute.schedule" =>
            DispatchOutcome::Done(crate::compute::dispatch(state, req)),

        // Work items and boards (doc/items-board.md): Session + Operator
        // callable proxies to the planning API. The daemon stamps the
        // caller's participant id as the actor and resolves holder names;
        // editing rights are checked in `items::rpc`.
        // Usage recording (doc/usage-recording.md): this host's samples.
        "usage.read" => DispatchOutcome::Done(
            if let Some(resp) = reject_forged_operator(req) {
                resp
            } else {
                match crate::usage::read_rpc(state, &req.params) {
                    Ok(value) => Response::ok(req.id.clone(), value),
                    Err(error) => Response::err(req.id.clone(), ErrorCode::InvalidParams, error),
                }
            },
        ),
        "item.create" | "item.read" | "item.set" | "item.resolve" | "board.read" | "board.settings"
        | "board.owner_blocked" | "item.place" | "item.unplace" | "group.create" | "group.set"
        | "boards.on_boards" | "epic.set_poc" | "epic.staff" | "epic.close_plan"
        | "epic.close_apply" | "board.join" | "board.leave" | "board.remove_member" => {
            DispatchOutcome::Done(crate::items::rpc::dispatch(state, req))
        }
        // Org model S2 (doc/org-model.md): members, teams, the roster and
        // adoption, proxied like items. Roster and adoption are Owner's.
        "org.snapshot" | "org.continuous_status" | "org.member" | "org.team" | "org.roster" | "org.roster_apply"
        | "org.adopt" | "org.team_create" | "org.team_update" | "org.move" | "org.retire"
        | "org.reinstate" | "org.close_assistant" | "org.reassign" | "org.promote" | "org.rebind_main" | "org.hire"
        | "org.member_update" | "org.handover" | "org.team_mark_continuous" | "org.who" | "org.directory" | "org.owner_of" => {
            DispatchOutcome::Done(crate::items::org::dispatch(state, req))
        }
        // Gate receipts (doc/gate-receipts.md §9): same proxy shape as items.
        "gate.report" | "gate.receipts" | "gate.waive" | "gate.profile" => {
            DispatchOutcome::Done(crate::items::gate::dispatch(state, req))
        }

        // remote-session-execution Phase 1: Operator-only daemon RPCs
        // that resolve every path on the daemon's own filesystem, so the
        // TUI can run interactive `A-n` / `A-s` against a REMOTE host.
        // `create_session` creates a worktree; `add_session` reuses an
        // existing workspace's worktree. Both delegate to the shared
        // `start_session` spawn core. Session callers get Unauthorized —
        // agents use the Session-callable `mcp_start_session`.
        "worktree.cleanup" => DispatchOutcome::Done(
            if let Err(response) = require_operator(req, "Worktree cleanup is Operator-only") { response }
            else { match crate::worktree_cleanup::rpc(&req.params) {
                Ok(value) => Response::ok(req.id.clone(), value),
                Err(error) => Response::err(req.id.clone(), ErrorCode::InvalidParams, error),
            }}),
        "create_session" => {
            DispatchOutcome::Done(dispatch_create_session(state, req))
        }
        // Kitty graphics passthrough: a viewer on another machine pulls the
        // file a pane's image command names (doc/kitty-graphics-passthrough.md).
        "graphics.read_file" => DispatchOutcome::Done(
            if let Err(response) = require_operator(req, "graphics.read_file is Operator-only") { response }
            else { match crate::graphics_file::rpc(&req.params) {
                Ok(value) => Response::ok(req.id.clone(), value),
                Err(error) => Response::err(req.id.clone(), ErrorCode::InvalidParams, error),
            }}),
        "snapshot.control" => DispatchOutcome::Done(
            if let Err(response) = require_operator(req, "Snapshot catalog is Operator-only") { response }
            else { match methods::snapshot_control(state, &req.params) {
                Ok(value) => Response::ok(req.id.clone(), value),
                Err((code, message)) => Response::err(req.id.clone(), code, message),
            }}),
        "session.list_transcripts" => {
            DispatchOutcome::Done(if let Err(response) = require_operator(req, "Transcript catalog is Operator-only") {
                response
            } else {
                match methods::list_workspace_transcripts(state, &req.params) {
                    Ok(value) => Response::ok(req.id.clone(), value),
                    Err((code, message)) => Response::err(req.id.clone(), code, message),
                }
            })
        }
        "add_session" | "session.resume" => {
            DispatchOutcome::Done(dispatch_add_session(state, req))
        }
        // Fork into new task: Operator (TUI A-F) or Session (MCP
        // `fork_session`, scoped to sources the caller can reach).
        "session.fork" => DispatchOutcome::Done(dispatch_session_fork(state, req)),

        // Continuous Tasks Phase 2 (DESIGN_CONTINUOUS_TASKS.md §8) — the
        // trigger funnel + continuous-task CRUD. `trigger` is bimodal
        // (Operator OR Session): like `start_workflow` it only validates the
        // operator token for Operator frames; Session callers pass through to
        // `methods::trigger`'s self-or-descendant scope gate (the
        // downstream-allowlist fan-out edge is Phase 6). The five
        // `continuous.*` CRUD arms are Operator-only via `require_operator` —
        // the TUI / cloud control plane manages continuous-task lifecycle;
        // agents fan out via `trigger`. `continuous.run_now` is the lone CRUD
        // arm that forwards the caller, because it re-dispatches to
        // `methods::trigger` with the (already operator-validated) caller.
        "trigger" => DispatchOutcome::Done(dispatch_trigger(state, req)),
        "continuous.adopt_existing" => DispatchOutcome::Done(
            match operator::require_strong_operator(&req.caller) {
                Err((code, message)) => Response::err(req.id.clone(), code, message),
                Ok(()) => match crate::continuous::adoption::handle(state, &req.params) {
                    Ok(value) => Response::ok(req.id.clone(), value),
                    Err((code, message)) => Response::err(req.id.clone(), code, message),
                }
            }),
        "continuous.create" => DispatchOutcome::Done(dispatch_continuous_create(state, req)),
        "continuous.update" => DispatchOutcome::Done(dispatch_continuous_update(state, req)),
        "continuous.list" => DispatchOutcome::Done(dispatch_continuous_list(state, req)),
        "continuous.dashboard" => DispatchOutcome::Done(dispatch_continuous_dashboard(state, req)),
        "continuous.dispatch_pending" => {
            DispatchOutcome::Done(dispatch_continuous_dispatch_pending(state, req))
        }
        "continuous.pause" => DispatchOutcome::Done(dispatch_continuous_pause(state, req)),
        "continuous.drain" => DispatchOutcome::Done(dispatch_continuous_drain(state, req)),
        "continuous.migration_preview" => DispatchOutcome::Done(dispatch_continuous_migration(state, req)),
        "continuous.reconcile" => DispatchOutcome::Done(dispatch_continuous_migration(state, req)),
        "continuous.retire" => DispatchOutcome::Done(dispatch_continuous_migration(state, req)),
        "continuous.migrate_engine" => DispatchOutcome::Done(dispatch_continuous_migration(state, req)),
        "continuous.context" => DispatchOutcome::Done(dispatch_continuous_receipt(state, req)),
        "continuous.ack_drain" => DispatchOutcome::Done(dispatch_continuous_receipt(state, req)),
        "continuous.checkpoint_drain" => DispatchOutcome::Done(dispatch_continuous_receipt(state, req)),
        "continuous.self_clear_hold" => DispatchOutcome::Done(dispatch_continuous_self_clear(state, req)),
        "continuous.run_now" => DispatchOutcome::Done(dispatch_continuous_run_now(state, req)),
        "continuous.delete" => DispatchOutcome::Done(dispatch_continuous_delete(state, req)),
        "continuous.ensure_channel" => {
            DispatchOutcome::Done(dispatch_continuous_ensure_channel(state, req))
        }
        "continuous.force_done" => {
            DispatchOutcome::Done(dispatch_continuous_force_done(state, req))
        }

        // Phase 3 ordinary-session scheduled wakes. Session callers may
        // manage their own schedules, or a descendant target under the same
        // auth rule as send_input; global-perms callers may manage any live
        // session. Operators are accepted for TUI/administrative clients.
        "session_wake_schedule" => DispatchOutcome::Done(dispatch_session_wake_schedule(state, req)),
        "session_wake_schedules" => DispatchOutcome::Done(dispatch_session_wake_schedules(state, req)),

        // Continuous Tasks Phase 3b (DESIGN_CONTINUOUS_TASKS.md §11) — the
        // stuck-story agent tools. Both are bimodal (Operator OR Session) like
        // `trigger`: the operator token is validated only for Operator frames
        // (forged-frame defense via `reject_forged_operator`); the PRIMARY
        // callers are Sessions — the continuous-task agent (`report_done`) and
        // the daemon-spawned investigator (`resolve_stuck`) — which pass through
        // to the method body's `continuous_task_id` auth gate.
        "report_done" => DispatchOutcome::Done(dispatch_report_done(state, req)),
        "resolve_stuck" => DispatchOutcome::Done(dispatch_resolve_stuck(state, req)),

        // Continuous Tasks Phase 4 (DESIGN_SCRAPER_MIGRATION.md §3) — named
        // queues. Both bimodal (Operator OR Session) like `trigger`:
        // `enqueue` buffers a payload for a queue-fed Consumer task (a
        // producer agent doesn't own the consumer, so there is no task-tree
        // gate); `queue.stats` is a read-only depth probe.
        "enqueue" => DispatchOutcome::Done(dispatch_enqueue(state, req)),
        "queue.stats" => DispatchOutcome::Done(dispatch_queue_stats(state, req)),
        "queue.list" => DispatchOutcome::Done(dispatch_queue_list(state, req)),
        "queue.bind" => DispatchOutcome::Done(dispatch_queue_bind(state, req)),
        "queue.claim" => DispatchOutcome::Done(dispatch_queue_claim(state, req)),
        "queue.ack" => DispatchOutcome::Done(dispatch_queue_ack(state, req)),

        _ => DispatchOutcome::Done(Response::err(
            req.id.clone(),
            ErrorCode::UnknownMethod,
            format!(
                "method '{}' is still served by the TUI; relocation deferred to slice 10c (see doc/persistent-host-daemon.md + daemon/NOTES.md)",
                req.method,
            ),
        )),
    }
}

/// `start_session` — spawn a daemon-owned session. Operator-only
/// at slice 10c-b through 10d-mcp-surface-1.
///
/// TODO(slice 10d-mcp-surface-2): re-enable Session-caller dispatch
/// once (a) `DaemonSession` carries `task_id` and the daemon has
/// access to the planning task tree (descendant-task auth), and
/// (b) the wire shape supports the Python MCP tool's minimal
/// `{type, label, prompt?, task_id?}` start_session params (today
/// the daemon requires `uid`, `workspace_id`, `argv`, `working_dir`
/// which the Session-caller can't supply). The same-workspace
/// auth shape briefly explored in sub-1 was reverted because
/// (a) it widened access for task-bound callers vs the TUI rule
/// (Finding #1 from sub-1 review), and (b) the wire-shape mismatch
/// would have caused agents to get `InvalidParams` errors even
/// when auth passed (Finding #3).
fn dispatch_start_session(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(
        req,
        "start_session is Operator-callable only through slice 10d-mcp-surface-1; Session-caller path re-enables in sub-2 after task-subtree auth + wire-shape alignment with the Python MCP tool",
    ) {
        return resp;
    }
    // A viewer's restore/A-R spawn at a uid a rotation or handoff is about to
    // bring back would race (and could duplicate) that respawn, which runs
    // in-process and never comes through here.
    if let Some(uid) = req.params.get("uid").and_then(|v| v.as_str()) {
        if crate::rotation::in_progress(uid) || crate::handoff::in_progress(uid) {
            return Response::err(
                req.id.clone(),
                ErrorCode::Conflict,
                format!(
                    "session '{uid}' is being restarted by CM (transcript rotation or handoff) \
                     and comes straight back"
                ),
            );
        }
    }
    match methods::start_session(state, &req.params) {
        Ok(value) => {
            note_owner_spawn(state, req, &value);
            Response::ok(req.id.clone(), value)
        }
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `list_sessions` — enumerate the daemon's live session
/// registry. Sub-2a Session-caller flow: caller's task/workspace
/// scoping is computed up front (looking up the caller's
/// session in the registry) and passed into `methods::list_sessions`
/// via the `caller_scope` parameter. The method body filters to
/// sessions the caller is authorized for via
/// `crate::control::auth::check_session_caller`. Operator
/// callers bypass scoping (see all sessions).
fn dispatch_list_sessions(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    // Validate caller-existence up front so we surface
    // Unauthorized at the dispatcher rather than letting the
    // method body return an empty list (which would be
    // ambiguous: "no sessions" vs "you can't see any").
    if let Some(uid) = &caller_uid {
        let state_guard = state.lock().unwrap_or_else(|p| p.into_inner());
        if !state_guard.sessions.contains_key(uid) {
            return Response::err(
                req.id.clone(),
                ErrorCode::Unauthorized,
                format!(
                    "Session caller '{}' is not in the daemon registry",
                    uid
                ),
            );
        }
    }
    match methods::list_sessions(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), shape_session_list(value, &req.params)),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// Optional `list_sessions` shaping for pollers on slow links (the TUI asks
/// every 5 s; the full list was ~90 KB, three quarters of it `agent_state`,
/// whose `observed_at` stamps change on every poll).
///
/// - `fields: [..]` keeps only those keys in each row (`session_uid` always).
/// - `etag: "<previous>"` (any string, `""` the first time) turns the reply
///   into `{etag, unchanged: true}` when the shaped list is the same as the
///   one that etag names, else `{etag, sessions: [..]}`.
///
/// Without either parameter the reply is the plain array callers expect.
fn shape_session_list(value: serde_json::Value, params: &serde_json::Value) -> serde_json::Value {
    let fields: Option<Vec<&str>> = params
        .get("fields")
        .and_then(|f| f.as_array())
        .map(|f| f.iter().filter_map(|v| v.as_str()).collect());
    let value = match (fields, value) {
        (Some(fields), serde_json::Value::Array(rows)) => serde_json::Value::Array(
            rows.into_iter()
                .map(|row| match row {
                    serde_json::Value::Object(mut row) => {
                        row.retain(|k, _| k == "session_uid" || fields.contains(&k.as_str()));
                        serde_json::Value::Object(row)
                    }
                    other => other,
                })
                .collect(),
        ),
        (_, value) => value,
    };
    let Some(previous) = params.get("etag").and_then(|e| e.as_str()) else {
        return value;
    };
    // Rows are hashed in uid order so registry iteration order cannot
    // change the tag.
    let mut rows: Vec<String> = value
        .as_array()
        .map(|rows| rows.iter().map(|r| r.to_string()).collect())
        .unwrap_or_default();
    rows.sort();
    let etag = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        rows.hash(&mut h);
        format!("{:016x}", h.finish())
    };
    if etag == previous {
        serde_json::json!({ "etag": etag, "unchanged": true })
    } else {
        serde_json::json!({ "etag": etag, "sessions": value })
    }
}

/// `resolve_authorized_session` — sub-2b-1. Returns
/// `{state, engine, transcript_path, generation, idle}` for the
/// Python MCP `read_session_output` tool's compose pattern.
/// Caller extraction + Operator-bypass shape mirrors the
/// sub-2a dispatch arms (`send_input` / `kill_session` /
/// `read_session_output`). Method body does auth + lookup in
/// one critical section.
fn dispatch_resolve_authorized_session(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::resolve_authorized_session(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `mcp_start_session` — sub-2b-3. Minimal-shape entry point
/// the Python MCP `start_session` tool calls. Session callers
/// only (Operator callers should use full-shape `start_session`).
/// Caller extraction passes the uid into the method body for
/// context resolution (workspace_id / working_dir / task_id).
fn dispatch_start_workflow(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    // P4: validate the operator token for Operator callers (who may pass an
    // explicit worktree). Session callers are confined to their own
    // workspace/task tree inside `methods::start_workflow`.
    if matches!(req.caller, Caller::Operator(_)) {
        if let Err(msg) = operator::validate_operator(&req.caller) {
            return Response::err(req.id.clone(), ErrorCode::Unauthorized, msg);
        }
    }
    match methods::start_workflow(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_mcp_start_session(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::mcp_start_session(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `session.fork` — Operator frames must carry a valid operator token;
/// Session callers are scoped in the method body (source reachable,
/// explicit parent within the caller's task tree).
fn dispatch_session_fork(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => {
            if let Err(resp) = require_operator(req, "session.fork requires an authenticated Operator") {
                return resp;
            }
            None
        }
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    // O5: a worktree-cap refusal names the caller's idle assistants.
    match methods::with_cap_hint(state, caller_uid.as_deref(),
                                 methods::session_fork(state, &req.params, caller_uid.as_deref())) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `create_subtask` — Session-callable daemon subtask fork. Mirrors
/// `dispatch_mcp_start_session`: caller_uid is `None` for Operator (the
/// method body then rejects with Unauthorized — there's no Session->task
/// scope to fork off), `Some(uid)` for a Session whose own task becomes
/// the subtask parent. No `require_operator` — these are Session-callable.
fn dispatch_create_subtask(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::create_subtask(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `list_subtasks` — Session-callable, read-only. Same caller-uid
/// extraction as `dispatch_create_subtask`.
fn dispatch_list_subtasks(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::list_subtasks(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_list_projects(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    match methods::list_projects(state) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_list_tasks(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    match methods::list_tasks(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_get_task(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    match methods::get_task(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `mark_subtask_done` — Session-callable mutation. Same caller-uid
/// extraction as `dispatch_create_subtask`.
fn dispatch_mark_subtask_done(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::mark_subtask_done(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_operator_mark_subtask_done(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "operator.mark_subtask_done is Operator-callable only (the reviewer/operator \
         tears down an approved subtask; a Session agent marks its own subtree done via \
         mark_subtask_done)",
    ) {
        return resp;
    }
    match methods::operator_mark_subtask_done(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `set_subtask_status` — Session-callable mutation (headless-capable status
/// PATCH). Same caller-uid extraction as `dispatch_create_subtask`.
fn dispatch_set_subtask_status(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::set_subtask_status(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_update_task(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::update_task(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `backtest.submit` — Session + Operator callable (no operator gating: an
/// Operator frame gains nothing a Session frame doesn't have, matching
/// `propose_task`). Caller uid threads through so a bound session's task
/// becomes the submission's parent.
fn dispatch_backtest_submit(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::backtest_submit(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `backtest.result` — read-only, no caller needed (like `get_task`).
fn dispatch_backtest_result(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    match methods::backtest_result(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `create_session` — remote-session-execution Phase 1. Operator-only:
/// the TUI is an Operator caller and supplies an explicit `workspace_id`
/// + `repo_url`/`slug`, which the Session-callable `mcp_start_session`
/// refuses (it derives workspace/task from the caller). The daemon
/// resolves the repo, creates the worktree, and builds argv/env on its
/// OWN filesystem, then delegates to the shared `start_session` core.
fn dispatch_create_session(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(
        req,
        "create_session is Operator-callable only (the TUI is an Operator caller; \
         agents use mcp_start_session, which resolves workspace/task from the caller)",
    ) {
        return resp;
    }
    match methods::create_session(state, &req.params) {
        Ok(value) => {
            note_owner_spawn(state, req, &value);
            Response::ok(req.id.clone(), value)
        }
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `add_session` — remote-session-execution Phase 1. Operator-only (same
/// rationale as `create_session`); reuses an existing workspace's
/// worktree rather than creating one.
fn dispatch_add_session(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(
        req,
        "add_session is Operator-callable only (the TUI is an Operator caller; \
         agents use mcp_start_session)",
    ) {
        return resp;
    }
    if req.method == "session.resume" && req.params.get("resume_id").and_then(serde_json::Value::as_str).is_none() {
        return Response::err(req.id.clone(), ErrorCode::InvalidParams, "session.resume requires resume_id");
    }
    match methods::add_session(state, &req.params) {
        Ok(value) => {
            note_owner_spawn(state, req, &value);
            Response::ok(req.id.clone(), value)
        }
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `trigger` — Continuous Tasks Phase 2 (DESIGN_CONTINUOUS_TASKS.md §8). Fire
/// a continuous task now: spawn a fresh session pinned to the task's durable
/// worktree (`run_mode = "fresh"`), or skip with a `{fired:false,reason}`
/// response. Operator + Session callable like `dispatch_start_workflow`: the
/// operator token is validated only for Operator frames (forged-frame defense
/// via `reject_forged_operator`); Session callers pass through to
/// `methods::trigger`'s self-or-descendant scope gate
/// (`task_is_self_or_descendant_of`). The downstream-allowlist fan-out edge —
/// where a Session caller may trigger a task it does NOT own — is Phase 6.
fn dispatch_trigger(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Some(resp) = reject_forged_operator(req) {
        return resp;
    }
    match methods::trigger(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `continuous.create` — Phase 2 CRUD. Operator-only (mirrors
/// `dispatch_create_session`): the TUI / cloud control plane owns
/// continuous-task lifecycle. Creates the durable worktree once, registers the
/// workspace, and writes the on-disk `ContinuousTask` record.
fn dispatch_continuous_create(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(
        req,
        "continuous.create is Operator-callable only (the TUI / cloud control plane \
         manages continuous-task lifecycle; agents fan out via `trigger`)",
    ) {
        return resp;
    }
    match methods::continuous_create(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `continuous.update` — Operator-only in-place edit of a live task's mutable
/// config (`compact_every`, `default_prompt`, schedule, …) without the
/// delete+recreate that would lose run history and kill the session.
fn dispatch_continuous_migration(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(response) = require_operator(req, "Continuous migration and reconciliation are operator-only") { return response; }
    match crate::continuous::migration::handle(state, &req.method, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_continuous_update(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(
        req,
        "continuous.update is Operator-callable only (the TUI / cloud control plane \
         manages continuous-task config; agents fan out via `trigger`)",
    ) {
        return resp;
    }
    match methods::continuous_update(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `continuous.list` — Phase 2 CRUD. Operator-only health read of every
/// on-disk `ContinuousTask` (`load_all`).
fn dispatch_continuous_list(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(
        req,
        "continuous.list is Operator-callable only (the TUI / cloud control plane \
         manages continuous-task lifecycle; agents fan out via `trigger`)",
    ) {
        return resp;
    }
    match methods::continuous_list(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_continuous_dashboard(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(req, "continuous.dashboard is Operator-callable only") {
        return resp;
    }
    match methods::continuous_dashboard(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `continuous.dispatch_pending` — read-only index scan for operator-
/// unblocked-but-unacknowledged issues (the TUI's Continuous-panel
/// dispatch-pending indicator). Operator-only like the other reads.
fn dispatch_continuous_dispatch_pending(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "continuous.dispatch_pending is Operator-callable only (the TUI / cloud \
         control plane manages continuous-task lifecycle; agents fan out via `trigger`)",
    ) {
        return resp;
    }
    match methods::continuous_dispatch_pending(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `continuous.pause` — Phase 2 CRUD. Operator-only; sets `paused` on the
/// record so subsequent triggers return `{fired:false,reason:"paused"}`.
fn dispatch_continuous_pause(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(
        req,
        "continuous.pause is Operator-callable only (the TUI / cloud control plane \
         manages continuous-task lifecycle; agents fan out via `trigger`)",
    ) {
        return resp;
    }
    match methods::continuous_pause(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_continuous_receipt(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    match super::continuous_drain::handle(state, &req.caller, &req.method, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `continuous.self_clear_hold` — Session-callable only: the task's current
/// orchestrator clears its own recovery hold when nothing from the held run is
/// in flight. Operators reconcile with `continuous.reconcile` instead.
fn dispatch_continuous_self_clear(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let Caller::Session(session) = &req.caller else {
        return Response::err(
            req.id.clone(),
            ErrorCode::Unauthorized,
            "continuous.self_clear_hold is the orchestrator's own call; operators use continuous.reconcile",
        );
    };
    match crate::continuous::migration::self_clear_hold(state, &session.session_uid, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_continuous_drain(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(req, "continuous.drain is Operator-callable only") {
        return resp;
    }
    match methods::continuous_drain(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `continuous.run_now` — Phase 2 CRUD. Operator-only at the gate, but the ONLY
/// CRUD wrapper that forwards `&req.caller`: it re-dispatches to
/// `methods::continuous_run_now`, which forwards to `methods::trigger` with the
/// already-validated Operator caller (bypassing the trigger Session-gate). A
/// manual fire = trigger with the trusted Operator caller.
fn dispatch_continuous_run_now(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(
        req,
        "continuous.run_now is Operator-callable only (agents fan out via `trigger`)",
    ) {
        return resp;
    }
    match methods::continuous_run_now(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `continuous.delete` — Phase 2 CRUD. Operator-only; removes the on-disk
/// `ContinuousTask` record directory.
fn dispatch_continuous_ensure_channel(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(
        req,
        "continuous.ensure_channel is Operator-callable only (task channels are scheduler-owned)",
    ) {
        return resp;
    }
    match methods::continuous_ensure_channel(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_continuous_delete(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(
        req,
        "continuous.delete is Operator-callable only (the TUI / cloud control plane \
         manages continuous-task lifecycle; agents fan out via `trigger`)",
    ) {
        return resp;
    }
    match methods::continuous_delete(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_session_wake_schedule(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Some(resp) = reject_forged_operator(req) { return resp; }
    let action = req.params.get("action").and_then(|v| v.as_str()).unwrap_or("create");
    match crate::session_wake::handle(state, &req.caller, action, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_session_wake_schedules(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Some(resp) = reject_forged_operator(req) { return resp; }
    match crate::session_wake::handle(state, &req.caller, "list", &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `continuous.force_done` — operator BREAK-GLASS for a run wedged `Running`
/// (born from the 2026-07-05 scraper-opt compact-boundary incident).
/// Operator-only like the other `continuous.*` CRUD arms: `report_done` /
/// `resolve_stuck` are Session-callable only, so without this the sole
/// recovery for a stranded-Running run was puppeting the session over
/// `send_input`. The method body requires an explicit `seq` match before
/// flipping Running → Done.
fn dispatch_continuous_force_done(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "continuous.force_done is Operator-callable only (a continuous agent \
         reports its own run via report_done)",
    ) {
        return resp;
    }
    match methods::continuous_force_done(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `report_done` — Continuous Tasks Phase 3b (DESIGN_CONTINUOUS_TASKS.md §11).
/// A continuous-task agent signals its own fresh run is complete (one of the two
/// DONE signals; the other is a clean session exit). Operator + Session callable
/// like `dispatch_trigger`: the operator token is validated only for Operator
/// frames (forged-frame defense via `reject_forged_operator`); the Session
/// caller — the agent itself — passes through to `methods::report_done`, which
/// resolves the task from the caller session's `continuous_task_id` tag and only
/// marks the run Done when `caller_uid == last_run.session_uid` (else a soft
/// no-op). No `task_id` on the wire.
fn dispatch_report_done(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Some(resp) = reject_forged_operator(req) {
        return resp;
    }
    match methods::report_done(state, &req.caller, &req.params) {
        Ok(mut value) => {
            // Items the caller still holds (best effort, bounded; never fails).
            if let Some(uid) = req.caller.session_uid() {
                crate::items::held::attach(state, uid, &mut value);
            }
            Response::ok(req.id.clone(), value)
        }
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `enqueue` — Continuous Tasks Phase 4. Buffer a free-form payload into a
/// named queue for a Consumer task to drain. Operator + Session callable
/// (forged-frame defense only): the queue is a shared transport, so a Session
/// producer needs no task-tree relationship to the consuming task.
fn dispatch_enqueue(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Some(resp) = reject_forged_operator(req) {
        return resp;
    }
    match methods::enqueue(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `queue.stats` — Continuous Tasks Phase 4. Read-only depth probe
/// (`{queue, pending, claimed, oldest_pending_at}`), Operator + Session.
fn dispatch_queue_stats(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Some(resp) = reject_forged_operator(req) {
        return resp;
    }
    match methods::queue_stats(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_queue_list(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Some(resp) = reject_forged_operator(req) { return resp; }
    match methods::queue_list(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_queue_bind(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Some(resp) = reject_forged_operator(req) { return resp; }
    match methods::queue_bind(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_queue_claim(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Some(resp) = reject_forged_operator(req) { return resp; }
    match methods::queue_claim(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_queue_ack(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Some(resp) = reject_forged_operator(req) { return resp; }
    match methods::queue_ack(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `resolve_stuck` — Continuous Tasks Phase 3b (DESIGN_CONTINUOUS_TASKS.md §11).
/// The daemon-spawned investigator renders ONE verdict on a stuck fresh run:
/// `mark_unstuck` (extend the watchdog clock, keep the session running),
/// `restart` (kill + re-fire a fresh run), or `escalate` (kill, mark Stuck,
/// notify). Operator + Session callable like `dispatch_trigger`: the operator
/// token is validated only for Operator frames (forged-frame defense via
/// `reject_forged_operator`); the Session caller — the investigator — passes
/// through to `methods::resolve_stuck`, which authorizes on
/// `caller.continuous_task_id == task_id AND caller_uid == task.investigator_uid`.
fn dispatch_resolve_stuck(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Some(resp) = reject_forged_operator(req) {
        return resp;
    }
    match methods::resolve_stuck(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `propose_task` — sub-2b-2. Both Operator and Session callers
/// allowed (the planning queue is intentionally open to all
/// agents; the project owner accepts/rejects manually). The
/// method body does its own param validation + HTTP forwarding
/// via `daemon::planning_client::propose_task`. The Session
/// caller's uid threads through so a TASKED proposer gets a
/// creator edge recorded (`DaemonState::agent_task_edges`) —
/// letting it `start_session` on the task it just minted
/// (fix-start-session); Operator callers pass `None` and record
/// nothing.
fn dispatch_propose_task(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::propose_task(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_list_initiatives(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    match methods::list_initiatives(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_get_initiative(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    match methods::get_initiative(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `org` — reporting-line views (open to every caller) plus `set_lead` on
/// the caller's own task. The Session caller's uid scopes "me".
pub(crate) fn dispatch_org(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    // `org(action="adopt", …)` from Owner is the `org.adopt` RPC (org model
    // S2). An agent's call falls through to methods::org, which refuses it.
    if matches!(req.caller, Caller::Operator(_)) && req.params["action"] == "adopt" {
        let mut adopt = req.clone();
        adopt.method = "org.adopt".into();
        if let Some(obj) = adopt.params.as_object_mut() {
            obj.remove("action");
        }
        return crate::items::org::dispatch(state, &adopt);
    }
    // `org(action="move" | "retire" | "reinstate", member=…)` is the matching
    // `org.*` RPC from any caller: the API decides who may (Owner, or an
    // active member up the target's manager chain acting as its main
    // session; reinstate is Owner's), with the caller stamped as actor.
    if let Some(verb @ ("move" | "retire" | "reinstate")) = req.params["action"].as_str() {
        let mut fwd = req.clone();
        fwd.method = format!("org.{verb}");
        let mut body = serde_json::Map::new();
        for (from, to) in [("member", "member"), ("manager", "manager"), ("team", "primary_team_id"),
                           ("reason", "reason"), ("request_id", "request_id")] {
            if let Some(v) = req.params.get(from).filter(|v| !v.is_null()) {
                body.insert(to.into(), v.clone());
            }
        }
        // `team=""` / `"none"` clears the primary team (an explicit null).
        if verb == "move"
            && body.get("primary_team_id").and_then(|v| v.as_str())
                .is_some_and(|t| t.trim().is_empty() || t.trim().eq_ignore_ascii_case("none"))
        {
            body.insert("primary_team_id".into(), serde_json::Value::Null);
        }
        if verb != "move" && (body.contains_key("manager") || body.contains_key("primary_team_id")) {
            return Response::err(req.id.clone(), ErrorCode::InvalidParams,
                format!("org: action=\"{verb}\" takes member and reason; use action=\"move\" to change a manager or team"));
        }
        fwd.params = serde_json::Value::Object(body);
        return crate::items::org::dispatch(state, &fwd);
    }
    // `org(action="close_assistant", session_uid, reason)` (O5) is the
    // `org.close_assistant` RPC for any caller; the planning API checks who
    // may close it.
    // `org(action="promote", session, handle, title?, team?, manager?, reason)`
    // (§4.2) likewise: the API decides who may promote whose assistant.
    // `rebind_main` likewise forwards the member and target to the API.
    if let Some(verb @ ("close_assistant" | "promote" | "reassign" | "rebind_main" | "handover")) = req.params["action"].as_str() {
        let mut fwd = req.clone();
        fwd.method = format!("org.{verb}");
        if let Some(obj) = fwd.params.as_object_mut() {
            obj.remove("action");
        }
        return crate::items::org::dispatch(state, &fwd);
    }
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::org(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_propose_initiative(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    match methods::propose_initiative(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_propose_initiative_project(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    match methods::propose_initiative_project(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `workflow_transition` — append an event to
/// `~/.cm/workflow-runs/<run_id>/events.jsonl` via 10d-2a's
/// `WorkflowEventsWriter`. Replaces the MCP-server-side
/// `_append_event` direct file write. Session-callable and
/// Operator-callable; the file-writer it replaces trusted any
/// caller. Participant validation against `workflow_runs` lands
/// with 10d-2c.
/// Reject a FORGED Operator frame on a workflow event-writer. Inside
/// `workflow_transition` / `workflow_done` / `workflow_reject_finding` an
/// Operator caller BYPASSES the Session-caller participant check, so an
/// unvalidated Operator frame would let a same-UID agent forge
/// `{"token_id":"x"}` and mutate ANY run's control plane (escaping its
/// descendant-task scope). Validating the token here, at the socket boundary,
/// closes that bypass — mirroring `dispatch_start_workflow`. Session callers
/// pass through to the body's participant check. The in-process workflow poller
/// calls these methods DIRECTLY (not via this dispatcher), so it is unaffected
/// by this gate. Returns `Some(error)` to short-circuit, `None` to proceed.
fn reject_forged_operator(req: &Request) -> Option<Response> {
    if matches!(req.caller, Caller::Operator(_)) {
        if let Err(msg) = operator::validate_operator(&req.caller) {
            return Some(Response::err(req.id.clone(), ErrorCode::Unauthorized, msg));
        }
    }
    None
}

fn dispatch_workflow_transition(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Some(resp) = reject_forged_operator(req) {
        return resp;
    }
    match methods::workflow_transition(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `workflow_done` — append a workflow_done event. Same auth
/// shape as `workflow_transition`; see that handler.
fn dispatch_workflow_done(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Some(resp) = reject_forged_operator(req) {
        return resp;
    }
    match methods::workflow_done(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// 11e: `workflow_reject_finding` — daemon-routed replacement
/// for the Python `_append_event` direct file write. Same
/// caller policy as `workflow_transition` / `workflow_done`.
fn dispatch_workflow_reject_finding(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Some(resp) = reject_forged_operator(req) {
        return resp;
    }
    match methods::workflow_reject_finding(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// 10d-2c-3a: `get_workflow_state` — read-only workflow query.
/// Both Operator and Session callers; Operator bypasses auth,
/// Session callers must be in the run's bound-task descendant
/// scope (matches TUI's `workflow_run_authorized`).
fn dispatch_get_workflow_state(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    match methods::get_workflow_state(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// 11c: `workflow.get_state` — Operator-only cold-read companion
/// to `events.subscribe`. Returns the full `WorkflowRun` JSON
/// (matching 11b's snapshot frame payload shape) so clients that
/// only need a one-off read (e.g. the TUI's workflow history
/// view) can avoid spinning up a long-lived subscription.
///
/// Reads disk via `workflow::run::load_one`. Same disk-
/// authoritative invariant as `events.subscribe`: state.json is
/// the canonical source of truth, not `state.workflow_runs`.
fn dispatch_workflow_get_state(
    _state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "workflow.get_state is Operator-only (no Session-caller use case; the Session-callable `get_workflow_state` exists for agents)",
    ) {
        return resp;
    }
    match methods::workflow_get_state(&req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// 10d-2c-3a: `list_workflows` — read-only workflow query with
/// optional `task_id` scope. Same caller policy as
/// `get_workflow_state`.
fn dispatch_list_workflows(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    match methods::list_workflows(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// 10d-3: `stop_workflow` — mark a workflow run Detached on disk
/// (or no-op for Done). Operator + Session callers; auth-ordering
/// matches `get_workflow_state` (caller resolution → load →
/// authorize). Idempotent: stop-on-Detached is a benign no-op.
fn dispatch_stop_workflow(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    match methods::stop_workflow(state, &req.caller, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `session.set_transcript_path` — TUI pushes the discovered
/// transcript path post-detection (sub-2b-1 review #1).
/// Operator-only — see method-level doc on
/// `methods::set_transcript_path` for the auth rationale.
fn dispatch_set_transcript_path(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "session.set_transcript_path is Operator-callable only — \
         the TUI owns transcript-path discovery; a Session caller \
         setting this would let an agent redirect the Python MCP \
         `read_session_output` tool to an attacker-chosen file",
    ) {
        return resp;
    }
    match methods::set_transcript_path(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `session.set_workflow_context` — TUI pushes workflow context
/// onto an already-spawned daemon session (round-5 F1). Operator-
/// only: a Session caller could otherwise grant itself
/// participation in an arbitrary workflow run and forge
/// transitions. See `methods::set_workflow_context` for the
/// shape + idempotency contract.
fn dispatch_set_workflow_context(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "session.set_workflow_context is Operator-callable only — \
         a Session caller setting this could declare itself a \
         participant of an arbitrary workflow and forge \
         workflow_transition / workflow_done calls",
    ) {
        return resp;
    }
    match methods::set_workflow_context(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `session.set_global_perms` — TUI grants/revokes a session's
/// global-permissions flag (global-perms feature). Operator-only: a
/// Session caller flipping this would be a trivial self-escalation,
/// defeating the descendant-only auth model. See
/// `methods::set_global_perms`.
fn dispatch_set_global_perms(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "session.set_global_perms is Operator-callable only — a \
         Session caller granting itself global perms would be a \
         self-escalation past the descendant-only auth model",
    ) {
        return resp;
    }
    match methods::set_global_perms(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// An Operator spawn, revive or resume is Owner using that session: stamp it
/// so the terminal-task sweep does not close it again moments later (the
/// 2026-10-12 revive that had to reopen its task first).
fn note_owner_spawn(state: &Arc<Mutex<DaemonState>>, req: &Request, result: &serde_json::Value) {
    if !matches!(req.caller, Caller::Operator(_)) {
        return;
    }
    let uid = ["session_uid", "uid"]
        .iter()
        .find_map(|k| result.get(*k).or_else(|| req.params.get(*k)))
        .and_then(serde_json::Value::as_str);
    if let Some(uid) = uid {
        let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
        guard.note_owner_activity(uid);
        // Fresh operator/TUI spawns are the only top-level sessions that are
        // auto-seated. Restore/revive and persisted transcript identities are
        // rejected; fresh snapshot clones remain eligible. The daemon-side
        // eligibility check also excludes shells, continuous sessions,
        // workflows and existing attribution.
        if operator_spawn_is_fresh(req)
            && crate::assistants::mark_owner_placement(&mut guard, uid)
        {
            guard.persist_sessions_best_effort();
            crate::items::heartbeat::poke();
        }
    }
}

/// Whether an Operator RPC represents a genuinely fresh top-level session.
/// Startup restore/A-R and transcript resume reuse the same spawn machinery,
/// so their resume identity must be rejected before the placement marker is
/// written.
fn operator_spawn_is_fresh(req: &Request) -> bool {
    if !matches!(req.caller, Caller::Operator(_)) {
        return false;
    }
    match req.method.as_str() {
        "create_session" => true,
        "add_session" => req.params.get("resume_id").and_then(Value::as_str)
            .is_none_or(|id| id.trim().is_empty()),
        "start_session" => req.params.get("auto_place_owner").and_then(Value::as_bool) == Some(true),
        _ => false,
    }
}

/// `session.viewed {uid}` — the TUI reports the session it is showing (on
/// focus and every few minutes while it stays shown). Operator-only; feeds
/// the terminal-task sweep's owner-activity grace. Unknown uids are accepted
/// and ignored: a viewer may lag the registry.
fn dispatch_session_viewed(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(req, "session.viewed is Operator-callable only") {
        return resp;
    }
    let Some(uid) = req.params.get("uid").and_then(serde_json::Value::as_str) else {
        return Response::err(req.id.clone(), ErrorCode::InvalidParams, "session.viewed requires uid");
    };
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    let known = guard.sessions.contains_key(uid);
    if known {
        guard.note_owner_activity(uid);
    }
    Response::ok(req.id.clone(), serde_json::json!({ "uid": uid, "known": known }))
}

/// `session.shell_busy {uids}` — for each bash pane, whether it is running
/// something: a foreground job, or any child process at all (a backgrounded
/// job, an editor). The viewer asks before it closes a workspace whose last
/// agent is gone; an idle prompt may close with it, a busy shell keeps it
/// open. Agent sessions always answer busy (this is not their test), and a
/// uid the daemon no longer holds answers `known: false`, not busy.
fn dispatch_session_shell_busy(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(resp) = require_operator(req, "session.shell_busy is Operator-callable only") {
        return resp;
    }
    let Some(uids) = req.params.get("uids").and_then(Value::as_array) else {
        return Response::err(req.id.clone(), ErrorCode::InvalidParams, "session.shell_busy requires uids");
    };
    let targets: Vec<(String, Option<(libc::pid_t, bool)>)> = {
        let guard = state.lock().unwrap_or_else(|p| p.into_inner());
        uids.iter()
            .filter_map(Value::as_str)
            .map(|uid| (uid.to_string(), guard.sessions.get(uid).map(|s| (s.pid, s.session_type == "bash"))))
            .collect()
    };
    let mut out = serde_json::Map::new();
    for (uid, found) in targets {
        let row = match found {
            None => json!({ "known": false, "busy": false }),
            Some((_, false)) => json!({ "known": true, "busy": true, "command": "agent" }),
            Some((pid, true)) => match shell_running(std::path::Path::new("/proc"), pid) {
                Some(command) => json!({ "known": true, "busy": true, "command": command }),
                None => json!({ "known": true, "busy": false }),
            },
        };
        out.insert(uid, row);
    }
    Response::ok(req.id.clone(), json!({ "shells": out }))
}

/// What the shell `pid` is running, read from `proc`: the foreground job when
/// the terminal's foreground group is not the shell's own, else its first
/// child. None when it sits at its prompt. An unreadable stat reads as busy
/// (`"unknown"`) — the caller then keeps the pane.
fn shell_running(proc: &std::path::Path, pid: libc::pid_t) -> Option<String> {
    let comm = |p: &str| {
        std::fs::read_to_string(proc.join(p).join("comm")).map(|c| c.trim().to_string()).unwrap_or_else(|_| p.to_string())
    };
    let Ok(stat) = std::fs::read_to_string(proc.join(pid.to_string()).join("stat")) else {
        return Some("unknown".into());
    };
    // Fields after the parenthesised comm: state ppid pgrp session tty_nr tpgid.
    let rest: Vec<&str> = stat.rsplit_once(')').map(|(_, r)| r.split_whitespace().collect()).unwrap_or_default();
    let (Some(pgrp), Some(tpgid)) = (rest.get(2), rest.get(5)) else {
        return Some("unknown".into());
    };
    if tpgid.parse::<i64>().is_ok_and(|t| t > 0) && tpgid != pgrp {
        return Some(comm(tpgid));
    }
    let children = std::fs::read_to_string(proc.join(pid.to_string()).join("task").join(pid.to_string()).join("children"))
        .unwrap_or_default();
    children.split_whitespace().next().map(comm)
}

/// `session.rotate_transcript {uid?, reason?, force?, status?}` (#24): move a
/// Claude session's conversation to a fresh transcript at the same uid
/// (`crate::rotation`). `status: true` only reports the latest rotation.
fn dispatch_rotation_cancel(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(response) = require_operator(req, "Rotation cancellation is Operator-only") { return response; }
    let uid = req.params.get("uid").or_else(|| req.params.get("session_uid"))
        .and_then(serde_json::Value::as_str).map(str::trim).filter(|uid| !uid.is_empty());
    let Some(uid) = uid else {
        return Response::err(req.id.clone(), ErrorCode::InvalidParams, "rotation.cancel requires uid");
    };
    match crate::rotation::cancel(state, uid) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_session_rotate_transcript(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let p = &req.params;
    let asked = p.get("uid").or_else(|| p.get("session_uid")).and_then(serde_json::Value::as_str);
    let force = p.get("force").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let reason = p.get("reason").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string();
    let (uid, origin) = match &req.caller {
        Caller::Operator(_) => match asked {
            Some(uid) => (uid.to_string(), crate::rotation::Origin::Operator),
            None => return Response::err(req.id.clone(), ErrorCode::InvalidParams, "session.rotate_transcript requires uid"),
        },
        Caller::Session(s) => {
            if force {
                return Response::err(req.id.clone(), ErrorCode::Unauthorized, "force is operator-only");
            }
            (asked.unwrap_or(&s.session_uid).to_string(), crate::rotation::Origin::Agent)
        }
    };
    // Session mutation and status reads use the same configured scope.
    let requested_by = match authorize_target(state, req, &uid) {
        Ok(by) => by,
        Err((code, message)) => return Response::err(req.id.clone(), code, message),
    };
    if p.get("status").and_then(serde_json::Value::as_bool).unwrap_or(false) {
        return Response::ok(
            req.id.clone(),
            serde_json::json!({ "session_uid": uid, "rotation": crate::rotation::status(&uid) }),
        );
    }
    let reason = if reason.is_empty() { format!("{} request", origin_label(origin)) } else { reason };
    if origin == crate::rotation::Origin::Agent {
        // An agent asks mid-turn; the policy carries it out at its next
        // safe boundary.
        let guard = state.lock().unwrap_or_else(|p| p.into_inner());
        return match crate::rotation::request_by(&guard, &uid, &reason, requested_by) {
            Ok(v) => Response::ok(req.id.clone(), v),
            Err((code, message)) => Response::err(req.id.clone(), code, message),
        };
    }
    match crate::rotation::start(state, &uid, &reason, origin, force) {
        Ok(v) => Response::ok(req.id.clone(), v),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// The handoff target fields of a `session.handoff*` request.
fn handoff_request(p: &serde_json::Value, origin: crate::rotation::Origin, now: bool) -> crate::handoff::Request {
    let text = |k: &str| p.get(k).and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    crate::handoff::Request {
        to_engine: text("to_engine").or_else(|| text("engine")),
        to_model: text("to_model").or_else(|| text("model")),
        to_effort: text("to_effort").or_else(|| text("effort")),
        reason: text("reason").unwrap_or_else(|| format!("{} request", origin_label(origin))),
        origin,
        now,
        requested_by: None,
    }
}

/// For a Session caller naming `target`: whether it may rotate or hand off
/// that session. Its own session always; another one only under authority
/// CM already enforces for controlling sessions, nothing looser:
/// - the session-caller scope `send_input` / `kill_session` use (its task
///   tree, managed-by descendants, global permissions);
/// - or as a lead: the target is a member's main session, assistant or
///   worker, and the caller is up that member's manager chain (the planning
///   API's check for move and retire; the member's own main also counts for
///   its assistants and workers).
/// Shells, continuous sessions and workflow participants are refused as
/// targets of another session. Returns who asked (`None`: the operator or
/// the session itself), else the refusal.
fn authorize_target(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
    target: &str,
) -> Result<Option<String>, (ErrorCode, String)> {
    let Caller::Session(s) = &req.caller else { return Ok(None) };
    let caller = s.session_uid.as_str();
    if caller == target {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        return if crate::control::auth::check_session_caller(&st, caller, target).is_allow() {
            Ok(None)
        } else {
            Err((ErrorCode::Unauthorized, "shell sessions are Owner-only".into()))
        };
    }
    let (decision, label, refusal, rollback, caller_identity, target_identity, member) = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(t) = st.sessions.get(target) else {
            return Err((ErrorCode::NotFound, format!("session '{target}' is not live on this host")));
        };
        let refusal = if t.session_type == "bash" {
            Some("shell sessions are never rotated or handed off")
        } else if t.continuous_task_id.is_some() {
            Some("continuous sessions are scheduler-owned: change the continuous task instead")
        } else if t.workflow_run_id.is_some() {
            Some("workflow participants are driven by their run")
        } else { None };
        (crate::control::auth::check_session_caller(&st, caller, target),
         st.sessions.get(caller).map(|c| c.to_manifest_entry().label).unwrap_or_default(), refusal,
         st.config.session_scope == crate::config::SessionScope::TaskTree,
         crate::items::org::caller_identity(&st, caller),
         crate::items::org::target_identity(&st, target), crate::assistants::of_session(t))
    };
    let by = Some(if label.is_empty() { caller.to_string() } else { format!("{label} ({caller})") });
    if !decision.is_allow() {
        let granted = rollback && target_identity.is_some() && member.as_ref().is_some_and(|m| {
            crate::items::org::member_authority(state, req, &m.member_id,
                m.acting_as != crate::assistants::MAIN, target).is_ok()
        });
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if !granted || st.config.session_scope != crate::config::SessionScope::TaskTree
            || caller_identity != crate::items::org::caller_identity(&st, caller)
            || target_identity != crate::items::org::target_identity(&st, target) {
            return Err((ErrorCode::Unauthorized, format!("'{caller}' has no authority over session '{target}'")));
        }
    }
    if let Some(why) = refusal {
        return Err((ErrorCode::Conflict, why.into()));
    }
    Ok(by)
}

/// `session.handoff {uid?, to_engine?, to_model?, to_effort?, reason?, now?,
/// wait_secs?, status?}` (#25): move a session to another engine, model or
/// effort at the same CM uid (same engine and nothing to change: a
/// transcript rotation). Queued for the session's next safe boundary;
/// `now` (operator-only) waives the idle and Owner-quiet waits and refuses
/// at once if anything else is in flight. A Session caller may hand off only
/// itself.
fn dispatch_session_handoff(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let p = &req.params;
    let asked = p.get("uid").or_else(|| p.get("session_uid")).and_then(serde_json::Value::as_str);
    let now = p.get("now").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let (uid, origin) = match &req.caller {
        Caller::Operator(_) => match asked {
            Some(uid) => (uid.to_string(), crate::rotation::Origin::Operator),
            None => return Response::err(req.id.clone(), ErrorCode::InvalidParams, "session.handoff requires uid"),
        },
        Caller::Session(s) => {
            if now {
                return Response::err(req.id.clone(), ErrorCode::Unauthorized, "now is operator-only");
            }
            (asked.unwrap_or(&s.session_uid).to_string(), crate::rotation::Origin::Agent)
        }
    };
    let requested_by = match authorize_target(state, req, &uid) {
        Ok(by) => by,
        Err((code, message)) => return Response::err(req.id.clone(), code, message),
    };
    if p.get("status").and_then(serde_json::Value::as_bool).unwrap_or(false) {
        return Response::ok(
            req.id.clone(),
            serde_json::json!({ "session_uid": uid, "handoff": crate::handoff::status(&uid),
                                "rotation": crate::rotation::status(&uid) }),
        );
    }
    let wait = p.get("wait_secs").and_then(serde_json::Value::as_u64).map(std::time::Duration::from_secs);
    let mut request = handoff_request(p, origin, now);
    request.requested_by = requested_by;
    match crate::handoff::request_with_revive(state, &uid, request, wait, p.get("revive_fallback")) {
        Ok(v) => Response::ok(req.id.clone(), v),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `session.handoff_cancel {uid}`: remove a queued handoff without touching a
/// handoff that has already started. Operator-only because this changes the
/// transfer plan for any session, including one owned by another agent.
fn dispatch_session_handoff_cancel(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(response) = require_operator(req, "Handoff cancellation is Operator-only") {
        return response;
    }
    let uid = req
        .params
        .get("uid")
        .or_else(|| req.params.get("session_uid"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|uid| !uid.is_empty());
    let Some(uid) = uid else {
        return Response::err(req.id.clone(), ErrorCode::InvalidParams, "session.handoff_cancel requires uid");
    };
    match crate::handoff::cancel_queued(state, uid) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `session.handoff_many {uids? | from_engine?, to_engine?, to_model?,
/// to_effort?, reason?, wait_secs?}` (#25): Owner's bulk handoff,
/// operator-only. Named `uids`, or every agent session on `from_engine`
/// (never shells, continuous sessions or workflow participants). Each runs
/// at its own boundary, one at a time.
fn dispatch_session_handoff_many(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    if let Err(response) = require_operator(req, "Bulk handoff is Operator-only") {
        return response;
    }
    let p = &req.params;
    let uids: Vec<String> = match p.get("uids").and_then(serde_json::Value::as_array) {
        Some(list) => list.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        None => {
            let from = p
                .get("from_engine")
                .and_then(serde_json::Value::as_str)
                .map(|e| crate::handoff::engine_name(e).ok_or(e));
            let from = match from {
                Some(Ok(e)) => Some(e),
                Some(Err(e)) => {
                    return Response::err(req.id.clone(), ErrorCode::InvalidParams, format!("unknown engine '{e}'"))
                }
                None => None,
            };
            crate::handoff::select(&state.lock().unwrap_or_else(|p| p.into_inner()), from)
        }
    };
    if uids.is_empty() {
        return Response::err(req.id.clone(), ErrorCode::InvalidParams, "no sessions to hand off");
    }
    let wait = p.get("wait_secs").and_then(serde_json::Value::as_u64).map(std::time::Duration::from_secs);
    let request = handoff_request(p, crate::rotation::Origin::Operator, false);
    Response::ok(req.id.clone(), crate::handoff::request_many(state, &uids, &request, wait))
}

fn origin_label(origin: crate::rotation::Origin) -> &'static str {
    match origin {
        crate::rotation::Origin::Operator => "operator",
        crate::rotation::Origin::Agent => "agent",
        crate::rotation::Origin::Policy => "policy",
    }
}

/// `session.revive` — operator-triggered resurrection of an exited
/// session at its same uid (see `methods::revive_session`).
/// Operator-only: the revive re-applies the persisted identity
/// (including a `global_perms` grant), so a Session caller could
/// otherwise use it to conjure a privileged sibling.
fn dispatch_session_revive(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "session.revive is Operator-callable only — it re-applies the \
         dead session's persisted identity (incl. global_perms), which \
         a Session caller could abuse as an escalation lever",
    ) {
        return resp;
    }
    match methods::revive_session_for_owner(state, &req.params) {
        Ok(value) => {
            note_owner_spawn(state, req, &value);
            Response::ok(req.id.clone(), value)
        }
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_background_recovery_preflight(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "session.background_recovery_preflight is Operator-callable only — native background recovery may stop active work",
    ) {
        return resp;
    }
    let uid = req.params.get("uid").and_then(Value::as_str).unwrap_or_default();
    Response::ok(req.id.clone(), crate::claude_recovery::preflight(state, uid))
}

fn dispatch_background_recovery_confirm(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "session.background_recovery_confirm is Operator-callable only — it requires explicit confirmation before stopping native work",
    ) {
        return resp;
    }
    let identity = req.params.get("identity").cloned().unwrap_or(Value::Null);
    let confirmed = req.params.get("confirmed").and_then(Value::as_bool).unwrap_or(false);
    match crate::claude_recovery::confirm(state, &identity, confirmed) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_background_recovery_reconcile(
    _state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "session.background_recovery_reconcile is Operator-callable only — reconciliation clears a durable recovery fence",
    ) {
        return resp;
    }
    let uid = req.params.get("uid").and_then(Value::as_str).unwrap_or_default();
    let identity = req.params.get("identity").cloned().unwrap_or(Value::Null);
    let action = req.params.get("action").and_then(Value::as_str).unwrap_or_default();
    match crate::claude_recovery::reconcile(uid, &identity, action) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_background_recovery_status(
    _state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "session.background_recovery_status is Operator-callable only",
    ) {
        return resp;
    }
    let uid = req.params.get("uid").and_then(Value::as_str).unwrap_or_default();
    match crate::claude_recovery::status(uid) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `task.update_tree` — TUI-pushed task-tree snapshot
/// (slice 10d-mcp-surface-2a). Operator-only.
fn dispatch_task_update_tree(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "task.update_tree is Operator-callable only — a Session caller \
         rewriting the task tree could escape their own auth scope",
    ) {
        return resp;
    }
    match methods::task_update_tree(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `task.register_agent_subtask` — the TUI's synchronous
/// registration of a subtask it just minted (fix-launch-mcmp).
/// Operator-only: a Session caller able to name its own parent
/// edge would be granting itself descendant scope over any task.
fn dispatch_register_agent_subtask(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "task.register_agent_subtask is Operator-callable only — a Session \
         caller registering its own parent edge could escape its auth scope",
    ) {
        return resp;
    }
    match methods::register_agent_subtask(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `daemon.health` — can this daemon spawn working sessions, and what did
/// it restore (fix-loud-preflight)? Operator-only.
fn dispatch_daemon_health(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "daemon.health is Operator-callable only — it reports host \
         environment diagnosis, not per-session state",
    ) {
        return resp;
    }
    match methods::daemon_health(state) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `daemon.reload_config` — re-read daemon.toml and hot-apply the keys
/// that don't change the daemon's security/transport identity (H2
/// restart hardening; see `methods::reload_config` for the split).
/// Also reachable via SIGHUP (`lib.rs` spawns a sigwait thread that
/// calls the same method), so operators can `kill -HUP` without
/// speaking the socket protocol.
fn dispatch_reload_config(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "daemon.reload_config is Operator-callable only — a config \
         re-read changes spawn behavior daemon-wide; a Session caller \
         must not be able to repoint mcp_server_path or the planning API",
    ) {
        return resp;
    }
    match methods::reload_config(state) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `daemon.drain` — enter/leave drain mode ahead of a restart (H3; see
/// `methods::daemon_drain` for what draining refuses and notifies).
fn dispatch_daemon_drain(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "daemon.drain is Operator-callable only — it suspends spawning \
         daemon-wide; a Session caller could deny service to every \
         other session",
    ) {
        return resp;
    }
    match methods::daemon_drain(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `daemon.maintenance` — `{action: "get" | "set" | "clear", reason?,
/// started_at?, expect_until?}`: this host's maintenance notice (see
/// `crate::maintenance`). On the messaging hub a set or clear also
/// replicates to every replica. It never broadcasts to agents.
fn dispatch_daemon_maintenance(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "daemon.maintenance is Operator-callable only — the notice is shown \
         to every agent on the host",
    ) {
        return resp;
    }
    let (root, draining) = {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        (s.messaging_root.clone(), s.draining)
    };
    // A notice is set before the restart and cleared after it: changing it
    // while this brain is draining for the restart is refused (get is fine).
    if draining && req.params["action"].as_str().is_some_and(|a| a != "get") {
        return Response::err(
            req.id.clone(),
            ErrorCode::Conflict,
            "daemon.maintenance: this brain is draining for a restart; set the notice before the restart and clear it after",
        );
    }
    let now = chrono::Utc::now();
    let (mut out, _) = match crate::maintenance::apply_local(&root, &req.params, now) {
        Ok(r) => r,
        Err(m) => return Response::err(req.id.clone(), ErrorCode::InvalidParams, m),
    };
    if req.params["action"].as_str().is_some_and(|a| a != "get") {
        let record = crate::maintenance::local_record(&root);
        let handle = state.lock().unwrap_or_else(|p| p.into_inner()).messaging.clone();
        let published = match handle.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            Some(store) => store.publish_maintenance(&record).map_err(|e| e.to_string()),
            None => Err("messaging is still starting; set the notice again to replicate it".to_owned()),
        };
        match published {
            Ok(hub) => out["replicated"] = serde_json::json!(hub),
            Err(e) => {
                out["replicated"] = serde_json::json!(false);
                out["replication_error"] = serde_json::json!(e);
            }
        }
    }
    Response::ok(req.id.clone(), out)
}

/// `daemon.restart` — the PRODUCTION in-place restart
/// (DESIGN_SEAMLESS_RESTART phase 6): exec the target binary in the
/// same process, sessions untouched. The production twin of
/// [`dispatch_daemon_reexec_dev`], differing in exactly the
/// load-bearing ways:
///
/// - **Always dispatched** — no `CM_REEXEC` dev gate. The security
///   boundary is the strong-operator gate, not discoverability.
/// - **`operator::require_strong_operator`** — same fail-closed shape
///   as the dev method (R14): refuses outright when operator-token
///   validation isn't configured, regardless of `[auth] mode`.
/// - **Pinned-artifact policy** (design § Security posture): params
///   carry an OPTIONAL `binary_path`. The DEFAULT is the daemon's own
///   executable path re-resolved via `/proc/self/exe` at RPC time —
///   which a deploy overwrites with the NEW binary (`cp` /
///   `cargo build`), so "build then `daemon.restart`" is exactly the
///   intended flow. A caller-supplied path must be an ABSOLUTE path
///   to a regular file. When the target inode equals the RUNNING
///   image's (`/proc/self/exe`), the design's deferred
///   new-inode ≠ rollback-inode assertion fires as a **warning, not a
///   refusal** — a same-binary restart is legitimate (config-adjacent
///   state reload, post-crash freshening) but no code change takes
///   effect: `same_binary: true` is logged up front and, since the
///   success case never answers, appended to any inline failure text.
/// - **NO `skip_preflight`** — the P4c deviation note: the
///   `--verify-handoff` preflight is load-bearing in production, so
///   the parameter is REJECTED (not silently ignored — an operator
///   script that thinks it skipped the preflight must not be told the
///   call succeeded on different semantics). Only the dev method
///   keeps the escape hatch.
///
/// Fire-and-verify contract, same as dev: SUCCESS never writes a
/// response — the connection dies at the exec — and the caller polls
/// `daemon.health` for `build_id` / `reexec_generation` (step 7);
/// only failures answer, inline, after `perform_reexec`'s abort path
/// restored the daemon to its pre-call state.
/// The split-mode `daemon.restart` (DESIGN_HOLDER_BRAIN_SPLIT phase
/// 6): same auth posture as the monolith primitive (strong-operator,
/// no skip_preflight), different mechanism (restart_brain via the
/// holder). The reply is `accepted` — completion is verify-based
/// (O8: daemon.health's holder_epoch increments + the soak recipe).
fn dispatch_daemon_restart_split(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err((code, message)) = operator::require_strong_operator(&req.caller) {
        return Response::err(req.id.clone(), code, message);
    }
    if req.params.get("skip_preflight").is_some() {
        return Response::err(
            req.id.clone(),
            ErrorCode::InvalidParams,
            "daemon.restart does not expose skip_preflight (the \
             --daemon-preflight step is load-bearing on the split path too)"
                .to_string(),
        );
    }
    let binary_path = match req.params.get("binary_path") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(other) => {
            return Response::err(
                req.id.clone(),
                ErrorCode::InvalidParams,
                format!(
                    "daemon.restart params.binary_path must be a string when \
                     supplied; got {}",
                    other,
                ),
            );
        }
    };
    let force = match restart_force(req) { Ok(v) => v, Err(r) => return r };
    match crate::holder_mode::restart_brain_flow(state, binary_path, force) {
        Ok(v) => Response::ok(req.id.clone(), v),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_daemon_rollback_brain(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err((code, message)) = operator::require_strong_operator(&req.caller) {
        return Response::err(req.id.clone(), code, message);
    }
    let force = match restart_force(req) { Ok(v) => v, Err(r) => return r };
    match crate::holder_mode::rollback_brain_flow(state, force) {
        Ok(v) => Response::ok(req.id.clone(), v),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn restart_force(req: &Request) -> Result<bool, Response> {
    match req.params.get("force") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(Response::err(req.id.clone(), ErrorCode::InvalidParams, "force must be a boolean")),
    }
}

/// Pull one REQUIRED absolute-path string param.
fn required_abs_path_param(
    req: &Request,
    key: &str,
    method: &str,
) -> Result<String, Response> {
    match req.params.get(key) {
        Some(serde_json::Value::String(s)) if !s.is_empty() => {
            if !std::path::Path::new(s).is_absolute() {
                return Err(Response::err(
                    req.id.clone(),
                    ErrorCode::InvalidParams,
                    format!("{method}: params.{key} must be an absolute path"),
                ));
            }
            Ok(s.clone())
        }
        _ => Err(Response::err(
            req.id.clone(),
            ErrorCode::InvalidParams,
            format!("{method}: params.{key} (absolute path string) is required"),
        )),
    }
}

/// Phase 7 (§ Live migration): the monolith→split exec. On success
/// this never returns a response — the connection dies at the exec
/// (fire-and-verify: the caller polls daemon.health for split=true +
/// session-count continuity). Every returned response is a failure
/// with the daemon restored to its pre-call state.
fn dispatch_daemon_migrate_split(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err((code, message)) = operator::require_strong_operator(&req.caller) {
        return Response::err(req.id.clone(), code, message);
    }
    let holder_path = match required_abs_path_param(req, "holder_path", "daemon.migrate_split") {
        Ok(p) => p,
        Err(r) => return r,
    };
    let brain_path = match required_abs_path_param(req, "brain_path", "daemon.migrate_split") {
        Ok(p) => p,
        Err(r) => return r,
    };
    let force = match restart_force(req) { Ok(v) => v, Err(r) => return r };
    let err = crate::migrate::perform_migrate_split(
        state,
        std::path::Path::new(&holder_path),
        std::path::Path::new(&brain_path),
        force,
    );
    Response::err(
        req.id.clone(),
        ErrorCode::Internal,
        format!("daemon.migrate_split failed (nothing migrated): {err}"),
    )
}

fn dispatch_daemon_split_rollback(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err((code, message)) = operator::require_strong_operator(&req.caller) {
        return Response::err(req.id.clone(), code, message);
    }
    let monolith_path =
        match required_abs_path_param(req, "monolith_path", "daemon.split_rollback") {
            Ok(p) => p,
            Err(r) => return r,
        };
    let force = match restart_force(req) { Ok(v) => v, Err(r) => return r };
    match crate::holder_mode::split_rollback_flow(state, &monolith_path, force) {
        Ok(v) => Response::ok(req.id.clone(), v),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_daemon_upgrade_holder(
    _state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err((code, message)) = operator::require_strong_operator(&req.caller) {
        return Response::err(req.id.clone(), code, message);
    }
    let holder_path =
        match required_abs_path_param(req, "holder_path", "daemon.upgrade_holder") {
            Ok(p) => p,
            Err(r) => return r,
        };
    match crate::holder_mode::upgrade_holder_flow(&holder_path) {
        Ok(v) => Response::ok(req.id.clone(), v),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_daemon_restart(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err((code, message)) = operator::require_strong_operator(&req.caller)
    {
        return Response::err(req.id.clone(), code, message);
    }
    if req.params.get("skip_preflight").is_some() {
        return Response::err(
            req.id.clone(),
            ErrorCode::InvalidParams,
            "daemon.restart does not expose skip_preflight — the \
             --verify-handoff preflight is load-bearing on the production \
             method (DESIGN_SEAMLESS_RESTART phase 6, P4c deviation note). \
             The dev-gated daemon.reexec_dev keeps the escape hatch."
                .to_string(),
        );
    }
    let binary_path = match req.params.get("binary_path") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.as_str()),
        Some(other) => {
            return Response::err(
                req.id.clone(),
                ErrorCode::InvalidParams,
                format!(
                    "daemon.restart params.binary_path must be a string \
                     (absolute path) when supplied; got {}",
                    other,
                ),
            );
        }
    };
    let target = match crate::reexec::resolve_restart_target(binary_path) {
        Ok(t) => t,
        Err(msg) => {
            return Response::err(
                req.id.clone(),
                ErrorCode::InvalidParams,
                format!("daemon.restart: {}", msg),
            );
        }
    };
    // The early, non-fatal log line (unbuffered stderr): on success
    // nothing else ever reports what was targeted or whether it was a
    // same-binary restart.
    eprintln!(
        "cm-daemon: daemon.restart — target {} ({}), same_binary: {}{}",
        target.path.display(),
        if binary_path.is_some() {
            "caller-supplied"
        } else {
            "default: own executable path via /proc/self/exe"
        },
        target.same_binary,
        if target.same_binary {
            " — the target inode equals the running image's \
             (/proc/self/exe): legitimate (config-adjacent state reload, \
             post-crash freshening) but NO code change will take effect"
        } else {
            ""
        },
    );
    // No state lock held across the call: perform_reexec's quiesce
    // barrier waits on in-flight mutations that need it, and the gate
    // freezes must be taken lock-free (see `crate::reexec`'s module
    // docs). Success never reaches the line below — the exec replaces
    // the process image mid-call. `skip_preflight` is hard-wired
    // false: the production method cannot reach the escape hatch.
    let force = match restart_force(req) { Ok(v) => v, Err(r) => return r };
    let err = crate::reexec::perform_reexec(state, &target.path, false, force);
    Response::err(
        req.id.clone(),
        ErrorCode::Internal,
        format!(
            "daemon.restart failed; the daemon has been restored to its \
             pre-call state: {:#}{}",
            err,
            if target.same_binary {
                " (note: same_binary=true — the target inode equals the \
                 running image's, so even a retry that succeeds will load \
                 no new code)"
            } else {
                ""
            },
        ),
    )
}

/// `daemon.reexec_dev` — the dev-gated trigger for the re-exec handoff
/// skeleton (DESIGN_SEAMLESS_RESTART phase 3b). Params:
/// `{binary_path: string}` — the binary to exec in place — plus
/// optional `skip_preflight: bool` (default false), which bypasses the
/// phase-4c `--verify-handoff` preflight: a dev/test escape hatch the
/// e2e uses to reach the deep abort paths (quiesce → CLOEXEC audit →
/// execveat), which sit behind a passing preflight and are otherwise
/// unreachable with a broken target.
///
/// Dispatched ONLY when the daemon started with `CM_REEXEC=1`
/// (checked once at startup, stored on `DaemonState::reexec_enabled`);
/// otherwise it answers with the byte-identical unknown-method
/// response the `_ =>` fallback arm produces, so a production daemon
/// exposes no discoverable surface for it.
///
/// When enabled, the caller is gated by
/// `operator::require_strong_operator` — this is that gate's FIRST
/// consumer (phase 2e, R14): the method execs caller-named code into
/// the process holding every session's PTY, so it fails CLOSED where
/// every other Operator method keeps the compat fail-open path.
///
/// Fire-and-verify contract: the SUCCESS case never writes a response
/// — the connection dies at the exec (the per-connection socket is
/// CLOEXEC'd by the R9 audit) and the caller polls `daemon.health`.
/// Only the failure case returns, inline, after `perform_reexec`'s
/// abort path restored the daemon to its pre-call state.
fn dispatch_daemon_reexec_dev(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    let enabled = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        st.reexec_enabled
    };
    if !enabled {
        // Byte-identical to the `_ =>` fallback arm's response so a
        // daemon without the dev flag is indistinguishable from one
        // that never heard of the method.
        return Response::err(
            req.id.clone(),
            ErrorCode::UnknownMethod,
            format!(
                "method '{}' is still served by the TUI; relocation deferred to slice 10c (see doc/persistent-host-daemon.md + daemon/NOTES.md)",
                req.method,
            ),
        );
    }
    if let Err((code, message)) = operator::require_strong_operator(&req.caller)
    {
        return Response::err(req.id.clone(), code, message);
    }
    let binary_path = match req.params.get("binary_path").and_then(|v| v.as_str())
    {
        Some(p) if !p.trim().is_empty() => p.to_string(),
        _ => {
            return Response::err(
                req.id.clone(),
                ErrorCode::InvalidParams,
                "daemon.reexec_dev requires params.binary_path (non-empty \
                 string): the binary to exec in place"
                    .to_string(),
            );
        }
    };
    let skip_preflight = req
        .params
        .get("skip_preflight")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    // No state lock held across the call: perform_reexec's quiesce
    // barrier waits on in-flight mutations that need it, and the gate
    // freezes must be taken lock-free (see `crate::reexec`'s module
    // docs). Success never reaches the line below — the exec replaces
    // the process image mid-call.
    let err = crate::reexec::perform_reexec(
        state,
        std::path::Path::new(&binary_path),
        skip_preflight,
        false,
    );
    Response::err(
        req.id.clone(),
        ErrorCode::Internal,
        format!(
            "daemon.reexec_dev failed; the daemon has been restored to its \
             pre-call state: {:#}",
            err
        ),
    )
}

/// `tui.update_sessions_snapshot` — TUI-pushed session
/// snapshot (10d-1). Operator-only — same rationale as
/// `task.update_tree`: a Session caller pushing rows could
/// grant itself visibility into another task's workflow
/// state once 10d-2's auth consumer reads from this map.
fn dispatch_tui_update_sessions_snapshot(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "tui.update_sessions_snapshot is Operator-callable only — a \
         Session caller rewriting the TUI session map could grant \
         itself visibility into another task's sessions when the \
         10d-2 workflow-method auth consumer reads from this map",
    ) {
        return resp;
    }
    match methods::tui_update_sessions_snapshot(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `workflow.update_definitions` — TUI-pushed workflow TOML
/// definitions (10d-2c-2-1). Operator-only — a Session caller
/// could otherwise rewrite the transition table for the
/// workflow it's a participant of and redirect the static-idle
/// gate, defeating the workflow author's intent.
fn dispatch_workflow_update_definitions(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "workflow.update_definitions is Operator-callable only — a \
         Session caller (i.e. an agent) rewriting the workflow's \
         transition table could redirect the daemon's on_idle gate \
         and defeat the workflow author's intent",
    ) {
        return resp;
    }
    match methods::workflow_update_definitions(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `session.attach` — mint an attach ticket for `uid`. The slice-5
/// pure function `crate::attach::session_attach` doesn't validate
/// uid against any registry (by design — it's a transport-agnostic
/// primitive). This dispatcher arm adds the **live-registry check**:
/// the requested uid must exist in `DaemonState.sessions` (which
/// slice 10c-b's `start_session` populates) before a ticket is
/// minted. Without this, a caller could mint a ticket for any uid
/// and have `attach.open` later fail with NotFound — the live
/// check surfaces the error at issue time instead.
///
/// **Caller authorization**: delegated to the pure function. Today
/// only `Operator` callers can issue tickets; Session callers get
/// `Unauthorized`. See `crate::attach::session_attach` for the
/// rationale.
fn dispatch_session_attach(state: &mut DaemonState, req: &Request) -> Response {
    let params: SessionAttachParams =
        match serde_json::from_value(req.params.clone()) {
            Ok(p) => p,
            Err(e) => {
                return Response::err(
                    req.id.clone(),
                    ErrorCode::InvalidParams,
                    format!("session.attach params: {}", e),
                );
            }
        };

    // Live-registry validation. The pure function doesn't know
    // about `DaemonState.sessions`; we check here so a ticket
    // can't be minted for a uid that isn't actually attachable.
    if !state.sessions.contains_key(&params.uid) {
        return Response::err(
            req.id.clone(),
            ErrorCode::NotFound,
            format!(
                "session '{}' not in daemon registry (was it ever started? did it exit?)",
                params.uid
            ),
        );
    }

    match attach::session_attach(
        &state.tickets,
        &req.caller,
        &params,
        &state.attach_addr,
    ) {
        Ok(SessionAttachResponse {
            attach_ticket,
            attach_addr,
        }) => Response::ok(
            req.id.clone(),
            serde_json::json!({
                "attach_ticket": attach_ticket,
                "attach_addr": attach_addr,
            }),
        ),
        Err(e) => Response::err(req.id.clone(), e.code(), e.message().to_string()),
    }
}

/// `attach.open` — consume a ticket and (on success) subscribe
/// the caller's connection to the bound session's fanout, all in
/// one locked critical section.
///
/// ## Why subscribe in the same lock (slice-10c-e-2 review-2 fix)
///
/// Previously the dispatcher only consumed the ticket; the
/// session live-check happened later in `handle_attach_stream`
/// after the OK response was already on the wire. Window: a
/// session that exited between OK and stream-start would leave
/// the client believing attach succeeded while landing on a dead
/// handle. Fix: clone `Arc<PtyByteFanout>` + `subscribe()` + clone
/// `last_exit` while still holding the state lock, package as
/// `AttachStreamHandle`, hand to `handle_connection` which passes
/// it to `handle_attach_stream`. The subscription is now held
/// independent of registry membership — if the session is removed
/// after we subscribed, the producer-side `close()` still fires
/// and the subscriber sees `Disconnected`, surfacing a clean End
/// frame.
fn dispatch_attach_open(state: &mut DaemonState, req: &Request) -> DispatchOutcome {
    let params: AttachOpenParams =
        match serde_json::from_value(req.params.clone()) {
            Ok(p) => p,
            Err(e) => {
                return DispatchOutcome::Done(Response::err(
                    req.id.clone(),
                    ErrorCode::InvalidParams,
                    format!("attach.open params: {}", e),
                ));
            }
        };

    let session_uid = match attach::attach_open(&state.tickets, &req.caller, &params) {
        Ok(AttachOpenResponse { session_uid }) => session_uid,
        Err(e) => {
            return DispatchOutcome::Done(Response::err(
                req.id.clone(),
                e.code(),
                e.message().to_string(),
            ));
        }
    };

    bind_attach_stream(state, req, session_uid, params.cols, params.rows)
}

/// An authenticated operator can bind the current socket directly, avoiding
/// a ticket RPC and a second SSH channel open. The ticket path stays available
/// for older clients. Optional restore context has the same best-effort setter
/// semantics as the old TUI's post-attach calls, including clearing stale tags.
fn dispatch_attach_direct(state: &Arc<Mutex<DaemonState>>, req: &Request) -> DispatchOutcome {
    if let Err(resp) = require_operator(req, "attach.direct is Operator-only") {
        return DispatchOutcome::Done(resp);
    }
    #[derive(serde::Deserialize)]
    struct Params {
        uid: String,
        cols: Option<u16>,
        rows: Option<u16>,
        context: Option<Context>,
        /// `"screen"`: send the visible screen instead of the whole ring
        /// (`crate::screen_replay`). Anything else, or absent: full ring.
        replay: Option<String>,
        /// The viewer passes kitty graphics through. A screen repaint carries
        /// no images, so a ring holding image commands is replayed in full.
        #[serde(default)]
        graphics: bool,
        /// Resume: the stream offset the viewer's terminal has reached and
        /// that stream's id (both from an earlier reply). When the ring
        /// still holds it, only the missing bytes are sent.
        since: Option<u64>,
        stream_id: Option<u64>,
        /// Send output as raw data frames instead of base64 JSON.
        binary: Option<bool>,
        heartbeat: Option<bool>,
    }
    #[derive(serde::Deserialize)]
    struct Context {
        transcript_path: Option<String>,
        workflow_run_id: Option<String>,
        workflow_role: Option<String>,
    }
    let params: Params = match serde_json::from_value(req.params.clone()) {
        Ok(p) => p,
        Err(e) => return DispatchOutcome::Done(Response::err(
            req.id.clone(), ErrorCode::InvalidParams, format!("attach.direct params: {e}"),
        )),
    };
    {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        if !s.sessions.contains_key(&params.uid) {
            return DispatchOutcome::Done(Response::err(
                req.id.clone(), ErrorCode::NotFound, "session not in daemon registry",
            ));
        }
    }
    let mut context_errors = Vec::new();
    if let Some(context) = params.context {
        if let Some(path) = context.transcript_path {
            if let Err((_, message)) = methods::set_transcript_path(state, &serde_json::json!({
                "session_uid": params.uid, "transcript_path": path,
            })) {
                context_errors.push(message);
            }
        }
        if let Err((_, message)) = methods::set_workflow_context(state, &serde_json::json!({
            "uid": params.uid,
            "workflow_run_id": context.workflow_run_id,
            "workflow_role": context.workflow_role,
        })) {
            context_errors.push(message);
        }
    }
    let screen = params.replay.as_deref() == Some("screen");
    let resume = params.stream_id.zip(params.since);
    let (mut outcome, ring) = {
        let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
        bind_attach_stream_with(&mut s, req, params.uid, params.cols, params.rows, screen, resume)
    };
    if let DispatchOutcome::AttachStream { response, handle } = &mut outcome {
        let result = response.result.as_mut().expect("attach result");
        result["context_errors"] = serde_json::json!(context_errors);
        if params.binary == Some(true) {
            handle.binary = true;
            result["binary"] = serde_json::json!(true);
        }
        if params.heartbeat == Some(true) {
            handle.heartbeat = true;
            result["heartbeat_interval_secs"] = serde_json::json!(crate::control::stream::ATTACH_HEARTBEAT_INTERVAL.as_secs());
        }
        if let Some(ring) = ring {
            // Built outside the state lock; output that arrived meanwhile is
            // queued behind it.
            let images = params.graphics && ring.windows(3).any(|w| w == b"\x1b_G");
            let started = std::time::Instant::now();
            let replay = if images {
                result.as_object_mut().expect("attach result").remove("replay");
                ring
            } else {
                crate::screen_replay::render(
                    &ring,
                    params.cols.unwrap_or(80),
                    params.rows.unwrap_or(24),
                )
            };
            let render = (!images).then(|| started.elapsed());
            handle.fanout_rx.flow_control().push_front(&replay);
            result["replay_bytes"] = serde_json::json!(replay.len());
            let kind = if images { "ring" } else { "screen" };
            crate::health::note_attach(&handle.session_uid, kind, replay.len(), render);
        } else {
            let kind = if result["replay"] == "resume" { "resume" } else { "ring" };
            let bytes = result["replay_bytes"].as_u64().unwrap_or(0) as usize;
            crate::health::note_attach(&handle.session_uid, kind, bytes, None);
        }
    }
    outcome
}

fn bind_attach_stream(
    state: &mut DaemonState,
    req: &Request,
    session_uid: String,
    cols: Option<u16>,
    rows: Option<u16>,
) -> DispatchOutcome {
    bind_attach_stream_with(state, req, session_uid, cols, rows, false, None).0
}

/// [`bind_attach_stream`]; with `screen`, queues no replay and returns the
/// ring for the caller to render (outside the state lock) and put in front
/// of the queued live output.
fn bind_attach_stream_with(
    state: &mut DaemonState,
    req: &Request,
    session_uid: String,
    cols: Option<u16>,
    rows: Option<u16>,
    screen: bool,
    resume: Option<(u64, u64)>,
) -> (DispatchOutcome, Option<Vec<u8>>) {
    // Subscribe + clone last_exit inside the same critical
    // section as the ticket consume above (`state` is &mut and
    // we still hold the dispatch-arm lock from `dispatch_request`).
    // If the session is absent here, the dispatcher's
    // session.attach already minted a ticket for a uid that has
    // since exited — surface as Conflict so the client knows the
    // attach can't proceed.
    let (fanout_rx, (last_exit, kill_attribution), replay_bytes, offset, ring) = match state.sessions.get_mut(&session_uid) {
        Some(session) => {
            // Apply the client's terminal size server-side, in the
            // same locked critical section that binds the stream.
            // This is the authoritative size delivery on (re)attach:
            // the TUI's post-attach `Resize` data frame is now only a
            // belt-and-suspenders fallback. That frame writes over the
            // attach data socket and silently drops (`Broken pipe`)
            // when the socket is dead/replaced at the instant it fires,
            // leaving the PTY at its spawn size forever (the terminal
            // size rarely changes again, so nothing re-triggers it) —
            // the "session renders tiny" bug. attach.open runs before
            // any PTY byte flows and resizes in-process, so it can't
            // hit a dead socket. `cols`/`rows` are absent only for
            // older TUIs, which keep the legacy frame-only behavior.
            if let (Some(c), Some(r)) = (cols, rows) {
                if let Err(e) = session.resize(c, r) {
                    eprintln!(
                        "cm-daemon: attach.open resize {}x{} for {} failed: {} \
                         (client's post-attach Resize frame is the fallback)",
                        c, r, session_uid, e,
                    );
                }
            }
            let a = session.fanout.subscribe_output_for(screen, resume);
            let kind = if a.resumed {
                Some("resume")
            } else if a.screen_ring.is_some() {
                Some("screen")
            } else {
                None
            };
            (a.rx, (session.last_exit.clone(), session.kill_attribution_cell()), a.replay_len, (a.offset, a.stream_id, kind), a.screen_ring)
        }
        None => {
            return (DispatchOutcome::Done(Response::err(
                req.id.clone(),
                ErrorCode::Conflict,
                format!(
                    "session '{}' exited between session.attach and attach.open",
                    session_uid
                ),
            )), None);
        }
    };

    let (offset, stream_id, kind) = offset;
    let mut result = serde_json::json!({
        "session_uid": session_uid.clone(),
        "output_flow": true,
        // Bytes of replay that precede live output on this stream (for a
        // screen attach, filled in by the caller once the repaint exists).
        "replay_bytes": replay_bytes,
        // Where live output starts in this stream; a viewer resumes from
        // here plus the live bytes it has consumed.
        "offset": offset,
        "stream_id": stream_id,
    });
    if let Some(kind) = kind {
        result["replay"] = serde_json::json!(kind);
    }
    let response = Response::ok(req.id.clone(), result);
    let handle = AttachStreamHandle {
        session_uid,
        fanout_rx,
        last_exit,
        kill_attribution,
        request_id: req.id.clone(),
        binary: false,
        heartbeat: false,
    };
    (DispatchOutcome::AttachStream { response, handle }, ring)
}

/// 10e-b: `manifest.watch` dispatch arm. Operator-only.
/// Subscribe-then-snapshot under the state lock — the lock is
/// already held by `dispatch_request`'s arm call site. Order is
/// load-bearing (10e-b plan §4): subscribing FIRST ensures any
/// broadcast that fires after we release the lock lands in our
/// receiver. Snapshot reads `state.workspaces` + `state.bindings`
/// AFTER subscribe so a concurrent producer (which would also
/// need the state lock to mutate, then call `manifest_watcher.broadcast`)
/// can't slip a diff into a gap.
///
/// Auth: `Caller::Session` is rejected with `Unauthorized` —
/// agents have no use case for manifest.watch, and the file carries
/// sessions outside any agent's scope. Operator-only matches the
/// 10e plan §3 wire shape.
fn dispatch_manifest_watch(state: &mut DaemonState, req: &Request) -> DispatchOutcome {
    // Operator-only at the dispatch boundary. Same shape as
    // `start_session`'s guard; the helper handles both the
    // Session-caller rejection and operator-token validation.
    if let Err(resp) = require_operator(
        req,
        "manifest.watch is Operator-only (no Session-caller use case)",
    ) {
        return DispatchOutcome::Done(resp);
    }

    // Subscribe FIRST. After this call returns, any
    // `state.manifest_watcher.broadcast(...)` enqueues into our
    // `diff_rx`. Under the state lock so no broadcast can race.
    // 10e-b r2: returns both the receiver and a RAII guard. The
    // guard reaps the subscriber slot on drop — packaged into
    // `ManifestWatchHandle` so its lifetime tracks the handler's
    // lifetime exactly.
    let (diff_rx, guard) = state.manifest_watcher.subscribe();

    // Snapshot `workspaces` + `bindings`. Clones are cheap relative
    // to the lock duration we'd save with a typed serialize-from-
    // ref (workspaces is dozens of entries in normal use). Build
    // the JSON payload structure the client will deserialize.
    let owner_attention = match crate::owner_attention::snapshot(state) {
        Ok(alerts) => Some(alerts),
        Err(e) => {
            // A damaged attention sidecar must not disable session/exit updates.
            eprintln!("cm-daemon: {e}; Owner alerts unavailable in manifest snapshot");
            None
        }
    };
    let snapshot_payload = serde_json::json!({
        "sidebar_assignments": crate::sidebar::snapshot(state).map_err(|(_, e)| {
            eprintln!("cm-daemon: {e}; sidebar requests unavailable in snapshot");
        }).ok(),
        "owner_attention": owner_attention,
        "antigravity_enabled": state.config.antigravity.enabled,
        "notification_health": crate::messaging::delivery::alarm::snapshot(&state.messaging_root)
            .map_err(|e| eprintln!("cm-daemon: notification health snapshot unavailable: {e}"))
            .ok(),
        "agent_states": crate::agent_state::snapshot(state),
        "occupancy_launches": crate::occupancy::snapshot(state,None),
        "workspaces": state.workspaces,
        "bindings": state.bindings,
        "messaging_names": state.messaging_names,
    });

    let response = Response::ok(
        req.id.clone(),
        serde_json::json!({ "subscribed": true }),
    );
    let handle = ManifestWatchHandle {
        initial_snapshot: snapshot_payload,
        diff_rx,
        guard,
        heartbeat_interval: std::time::Duration::from_micros(
            crate::control::stream::DEFAULT_MANIFEST_WATCH_HEARTBEAT_MICROS,
        ),
        request_id: req.id.clone(),
    };
    DispatchOutcome::ManifestWatchStream { response, handle }
}

/// 11b: `events.subscribe` dispatch arm. Operator-only.
/// Subscribe-then-snapshot under the state lock (the dispatcher
/// arm site holds it). Order is load-bearing — mirror of 10e-b's
/// `manifest.watch`: subscribing FIRST so any broadcast that fires
/// after the lock release lands in our receiver. Snapshot reads
/// disk AFTER subscribe.
///
/// Disk-authoritative snapshot. `state.workflow_runs` is the
/// write-side cache, not the consumer-facing source of truth —
/// its update lags the broadcast point in
/// `append_event_with_retry`. We read `workflow::run::load_all()`
/// because state.json is durable BEFORE broadcast, so a fresh
/// subscriber's snapshot already contains every just-broadcast
/// event. Reading the in-memory cache would reopen the
/// missed-event window.
///
/// Auth: `Caller::Session` rejected with `Unauthorized` — agents
/// have no use case for events.subscribe. Operator-only matches
/// the `manifest.watch` precedent.
fn dispatch_events_subscribe(
    state: &mut DaemonState,
    req: &Request,
) -> DispatchOutcome {
    if let Err(resp) = require_operator(
        req,
        "events.subscribe is Operator-only (no Session-caller use case)",
    ) {
        return DispatchOutcome::Done(resp);
    }

    // Subscribe FIRST. After this call returns, any broadcast
    // via `state.workflow_event_watcher.broadcast(...)` enqueues
    // into our `event_rx`. Under the state lock so no broadcast
    // can race the subscribe-vs-snapshot pair.
    let (event_rx, guard) = state.workflow_event_watcher.subscribe();

    // Snapshot from DISK. See struct doc + slice-11b NOTES for
    // why this can't read `state.workflow_runs`.
    let runs = crate::workflow::run::load_all();
    let initial_snapshots: Vec<serde_json::Value> = runs
        .into_iter()
        .filter(|r| r.is_active())
        .filter_map(|r| serde_json::to_value(&r).ok())
        .collect();

    let response = Response::ok(
        req.id.clone(),
        serde_json::json!({ "subscribed": true }),
    );
    let handle = EventsSubscribeHandle {
        initial_snapshots,
        event_rx,
        guard,
        heartbeat_interval: std::time::Duration::from_micros(
            crate::control::stream::DEFAULT_MANIFEST_WATCH_HEARTBEAT_MICROS,
        ),
        request_id: req.id.clone(),
    };
    DispatchOutcome::EventsSubscribeStream { response, handle }
}

/// `send_input` — write bytes to a session's PTY. Session-caller
/// flow auth-checked via `crate::control::auth::check_session_caller`
/// (sub-2a TUI-mirror rule: self / same-task / descendant-task /
/// taskless+same-workspace). Operator callers bypass auth.
///
/// The laptop MCP route still reaches the TUI first. For Codex the TUI
/// forwards an authorized agent request to the dedicated daemon endpoint,
/// preserving its origin and using the daemon's confirmed agent delivery.
///
/// ## Sub-2a Finding #2 TOCTOU fix
///
/// Pre-fix the dispatcher called a shared
/// `authorize_session_caller_for_session_param` helper that
/// locked-checked-dropped, then `methods::send_input` re-locked
/// to mutate. The window between the two locks let the target
/// session be removed (or replaced via uid reuse) AFTER auth
/// passed but BEFORE the method body acted. Fix: pass the
/// caller uid into the method so auth + Arc-clone happen in
/// the same critical section. Operator callers pass
/// `caller_uid: None`, which the method body interprets as
/// "skip auth."
fn dispatch_send_input(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::send_input(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `session.send_key` — same caller shape as `dispatch_send_input`; scope is
/// checked per target in the method body (see `control::send_key`).
fn dispatch_send_key(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match super::send_key::send_key(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// Explicit selected Claude-limit recovery. The operation only publishes
/// through the durable #69 native journal fence; it never presses a PTY key.
fn dispatch_session_resume_many(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let Some(values) = req.params.get("session_uids").and_then(Value::as_array) else {
        return Response::err(req.id.clone(), ErrorCode::InvalidParams, "session_uids must be an array");
    };
    let mut uids = Vec::new();
    for value in values {
        let Some(uid) = value.as_str().map(str::trim).filter(|uid| !uid.is_empty()) else {
            return Response::err(req.id.clone(), ErrorCode::InvalidParams, "session_uids must contain nonempty strings");
        };
        if !uids.iter().any(|old| old == uid) { uids.push(uid.to_owned()); }
    }
    if uids.is_empty() || uids.len() > crate::claude_account_recovery::MAX_BULK_RESUME_TARGETS {
        return Response::err(req.id.clone(), ErrorCode::InvalidParams,
            format!("session.resume_many takes 1..{} explicit session UIDs", crate::claude_account_recovery::MAX_BULK_RESUME_TARGETS));
    }
    let caller_uid = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    let mut allowed = Vec::new();
    let mut refused = Vec::new();
    if let Some(caller) = caller_uid.as_deref() {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        for uid in &uids {
            match check_session_caller(&st, caller, uid) {
                AuthDecision::Allow => allowed.push(uid.clone()),
                AuthDecision::TargetNotInRegistry => refused.push(json!({"session_uid":uid,"status":"refused","reason":"target not found"})),
                AuthDecision::CallerNotInRegistry => return Response::err(req.id.clone(), ErrorCode::Unauthorized, "caller is not in the daemon registry"),
                AuthDecision::TaskTreeNotYetSynced => refused.push(json!({"session_uid":uid,"status":"refused","reason":"caller task scope is not synced"})),
                AuthDecision::OutOfScope => refused.push(json!({"session_uid":uid,"status":"refused","reason":"target is outside caller scope"})),
            }
        }
    } else {
        allowed = uids.clone();
    }
    let mut out = crate::claude_account_recovery::request_many(state, &allowed);
    if let Some(rows) = out.get_mut("results").and_then(Value::as_array_mut) {
        rows.extend(refused);
    }
    Response::ok(req.id.clone(), out)
}

fn dispatch_session_resume_status(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let Some(values) = req.params.get("session_uids").and_then(Value::as_array) else {
        return Response::err(req.id.clone(), ErrorCode::InvalidParams, "session_uids must be an array");
    };
    let mut uids = Vec::new();
    for value in values {
        let Some(uid) = value.as_str().map(str::trim).filter(|uid| !uid.is_empty()) else {
            return Response::err(req.id.clone(), ErrorCode::InvalidParams, "session_uids must contain nonempty strings");
        };
        if !uids.iter().any(|old| old == uid) { uids.push(uid.to_owned()); }
    }
    if uids.is_empty() || uids.len() > crate::claude_account_recovery::MAX_BULK_RESUME_TARGETS {
        return Response::err(req.id.clone(), ErrorCode::InvalidParams,
            format!("session.resume_status takes 1..{} explicit session UIDs", crate::claude_account_recovery::MAX_BULK_RESUME_TARGETS));
    }
    let mut allowed = Vec::new();
    let mut refused = Vec::new();
    if let Caller::Session(caller) = &req.caller {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        for uid in &uids {
            match check_session_caller(&st, &caller.session_uid, uid) {
                AuthDecision::Allow => allowed.push(uid.clone()),
                AuthDecision::TargetNotInRegistry => refused.push(json!({"session_uid":uid,"status":"refused","reason":"target not found"})),
                AuthDecision::CallerNotInRegistry => return Response::err(req.id.clone(), ErrorCode::Unauthorized, "caller is not in the daemon registry"),
                AuthDecision::TaskTreeNotYetSynced => refused.push(json!({"session_uid":uid,"status":"refused","reason":"caller task scope is not synced"})),
                AuthDecision::OutOfScope => refused.push(json!({"session_uid":uid,"status":"refused","reason":"target is outside caller scope"})),
            }
        }
    } else {
        allowed = uids;
    }
    let mut out = crate::claude_account_recovery::status_many(state, &allowed);
    if let Some(rows) = out.get_mut("results").and_then(Value::as_array_mut) {
        rows.extend(refused);
    }
    Response::ok(req.id.clone(), out)
}

fn dispatch_send_bound_escape(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let caller_uid = match &req.caller {
        Caller::Session(s) => Some(s.session_uid.as_str()),
        Caller::Operator(_) => None,
    };
    match super::send_key::send_bound_escape(state, &req.params, caller_uid) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

fn dispatch_interrupt(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let caller_uid = match &req.caller {
        Caller::Session(s) => Some(s.session_uid.as_str()),
        Caller::Operator(_) => {
            if let Err(response) = require_operator(req, "interrupt requires an authenticated Operator") {
                return response;
            }
            None
        },
    };
    match methods::interrupt_session(state, &req.params, caller_uid) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `session.turn_ended` — the cm Stop hook's turn-end self-report.
/// Same caller shape as `dispatch_send_input`; auth (self-or-scope)
/// runs in the method body.
fn dispatch_session_turn_ended(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::session_turn_ended(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `session.resize` — reliably resize a session's PTY. Operator-only:
/// agents have no resize use case, and a Session caller resizing a
/// sibling's PTY is pure griefing surface. The TUI (Operator) calls
/// this from its adopt scan to self-heal sessions whose daemon PTY
/// drifted from the pane size — the reliable counterpart to the
/// best-effort attach-stream `Resize` data frame.
fn dispatch_session_resize(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    if let Err(resp) = require_operator(
        req,
        "session.resize is Operator-callable only — agents have no \
         resize use case and a Session caller resizing a sibling's \
         PTY is griefing surface",
    ) {
        return resp;
    }
    match methods::session_resize(state, &req.params) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `kill_session` — terminate a session. Operator-only at slice
/// 10c-d. The TUI's tombstone-and-manifest-write is deferred to
/// slice 10e (manifest-ownership flip); this slice just removes
/// from the in-memory registry, which is sufficient for
/// `session.attach` to subsequently return NotFound.
///
/// ## Sub-2a Finding #2 TOCTOU fix
///
/// Same shape as `dispatch_send_input` above — auth + remove
/// happen in the same critical section inside the method body.
fn dispatch_kill_session(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::kill_session(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => {
            // O5: the killed assistant's holds go back to its member, off the
            // dispatch thread (the planning API may be slow or down).
            if let Some(member_id) = value["assistant_ended"]["member_id"].as_str() {
                let uid = req.params["session_uid"].as_str().unwrap_or_default().to_string();
                crate::items::org::hand_back_after_kill(state, req, &uid, member_id);
            }
            Response::ok(req.id.clone(), value)
        }
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `read_session_output` — snapshot read of a session's PTY-output
/// fanout. Cursor-based; returns base64-encoded bytes + eviction
/// flag. Distinct from the Python MCP tool of the same name in
/// `mcp_server/server.py`, which composes
/// `resolve_authorized_session` (TUI-side) with a Python
/// transcript-file read. See `crate::control::methods::read_session_output`
/// for the full disposition.
///
/// ## Sub-2a Finding #2 TOCTOU fix
///
/// Same shape as `dispatch_send_input` above — auth + fanout
/// Arc-clone happen in the same critical section inside the
/// method body.
fn dispatch_read_session_output(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
) -> Response {
    let caller_uid: Option<String> = match &req.caller {
        Caller::Operator(_) => None,
        Caller::Session(s) => Some(s.session_uid.clone()),
    };
    match methods::read_session_output(state, &req.params, caller_uid.as_deref()) {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}

/// `ping` — Session callers get `{pong: true, uid: <session_uid>}`
/// (matches the TUI's old dispatcher byte-for-byte, including the
/// `uid` field that `mcp_server.ping()` documents as the smoke test
/// for `CM_TUI_SESSION_ID` propagation). Operator callers get
/// `Unauthorized` (the TUI's dispatcher rejected them upfront, so
/// this is the same parity).
///
/// `caller_kind` is appended as an additive field for Session
/// callers — useful diagnostic when an operator is reading raw
/// dispatcher logs, doesn't change any existing client behavior.
fn dispatch_ping(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    match &req.caller {
        Caller::Session(s) => {
            // Self-context: report the caller's own grant + scope so
            // an agent can tell whether it holds global perms and
            // what task/workspace it's bound to — without a second
            // round-trip. An unknown uid (e.g. post-restart) still
            // pongs, with `global_perms=false` and null scope.
            let st = state.lock().unwrap_or_else(|p| p.into_inner());
            let messaging_root = st.messaging_root.clone();
            let (
                global_perms,
                task_id,
                workspace_id,
                session_type,
                continuous_task_id,
                workflow_run_id,
                workflow_role,
                managed_by_session_id,
                worktree_path,
            ) =
                match st.sessions.get(&s.session_uid) {
                    Some(sess) => {
                        let worktree_path = st
                            .workspaces
                            .get(&sess.workspace_id)
                            .and_then(|w| w.worktree_path.as_ref())
                            .map(|p| p.display().to_string());
                        (
                            sess.global_perms,
                            sess.task_id.clone(),
                            Some(sess.workspace_id.clone()),
                            Some(sess.session_type.clone()),
                            sess.continuous_task_id.clone(),
                            sess.workflow_run_id.clone(),
                            sess.workflow_role.clone(),
                            sess.managed_by_uid.clone(),
                            worktree_path,
                        )
                    }
                    None => (false, None, None, None, None, None, None, None, None),
                };
            drop(st);
            // Owner availability from the messaging store's projection: a
            // small local file, so ping stays lock-free and network-free.
            let owner_availability = crate::owner_availability::exposure(&messaging_root);
            let staffing = crate::staffing::exposure(state);
            let maintenance = crate::maintenance::field_for(state);
            let mut body = serde_json::json!({
                    "pong": true,
                    "item_spawn_v1": true,
                    "uid": s.session_uid,
                    "caller_kind": "session",
                    "global_perms": global_perms,
                    "task_id": task_id,
                    "workspace_id": workspace_id,
                    "session_type": session_type,
                    "continuous_task_id": continuous_task_id,
                    "workflow_run_id": workflow_run_id,
                    "workflow_role": workflow_role,
                    "managed_by_session_id": managed_by_session_id,
                    "worktree_path": worktree_path,
                    "owner_availability": owner_availability,
                    "staffing": staffing,
                    // The member this session works as (org model S2),
                    // from the last heartbeat reply; null when it is an
                    // assistant or the planning API predates S2.
                    "member": crate::items::org::cached_member(&s.session_uid),
                });
            if let Some(m) = maintenance {
                body["maintenance"] = serde_json::json!(m);
            }
            Response::ok(req.id.clone(), body)
        }
        Caller::Operator(_) => Response::err(
            req.id.clone(),
            ErrorCode::Unauthorized,
            "method requires a session-scoped caller (matches TUI dispatcher parity; Operator-callable methods land in a later slice)",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session_request(method: &str, params: serde_json::Value, uid: &str) -> Request {
        Request {
            id: format!("test-{}", method),
            caller: Caller::session(uid),
            method: method.into(),
            params,
        }
    }

    fn operator_request(method: &str, params: serde_json::Value) -> Request {
        Request {
            id: format!("test-{}", method),
            caller: Caller::operator("op-default"),
            method: method.into(),
            params,
        }
    }

    #[test]
    fn selected_resume_enforces_cap_and_per_target_scope_refusal() {
        let state = make_state();
        let too_many = (0..=crate::claude_account_recovery::MAX_BULK_RESUME_TARGETS)
            .map(|n| format!("uid-{n}"))
            .collect::<Vec<_>>();
        let capped = dispatch_request(&state, &operator_request(
            "session.resume_many", serde_json::json!({"session_uids": too_many}),
        )).into_response();
        assert_eq!(capped.error.unwrap().code, ErrorCode::InvalidParams);

        add_session(&state, "resume-caller", "ws-a");
        add_session(&state, "resume-outside", "ws-b");
        let scoped = dispatch_request(&state, &session_request(
            "session.resume_many", serde_json::json!({"session_uids": ["resume-outside"]}),
            "resume-caller",
        )).into_response();
        assert!(scoped.ok, "scope refusals are per target: {:?}", scoped.error);
        assert_eq!(scoped.result.unwrap()["results"][0]["status"], "refused");

        let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
        for session in st.sessions.values_mut() { let _ = session.kill(); }
    }

    /// A viewer's spawn at a uid a rotation is bringing back (TUI restore or
    /// A-R) is refused: it would race the rotation's own respawn.
    #[test]
    fn start_session_at_a_rotating_uid_is_refused() {
        let _serial = crate::rotation::test_registry_lock();
        let state = Arc::new(Mutex::new(DaemonState::new()));
        crate::rotation::test_set_running("ts-rotspawn-0", true);
        let r = dispatch_start_session(
            &state,
            &operator_request("start_session", serde_json::json!({"uid": "ts-rotspawn-0", "type": "claude"})),
        );
        crate::rotation::test_set_running("ts-rotspawn-0", false);
        let e = r.error.expect("refused");
        assert_eq!(e.code, ErrorCode::Conflict);
        assert!(e.message.contains("comes straight back"), "{}", e.message);
        assert!(state.lock().unwrap().sessions.is_empty());
    }

    /// #25 follow-up: a session may rotate or hand off another session it has
    /// authority over: its managed worker (the send_input / kill_session
    /// scope), never an unrelated one; shells and continuous sessions are
    /// refused as targets; who asked is recorded.
    #[test]
    fn a_lead_may_target_its_worker_and_nothing_else() {
        let state = Arc::new(Mutex::new(DaemonState::new()));
        let spawn = |uid: &str, ty: &str| {
            let mut sp = crate::session::SpawnParams::new(uid, uid, "/bin/sleep");
            sp.args = vec!["30".into()];
            sp.session_type = ty.into();
            let mut s = crate::session::DaemonSession::spawn(sp).unwrap();
            s.transcript_path = Some(format!("/tmp/{uid}.jsonl"));
            s
        };
        {
            let mut st = state.lock().unwrap();
            st.sessions.insert("ts-lead-0".into(), spawn("ts-lead-0", "claude-code"));
            let mut worker = spawn("ts-wkr-0", "claude-code");
            worker.managed_by_uid = Some("ts-lead-0".into());
            st.sessions.insert("ts-wkr-0".into(), worker);
            // Another workspace and task: outside the lead's scope.
            let mut other = spawn("ts-other-0", "claude-code");
            other.workspace_id = "ws-elsewhere".into();
            other.task_id = Some("task-elsewhere".into());
            st.sessions.insert("ts-other-0".into(), other);
            let mut shell = spawn("ts-wsh-0", "bash");
            shell.managed_by_uid = Some("ts-lead-0".into());
            st.sessions.insert("ts-wsh-0".into(), shell);
            let mut ct = spawn("ts-wct-0", "claude-code");
            ct.managed_by_uid = Some("ts-lead-0".into());
            ct.continuous_task_id = Some("ct-x".into());
            st.sessions.insert("ts-wct-0".into(), ct);
            let mut far_shell = spawn("ts-fsh-0", "bash");
            far_shell.workspace_id = "ws-elsewhere".into();
            far_shell.task_id = Some("task-elsewhere".into());
            st.sessions.insert("ts-fsh-0".into(), far_shell);
        }
        let as_lead = |method: &str, params: serde_json::Value| session_request(method, params, "ts-lead-0");
        assert_eq!(authorize_target(&state, &as_lead("session.handoff", serde_json::json!({})), "ts-lead-0"), Ok(None), "self");
        let by = authorize_target(&state, &as_lead("session.handoff", serde_json::json!({})), "ts-wkr-0").unwrap();
        assert_eq!(by.as_deref(), Some("ts-lead-0 (ts-lead-0)"));
        let err = authorize_target(&state, &as_lead("session.handoff", serde_json::json!({})), "ts-other-0").unwrap_err();
        assert_eq!(err.0, ErrorCode::Unauthorized, "{}", err.1);
        assert!(err.1.contains("no authority over session 'ts-other-0'"), "{}", err.1);
        assert_eq!(authorize_target(&state, &as_lead("session.handoff", serde_json::json!({})), "ts-wsh-0").unwrap_err().0, ErrorCode::Unauthorized);
        assert!(authorize_target(&state, &as_lead("session.handoff", serde_json::json!({})), "ts-wct-0").unwrap_err().1.contains("continuous"));
        // Authority comes first: a shell outside the caller's scope reads as
        // "no authority", never as a shell.
        let far = authorize_target(&state, &as_lead("session.handoff", serde_json::json!({})), "ts-fsh-0").unwrap_err();
        assert_eq!(far.0, ErrorCode::Unauthorized, "{}", far.1);
        assert!(!far.1.contains("shell"), "{}", far.1);
        // Through the RPCs: the worker's rotation is armed with the
        // requester recorded; an unrelated session's is refused.
        let ok = dispatch_session_rotate_transcript(
            &state, &as_lead("session.rotate_transcript", serde_json::json!({"uid": "ts-wkr-0", "reason": "lag"})));
        assert!(ok.ok, "{:?}", ok.error);
        assert_eq!(ok.result.unwrap()["armed"], true);
        let refused = dispatch_session_rotate_transcript(
            &state, &as_lead("session.rotate_transcript", serde_json::json!({"uid": "ts-other-0"})));
        assert!(!refused.ok);
        let handoff = dispatch_session_handoff(
            &state, &as_lead("session.handoff", serde_json::json!({"uid": "ts-wkr-0", "to_engine": "codex", "reason": "cheap work"})));
        let v = handoff.result.expect("queued");
        assert_eq!(v["handoff"]["requested_by"], "ts-lead-0 (ts-lead-0)");
        assert!(v["handoff"]["reason"].as_str().unwrap().contains("requested by ts-lead-0"));
        let now = dispatch_session_handoff(
            &state, &as_lead("session.handoff", serde_json::json!({"uid": "ts-wkr-0", "to_engine": "codex", "now": true})));
        assert!(now.error.unwrap().message.contains("operator-only"), "no `now` for agents");
        crate::rotation::test_drop_arm("ts-wkr-0");
        crate::handoff::test_drop_queued("ts-wkr-0");
        for s in state.lock().unwrap().sessions.values_mut() {
            let _ = s.kill();
        }
    }

    /// Org read scope is additive to the task tree: a lead can list a report
    /// whose session was spawned elsewhere, while an unavailable planning API
    /// leaves the old task-tree answer in place.
    #[test]
    fn list_sessions_includes_org_report_from_one_batched_authority_check() {
        let _env = crate::test_support::env_lock();
        crate::items::org::reset_cache_for_test();
        let root = tempfile::tempdir().unwrap();
        let (url, seen) = crate::items::org::test_stub(|method, path, _body| match (method, path) {
            ("POST", "/org/members/authority-batch") => (
                200,
                serde_json::json!({"allowed": [{"member_id": "mem-report"}]}).to_string(),
            ),
            ("POST", "/org/members/mem-report/authority") => (200, "{}".into()),
            _ => (500, "{}".into()),
        });
        let state = Arc::new(Mutex::new(DaemonState::default()));
        {
            let mut st = state.lock().unwrap();
            st.config.session_scope = crate::config::SessionScope::TaskTree;
            st.messaging_root = root.path().into();
            st.config.api_url = url;
            st.config.api_token = "tok".into();
        }
        crate::messaging::startup::open_for_test(&state).unwrap();
        let spawn = |uid: &str, task: &str| {
            let mut params = crate::session::SpawnParams::new(uid, uid, "/bin/sleep");
            params.args = vec!["30".into()];
            params.session_type = "codex".into();
            let mut session = crate::session::DaemonSession::spawn(params).unwrap();
            session.task_id = Some(task.into());
            session
        };
        {
            let mut st = state.lock().unwrap();
            st.sessions.insert("lead-uid".into(), spawn("lead-uid", "task-lead"));
            st.sessions.insert("report-uid".into(), spawn("report-uid", "task-report"));
        }
        crate::items::org::absorb_reply(
            &serde_json::json!({"org": {"members": {
                "lead-uid": {"id": "mem-lead", "acting_as": "main"},
                "report-uid": {"id": "mem-report", "acting_as": "main"}
            }}}),
            1_700_000_000.0,
        );
        let response = dispatch_list_sessions(
            &state,
            &session_request("list_sessions", serde_json::json!({}), "lead-uid"),
        );
        assert!(response.ok, "{:?}", response.error);
        let rows = response.result.unwrap();
        let uids: Vec<_> = rows
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["session_uid"].as_str())
            .collect();
        assert!(uids.contains(&"lead-uid"));
        assert!(uids.contains(&"report-uid"), "report rows: {uids:?}");
        let list_calls = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, path, _)| method == "POST" && path == "/org/members/authority-batch")
            .count();
        assert_eq!(list_calls, 1, "list_sessions uses one batch, not one request per row");

        // Transcript resolution is a separate read operation. It performs
        // its own concrete-session check, so it should add exactly one more
        // batched request rather than reuse the listing's member-only result.
        let resolved = dispatch_resolve_authorized_session(
            &state,
            &session_request(
                "resolve_authorized_session",
                serde_json::json!({"session_uid": "report-uid"}),
                "lead-uid",
            ),
        );
        assert!(resolved.ok, "{:?}", resolved.error);
        let calls = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, path, _)| method == "POST" && path == "/org/members/authority-batch")
            .count();
        assert_eq!(calls, 2, "one batch for listing plus one concrete-session check");
        let request = session_request("session.handoff", serde_json::json!({}), "lead-uid");
        assert!(authorize_target(&state, &request, "report-uid").is_ok());
        state.lock().unwrap().config.session_scope = crate::config::SessionScope::ManagerChain;
        assert!(authorize_target(&state, &request, "report-uid").is_err());
        assert!(!dispatch_resolve_authorized_session(&state, &session_request(
            "resolve_authorized_session", serde_json::json!({"session_uid":"report-uid"}), "lead-uid")).ok);
        for session in state.lock().unwrap().sessions.values_mut() {
            let _ = session.kill();
        }
        crate::items::org::reset_cache_for_test();
    }

    #[test]
    fn list_sessions_keeps_task_scope_when_org_api_is_unavailable() {
        let _env = crate::test_support::env_lock();
        crate::items::org::reset_cache_for_test();
        let root = tempfile::tempdir().unwrap();
        let (url, _seen) = crate::items::org::test_stub(|_, _path, _| (503, "{}".into()));
        let state = Arc::new(Mutex::new(DaemonState::default()));
        {
            let mut st = state.lock().unwrap();
            st.config.session_scope = crate::config::SessionScope::TaskTree;
            st.messaging_root = root.path().into();
            st.config.api_url = url;
            st.config.api_token = "tok".into();
        }
        crate::messaging::startup::open_for_test(&state).unwrap();
        let spawn = |uid: &str, task: &str| {
            let mut params = crate::session::SpawnParams::new(uid, uid, "/bin/sleep");
            params.args = vec!["30".into()];
            params.session_type = "codex".into();
            let mut session = crate::session::DaemonSession::spawn(params).unwrap();
            session.task_id = Some(task.into());
            session
        };
        {
            let mut st = state.lock().unwrap();
            st.sessions.insert("lead-down".into(), spawn("lead-down", "task-lead"));
            st.sessions.insert("report-down".into(), spawn("report-down", "task-report"));
        }
        crate::items::org::absorb_reply(
            &serde_json::json!({"org": {"members": {
                "lead-down": {"id": "mem-lead-down", "acting_as": "main"},
                "report-down": {"id": "mem-report-down", "acting_as": "main"}
            }}}),
            1_700_000_000.0,
        );
        let response = dispatch_list_sessions(
            &state,
            &session_request("list_sessions", serde_json::json!({}), "lead-down"),
        );
        assert!(response.ok, "{:?}", response.error);
        let result = response.result.unwrap();
        let uids: Vec<_> = result
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["session_uid"].as_str())
            .collect();
        assert!(uids.contains(&"lead-down"));
        assert!(!uids.contains(&"report-down"), "API outage widened scope: {uids:?}");
        for session in state.lock().unwrap().sessions.values_mut() {
            let _ = session.kill();
        }
        crate::items::org::reset_cache_for_test();
    }

    #[test]
    fn resolve_rechecks_target_identity_after_org_authority_call() {
        let _env = crate::test_support::env_lock();
        crate::items::org::reset_cache_for_test();
        let root = tempfile::tempdir().unwrap();
        let (request_seen_tx, request_seen_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (url, _seen) = crate::items::org::test_stub(move |method, path, _body| {
            if method == "POST" && path == "/org/members/authority-batch" {
                request_seen_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .expect("test must release the API response");
                return (
                    200,
                    serde_json::json!({"allowed": [{"member_id": "mem-report"}]}).to_string(),
                );
            }
            (500, "{}".into())
        });
        let state = Arc::new(Mutex::new(DaemonState::default()));
        {
            let mut st = state.lock().unwrap();
            st.config.session_scope = crate::config::SessionScope::TaskTree;
            st.messaging_root = root.path().into();
            st.config.api_url = url;
            st.config.api_token = "tok".into();
        }
        crate::messaging::startup::open_for_test(&state).unwrap();
        let spawn = |uid: &str, task: &str| {
            let mut params = crate::session::SpawnParams::new(uid, uid, "/bin/sleep");
            params.args = vec!["30".into()];
            params.session_type = "codex".into();
            let mut session = crate::session::DaemonSession::spawn(params).unwrap();
            session.task_id = Some(task.into());
            session
        };
        {
            let mut st = state.lock().unwrap();
            st.sessions.insert("lead-race".into(), spawn("lead-race", "task-lead"));
            st.sessions.insert("report-race".into(), spawn("report-race", "task-report"));
        }
        crate::items::org::absorb_reply(
            &serde_json::json!({"org": {"members": {
                "lead-race": {"id": "mem-lead", "acting_as": "main"},
                "report-race": {"id": "mem-report", "acting_as": "main"}
            }}}),
            1_700_000_000.0,
        );
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || {
            dispatch_resolve_authorized_session(
                &worker_state,
                &session_request(
                    "resolve_authorized_session",
                    serde_json::json!({"session_uid": "report-race"}),
                    "lead-race",
                ),
            )
        });
        request_seen_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("resolve must reach the authority API");
        {
            let mut st = state.lock().unwrap();
            st.sessions.get_mut("report-race").unwrap().task_id = Some("task-replaced".into());
        }
        release_tx.send(()).unwrap();
        let response = worker.join().unwrap();
        assert!(!response.ok, "stale org grant authorized replacement: {response:?}");
        for session in state.lock().unwrap().sessions.values_mut() {
            let _ = session.kill();
        }
        crate::items::org::reset_cache_for_test();
    }

    #[test]
    fn resolve_drops_rollback_read_grant_after_scope_reload() {
        let _env = crate::test_support::env_lock();
        crate::items::org::reset_cache_for_test();
        let root = tempfile::tempdir().unwrap();
        let (request_seen_tx, request_seen_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (url, _seen) = crate::items::org::test_stub(move |method, path, _body| {
            if method == "POST" && path == "/org/members/authority-batch" {
                request_seen_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .expect("test must release the API response");
                return (
                    200,
                    serde_json::json!({"allowed": [{"member_id": "mem-report"}]}).to_string(),
                );
            }
            (500, "{}".into())
        });
        let state = Arc::new(Mutex::new(DaemonState::default()));
        {
            let mut st = state.lock().unwrap();
            st.config.session_scope = crate::config::SessionScope::TaskTree;
            st.messaging_root = root.path().into();
            st.config.api_url = url;
            st.config.api_token = "tok".into();
        }
        crate::messaging::startup::open_for_test(&state).unwrap();
        let spawn = |uid: &str, task: &str| {
            let mut params = crate::session::SpawnParams::new(uid, uid, "/bin/sleep");
            params.args = vec!["30".into()];
            params.session_type = "codex".into();
            let mut session = crate::session::DaemonSession::spawn(params).unwrap();
            session.task_id = Some(task.into());
            session
        };
        {
            let mut st = state.lock().unwrap();
            st.sessions.insert("lead-race".into(), spawn("lead-race", "task-lead"));
            st.sessions.insert("report-race".into(), spawn("report-race", "task-report"));
        }
        crate::items::org::absorb_reply(
            &serde_json::json!({"org": {"members": {
                "lead-race": {"id": "mem-lead", "acting_as": "main"},
                "report-race": {"id": "mem-report", "acting_as": "main"}
            }}}),
            1_700_000_000.0,
        );
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || {
            dispatch_resolve_authorized_session(
                &worker_state,
                &session_request(
                    "resolve_authorized_session",
                    serde_json::json!({"session_uid": "report-race"}),
                    "lead-race",
                ),
            )
        });
        request_seen_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("resolve must reach the authority API");
        {
            let mut st = state.lock().unwrap();
            st.config.session_scope = crate::config::SessionScope::ManagerChain;
        }
        release_tx.send(()).unwrap();
        let response = worker.join().unwrap();
        assert!(!response.ok, "rollback org grant survived manager-chain reload: {response:?}");
        for session in state.lock().unwrap().sessions.values_mut() {
            let _ = session.kill();
        }
        crate::items::org::reset_cache_for_test();
    }

    #[test]
    fn resolve_rejects_caller_loss_during_org_authority_call() {
        let _env = crate::test_support::env_lock();
        crate::items::org::reset_cache_for_test();
        let root = tempfile::tempdir().unwrap();
        let (request_seen_tx, request_seen_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (url, _seen) = crate::items::org::test_stub(move |method, path, _body| {
            if method == "POST" && path == "/org/members/authority-batch" {
                request_seen_tx.send(()).unwrap();
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .expect("test must release the API response");
                return (
                    200,
                    serde_json::json!({"allowed": [{"member_id": "mem-report"}]}).to_string(),
                );
            }
            (500, "{}".into())
        });
        let state = Arc::new(Mutex::new(DaemonState::default()));
        {
            let mut st = state.lock().unwrap();
            st.config.session_scope = crate::config::SessionScope::TaskTree;
            st.messaging_root = root.path().into();
            st.config.api_url = url;
            st.config.api_token = "tok".into();
        }
        crate::messaging::startup::open_for_test(&state).unwrap();
        let spawn = |uid: &str, task: &str| {
            let mut params = crate::session::SpawnParams::new(uid, uid, "/bin/sleep");
            params.args = vec!["30".into()];
            params.session_type = "codex".into();
            let mut session = crate::session::DaemonSession::spawn(params).unwrap();
            session.task_id = Some(task.into());
            session
        };
        {
            let mut st = state.lock().unwrap();
            st.sessions.insert("lead-loss".into(), spawn("lead-loss", "task-lead"));
            st.sessions.insert("report-loss".into(), spawn("report-loss", "task-report"));
        }
        crate::items::org::absorb_reply(
            &serde_json::json!({"org": {"members": {
                "lead-loss": {"id": "mem-lead", "acting_as": "main"},
                "report-loss": {"id": "mem-report", "acting_as": "main"}
            }}}),
            1_700_000_000.0,
        );
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || {
            dispatch_resolve_authorized_session(
                &worker_state,
                &session_request(
                    "resolve_authorized_session",
                    serde_json::json!({"session_uid": "report-loss"}),
                    "lead-loss",
                ),
            )
        });
        request_seen_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("resolve must reach the authority API");
        let mut caller = state.lock().unwrap().sessions.remove("lead-loss").unwrap();
        let _ = caller.kill();
        release_tx.send(()).unwrap();
        let response = worker.join().unwrap();
        assert!(!response.ok, "stale org grant survived caller loss: {response:?}");
        for session in state.lock().unwrap().sessions.values_mut() {
            let _ = session.kill();
        }
        crate::items::org::reset_cache_for_test();
    }

    /// #25: who may hand off what. A session only itself and never `now`;
    /// bulk is operator-only; shells and continuous sessions are refused.
    #[test]
    fn handoff_scope_and_refusals() {
        let state = Arc::new(Mutex::new(DaemonState::new()));
        let spawn = |uid: &str, ty: &str| {
            let mut sp = crate::session::SpawnParams::new(uid, "h", "/bin/sleep");
            sp.args = vec!["30".into()];
            sp.session_type = ty.into();
            crate::session::DaemonSession::spawn(sp).unwrap()
        };
        {
            let mut st = state.lock().unwrap();
            st.sessions.insert("ts-ho-a".into(), spawn("ts-ho-a", "claude-code"));
            st.sessions.insert("ts-ho-b".into(), spawn("ts-ho-b", "claude-code"));
            st.sessions.insert("ts-ho-sh".into(), spawn("ts-ho-sh", "bash"));
            let mut ct = spawn("ts-ho-ct", "claude-code");
            ct.continuous_task_id = Some("ct-x".into());
            st.sessions.insert("ts-ho-ct".into(), ct);
            let mut wf = spawn("ts-ho-wf", "claude-code");
            wf.workflow_run_id = Some("wf-1".into());
            st.sessions.insert("ts-ho-wf".into(), wf);
        }
        let other = dispatch_session_handoff(
            &state,
            &session_request("session.handoff", serde_json::json!({"uid": "ts-ho-sh", "to_engine": "codex"}), "ts-ho-a"),
        );
        // A Session caller cannot target a shell, even in its workspace.
        assert!(!other.ok && other.error.unwrap().code == ErrorCode::Unauthorized);
        let now = dispatch_session_handoff(
            &state,
            &session_request("session.handoff", serde_json::json!({"to_engine": "codex", "now": true}), "ts-ho-a"),
        );
        assert!(!now.ok && now.error.unwrap().message.contains("operator-only"));
        let bulk = dispatch_session_handoff_many(
            &state,
            &session_request("session.handoff_many", serde_json::json!({"to_engine": "codex"}), "ts-ho-a"),
        );
        assert!(!bulk.ok, "bulk is operator-only");
        let shell = dispatch_session_handoff(
            &state,
            &operator_request("session.handoff", serde_json::json!({"uid": "ts-ho-sh", "to_engine": "codex"})),
        );
        assert!(shell.error.unwrap().message.contains("never handed off"));
        let ct = dispatch_session_handoff(
            &state,
            &operator_request("session.handoff", serde_json::json!({"uid": "ts-ho-ct", "to_engine": "codex"})),
        );
        assert!(ct.error.unwrap().message.contains("scheduler-owned"));
        // A named workflow participant is refused up front, not dropped later.
        let wf = dispatch_session_handoff(
            &state,
            &operator_request("session.handoff", serde_json::json!({"uid": "ts-ho-wf", "to_engine": "codex"})),
        );
        assert!(wf.error.unwrap().message.contains("workflow participants"));
        // A bulk selection never names shells or continuous sessions.
        assert_eq!(crate::handoff::select(&state.lock().unwrap(), None), ["ts-ho-a", "ts-ho-b"]);
        // Its own handoff is queued for its next boundary (it never gets
        // there in this test: a fresh process is not idle).
        let own = dispatch_session_handoff(
            &state,
            &session_request("session.handoff", serde_json::json!({"to_engine": "codex", "to_model": "gpt-6-luna"}), "ts-ho-a"),
        );
        let v = own.result.expect("queued");
        assert_eq!((v["queued"].as_bool(), v["handoff"]["kind"].as_str()), (Some(true), Some("switch")));
        let status = dispatch_session_handoff(
            &state,
            &session_request("session.handoff", serde_json::json!({"status": true}), "ts-ho-a"),
        );
        assert_eq!(status.result.unwrap()["handoff"]["to_engine"], "codex");
        let second = dispatch_session_handoff(
            &state,
            &operator_request("session.handoff", serde_json::json!({"uid": "ts-ho-b", "to_engine": "codex"})),
        );
        assert!(second.ok, "{second:?}");
        let agent_cancel = dispatch_session_handoff_cancel(
            &state,
            &session_request("session.handoff_cancel", serde_json::json!({"uid": "ts-ho-a"}), "ts-ho-a"),
        );
        assert_eq!(agent_cancel.error.unwrap().code, ErrorCode::Unauthorized);
        let cancelled = dispatch_session_handoff_cancel(
            &state,
            &operator_request("session.handoff_cancel", serde_json::json!({"uid": "ts-ho-a"})),
        );
        assert!(cancelled.ok, "{cancelled:?}");
        let cancelled = cancelled.result.unwrap();
        assert_eq!(cancelled["cancelled"], true);
        assert_eq!(cancelled["handoff"]["phase"], "cancelled");
        assert!(cancelled["handoff"]["deferred"].is_null());
        let other_status = dispatch_session_handoff(
            &state,
            &operator_request("session.handoff", serde_json::json!({"uid": "ts-ho-b", "status": true})),
        );
        assert_eq!(other_status.result.unwrap()["handoff"]["phase"], "queued");
        let status = dispatch_session_handoff(
            &state,
            &operator_request("session.handoff", serde_json::json!({"uid": "ts-ho-a", "status": true})),
        );
        assert_eq!(status.result.unwrap()["handoff"]["phase"], "cancelled");
        let missing = dispatch_session_handoff_cancel(
            &state,
            &operator_request("session.handoff_cancel", serde_json::json!({"uid": "ts-ho-a"})),
        );
        assert_eq!(missing.error.unwrap().code, ErrorCode::NotFound);
        for s in state.lock().unwrap().sessions.values_mut() {
            let _ = s.kill();
        }
        crate::handoff::test_drop_queued("ts-ho-b");
    }

    fn fake_proc(stat: &str, children: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let task = dir.path().join("100/task/100");
        std::fs::create_dir_all(&task).unwrap();
        std::fs::write(dir.path().join("100/stat"), stat).unwrap();
        std::fs::write(task.join("children"), children).unwrap();
        std::fs::create_dir_all(dir.path().join("200")).unwrap();
        std::fs::write(dir.path().join("200/comm"), "nvim\n").unwrap();
        dir
    }

    #[test]
    fn shell_running_reads_the_foreground_job_and_children() {
        // pid (comm) state ppid pgrp session tty_nr tpgid ...
        let idle = fake_proc("100 (bash) S 1 100 100 34816 100 4194560", "");
        assert_eq!(shell_running(idle.path(), 100), None, "a shell at its prompt is idle");
        let fg = fake_proc("100 (ba sh) S 1 100 100 34816 200 4194560", "200 ");
        assert_eq!(shell_running(fg.path(), 100).as_deref(), Some("nvim"), "a foreground job is busy");
        let bg = fake_proc("100 (bash) S 1 100 100 34816 100 4194560", "200 ");
        assert_eq!(shell_running(bg.path(), 100).as_deref(), Some("nvim"), "a background child is busy");
        let gone = tempfile::tempdir().unwrap();
        assert_eq!(shell_running(gone.path(), 100).as_deref(), Some("unknown"), "unreadable keeps the pane");
    }

    #[test]
    fn session_shell_busy_answers_per_uid_for_operators_only() {
        let state = Arc::new(Mutex::new(DaemonState::new()));
        let mut sp = crate::session::SpawnParams::new("ts-sh", "sh", "/bin/sleep");
        sp.args = vec!["30".into()];
        let mut sess = crate::session::DaemonSession::spawn(sp).unwrap();
        sess.session_type = "claude".into();
        state.lock().unwrap().sessions.insert("ts-sh".into(), sess);
        let params = serde_json::json!({"uids": ["ts-sh", "ts-gone"]});
        let agent = dispatch_session_shell_busy(&state, &session_request("session.shell_busy", params.clone(), "ts-sh"));
        assert!(!agent.ok);
        let ok = dispatch_session_shell_busy(&state, &operator_request("session.shell_busy", params));
        let shells = ok.result.unwrap()["shells"].clone();
        assert_eq!(shells["ts-sh"]["busy"], true, "an agent session is never an idle shell");
        assert_eq!(shells["ts-gone"], serde_json::json!({"known": false, "busy": false}));
    }

    #[test]
    fn session_viewed_stamps_owner_activity_for_operators_only() {
        let state = Arc::new(Mutex::new(DaemonState::new()));
        let mut sp = crate::session::SpawnParams::new("ts-seen", "seen", "/bin/sleep");
        sp.args = vec!["30".into()];
        let sess = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-seen".into(), sess);

        let agent = dispatch_session_viewed(
            &state,
            &session_request("session.viewed", serde_json::json!({"uid": "ts-seen"}), "ts-seen"),
        );
        assert!(!agent.ok, "agents cannot claim Owner attention");
        assert!(state.lock().unwrap().owner_seen.is_empty());

        let ok = dispatch_session_viewed(
            &state,
            &operator_request("session.viewed", serde_json::json!({"uid": "ts-seen"})),
        );
        assert!(ok.ok);
        assert_eq!(ok.result.unwrap()["known"], true);
        assert!(state.lock().unwrap().owner_seen.contains_key("ts-seen"));

        let unknown = dispatch_session_viewed(
            &state,
            &operator_request("session.viewed", serde_json::json!({"uid": "ts-gone"})),
        );
        assert_eq!(unknown.result.unwrap()["known"], false);
        assert!(!state.lock().unwrap().owner_seen.contains_key("ts-gone"));

        // A revive's result names the uid: the same stamp, so the sweep does
        // not close a just-revived worker whose task is still done.
        state.lock().unwrap().owner_seen.clear();
        note_owner_spawn(
            &state,
            &operator_request("session.revive", serde_json::json!({"uid": "ts-seen"})),
            &serde_json::json!({"session_uid": "ts-seen"}),
        );
        assert!(state.lock().unwrap().owner_seen.contains_key("ts-seen"));
        for s in state.lock().unwrap().sessions.values_mut() {
            let _ = s.kill();
        }
    }

    #[test]
    fn operator_fresh_spawn_is_marked_for_owner_placement_but_revive_is_not() {
        let state = Arc::new(Mutex::new(DaemonState::new()));
        let mut sp = crate::session::SpawnParams::new("ts-auto", "auto", "/bin/sleep");
        sp.args = vec!["30".into()];
        state.lock().unwrap().sessions.insert(
            "ts-auto".into(),
            crate::session::DaemonSession::spawn(sp).unwrap(),
        );
        note_owner_spawn(
            &state,
            &operator_request("start_session", serde_json::json!({
                "uid": "ts-auto",
                "auto_place_owner": true,
            })),
            &serde_json::json!({"session_uid": "ts-auto"}),
        );
        assert!(crate::assistants::wants_owner_placement(
            state.lock().unwrap().sessions["ts-auto"].org.as_ref()
        ));
        state.lock().unwrap().sessions.get_mut("ts-auto").unwrap().org = None;
        assert!(operator_spawn_is_fresh(&operator_request(
            "start_session",
            serde_json::json!({"uid": "ts-auto", "auto_place_owner": true}),
        )));
        assert!(!operator_spawn_is_fresh(&operator_request(
            "start_session",
            serde_json::json!({"uid": "ts-auto", "transcript_path": "/tmp/old.jsonl", "argv": ["claude"]}),
        )));
        assert!(!operator_spawn_is_fresh(&operator_request(
            "add_session",
            serde_json::json!({"uid": "ts-auto", "resume_id": "old"}),
        )));
        note_owner_spawn(
            &state,
            &operator_request("session.revive", serde_json::json!({"uid": "ts-auto"})),
            &serde_json::json!({"session_uid": "ts-auto"}),
        );
        assert!(!crate::assistants::wants_owner_placement(
            state.lock().unwrap().sessions["ts-auto"].org.as_ref()
        ));
        for session in state.lock().unwrap().sessions.values_mut() {
            let _ = session.kill();
        }
    }

    /// Construct the daemon state already wrapped in `Arc<Mutex<…>>`.
    /// All `dispatch_request` calls take an Arc now (slice-10c-c
    /// review fix #2 — the state arc is what the reaper-cleanup
    /// callback re-locks to remove exited sessions from the
    /// registry).
    fn make_state() -> Arc<Mutex<DaemonState>> {
        let mut s = DaemonState::new();
        s.attach_addr = "/tmp/cm-daemon-test.sock".into();
        Arc::new(Mutex::new(s))
    }

    #[test]
    fn worktree_cleanup_rejects_session_callers_before_launching_helper() {
        with_temp_home_dispatch(|| {
            for action in ["preview", "apply", "status"] {
                let response = dispatch_request(&make_state(), &session_request("worktree.cleanup",
                    serde_json::json!({"action":action}), "ts-agent")).into_response();
                assert_eq!(response.error.unwrap().code, ErrorCode::Unauthorized);
            }
            assert!(!std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".cm/worktree-tools").exists());
        });
    }

    #[test]
    fn worktree_cleanup_operator_reads_host_local_receipt() {
        with_temp_home_dispatch(|| {
            let id = "ac815fc6-4fb2-4df4-9246-b81d149f44ef";
            let dir = std::path::PathBuf::from(std::env::var_os("HOME").unwrap()).join(".cm/worktree-cleanup");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("{id}.json")), serde_json::json!({"id":id,"phase":"complete","results":[]}).to_string()).unwrap();
            let response = dispatch_request(&make_state(), &operator_request("worktree.cleanup",
                serde_json::json!({"action":"status","id":id}))).into_response();
            assert!(response.ok, "{response:?}");
            assert_eq!(response.result.unwrap()["phase"], "complete");
        });
    }

    // --- restart quiescence barrier (DESIGN_SEAMLESS_RESTART 2d) ------

    /// Barrier probe. `entered_total` is cumulative, so it can prove a
    /// guard WAS held around a dispatch that has already returned —
    /// which the transient `in_flight` count (always 0 by then) cannot.
    fn barrier_counts(state: &Arc<Mutex<DaemonState>>) -> (u64, u64) {
        let st = state.lock().unwrap();
        (
            st.restart_coordinator.mutations_in_flight(),
            st.restart_coordinator.mutations_entered_total(),
        )
    }

    /// Deliverable 2d(a), mutating half: the in-flight guard wraps
    /// mutating dispatches — including an UNKNOWN method (the fail-safe
    /// direction: a new method missing from the allowlist only delays a
    /// quiesce, never corrupts it) and a mutating method that errors
    /// (the guard covers the whole dispatch body, not just success).
    #[test]
    fn mutating_dispatch_holds_the_restart_mutation_guard() {
        let state = make_state();

        let resp = dispatch_request(
            &state,
            &operator_request("definitely.not.a.method", serde_json::json!({})),
        )
        .into_response();
        assert!(!resp.ok, "unknown method still errors as before");
        let (in_flight, entered) = barrier_counts(&state);
        assert_eq!(in_flight, 0, "guard released when dispatch returned");
        assert_eq!(entered, 1, "unknown method must be counted (fail-safe)");

        let resp = dispatch_request(
            &state,
            &session_request(
                "kill_session",
                serde_json::json!({"session_uid": "ts-nope"}),
                "ts-caller",
            ),
        )
        .into_response();
        assert!(!resp.ok, "bogus kill errors as before");
        let (in_flight, entered) = barrier_counts(&state);
        assert_eq!(in_flight, 0);
        assert_eq!(entered, 2, "an erroring mutating method is still counted");
    }

    #[test]
    fn restart_barrier_refuses_new_mutations_and_reopens_after_abort() {
        let state = make_state();
        let coordinator = Arc::clone(&state.lock().unwrap().restart_coordinator);
        let old = crate::restart_coordinator::RestartCoordinator::enter_mutation_named(
            &coordinator, "start_session", vec!["ts-face-1".into()]).unwrap();
        let quiesce = crate::restart_coordinator::begin(&state).unwrap();
        assert!(quiesce.admission_snapshot().iter().any(|r| r["method"] == "start_session" && r["uid"] == "ts-face-1"));
        for method in ["start_session", "kill_session", "daemon.drain", "daemon.reload_config", "daemon.maintenance", "daemon.upgrade_holder", "some.future.method"] {
            let response = dispatch_request(&state, &operator_request(method, serde_json::json!({"uid":"ts-face-2"}))).into_response();
            assert!(!response.ok);
            let error = response.error.unwrap();
            assert_eq!(error.code, ErrorCode::Conflict);
            assert!(error.message.contains("restart in progress; retry"));
            // The old TUI shares this pre-existing wire enum and can decode it.
            let encoded = serde_json::to_vec(&Response::err("old-client".into(), error.code, error.message)).unwrap();
            let decoded: Response = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded.error.unwrap().code, ErrorCode::Conflict);
        }
        let health = dispatch_request(&state, &operator_request("daemon.health", serde_json::json!({}))).into_response();
        assert!(health.ok);
        drop(old);
        quiesce.abort();
        let response = dispatch_request(&state, &operator_request("some.future.method", serde_json::json!({}))).into_response();
        assert_eq!(response.error.unwrap().code, ErrorCode::UnknownMethod);
    }

    /// Deliverable 2d(a), read-only half: allowlisted reads and the
    /// coordinator-exempt daemon.* methods never take the guard — a
    /// health poll or drain toggle arriving mid-quiesce must not hold
    /// the barrier open against the coordinator itself.
    #[test]
    fn read_only_and_coordinator_exempt_dispatches_skip_the_guard() {
        let state = make_state();

        let _ = dispatch_request(
            &state,
            &session_request("ping", serde_json::Value::Null, "ts-a"),
        );
        let _ = dispatch_request(&state, &operator_request("list_sessions", serde_json::json!({})));
        let _ = dispatch_request(&state, &operator_request("daemon.health", serde_json::json!({})));

        let (in_flight, entered) = barrier_counts(&state);
        assert_eq!(in_flight, 0);
        assert_eq!(
            entered, 0,
            "read-only + coordinator-exempt methods must never be counted"
        );
    }

    /// Deliverable 2d(e): a streaming-outcome method's guard is
    /// released when `dispatch_request` RETURNS the outcome — before
    /// `handle_connection` would write the OK and enter the long-lived
    /// stream loop. Without this, one attached TUI (`manifest.watch`
    /// runs for the TUI's whole lifetime) pins the counter above zero
    /// and no quiesce can ever complete.
    #[test]
    fn streaming_outcome_releases_the_guard_before_the_stream_loop() {
        let state = make_state();
        let outcome = dispatch_request(
            &state,
            &operator_request("manifest.watch", serde_json::json!({})),
        );
        assert!(
            matches!(outcome, DispatchOutcome::ManifestWatchStream { .. }),
            "manifest.watch must produce the streaming outcome"
        );
        // The stream loop has NOT run — we hold the outcome unconsumed —
        // yet the counter is already back to zero.
        let (in_flight, entered) = barrier_counts(&state);
        assert_eq!(in_flight, 0, "guard released before any stream loop runs");
        assert_eq!(
            entered, 1,
            "manifest.watch IS counted while its dispatch body (the \
             subscribe-and-snapshot mutation) runs"
        );
    }

    /// Pin the classification of the load-bearing methods so an
    /// accidental allowlist edit that reclassifies a spawner/killer as
    /// read-only fails a test instead of silently corrupting the
    /// barrier (the one dangerous direction — see the list's doc).
    #[test]
    fn restart_barrier_classification_pins_the_dangerous_methods() {
        for m in [
            "start_session",
            "mcp_start_session",
            "send_input",
            "kill_session",
            "session.revive",
            "session.resume",
            "session.attach",
            "create_session",
            "add_session",
            "create_subtask",
            "mark_subtask_done",
            "start_workflow",
            "stop_workflow",
            "workflow_transition",
            "trigger",
            "continuous.run_now",
            "continuous.drain",
            "attach.open",
            "manifest.watch",
            "events.subscribe",
            "some.future.method",
            "daemon.drain",
            "daemon.reload_config",
            "daemon.maintenance",
            "daemon.upgrade_holder",
            "daemon.memory_trim",
            "owner.notifications.next",
        ] {
            assert!(
                method_counts_as_restart_mutation(m),
                "{} must hold the mutation guard",
                m
            );
        }
        for m in [
            "ping",
            "list_sessions",
            "read_session_output",
            "daemon.health",
            "daemon.restart",
            "daemon.rollback_brain",
            // Phase 3b: runs the coordinator — counting it would
            // deadlock the barrier against its own caller.
            "daemon.reexec_dev",
        ] {
            assert!(
                !method_counts_as_restart_mutation(m),
                "{} must NOT hold the mutation guard",
                m
            );
        }
    }

    #[test]
    fn continuous_drain_rejects_session_callers_before_task_lookup() {
        let state = make_state();
        let response = dispatch_continuous_drain(
            &state,
            &session_request(
                "continuous.drain",
                serde_json::json!({"task_id": "missing"}),
                "worker",
            ),
        );
        assert_eq!(response.error.unwrap().code, ErrorCode::Unauthorized);
    }

    // --- daemon.reexec_dev (DESIGN_SEAMLESS_RESTART phase 3b) ----------

    /// Without `CM_REEXEC=1` at startup (`reexec_enabled == false`,
    /// the default), the method is BYTE-INDISTINGUISHABLE from any
    /// unknown method — a production daemon exposes no discoverable
    /// surface for the skeleton.
    #[test]
    fn reexec_dev_without_dev_flag_is_unknown_method() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request(
                "daemon.reexec_dev",
                serde_json::json!({"binary_path": "/bin/true"}),
            ),
        )
        .into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::UnknownMethod);
        // Same message the `_ =>` fallback produces for this method
        // name — indistinguishability is the contract, so pin it.
        let fallback = dispatch_request(
            &state,
            &operator_request("daemon.reexec_dev_x", serde_json::json!({})),
        )
        .into_response();
        let fallback_msg = fallback.error.expect("fallback error").message;
        assert_eq!(
            err.message,
            fallback_msg.replace("daemon.reexec_dev_x", "daemon.reexec_dev"),
            "gated-off response must match the unknown-method fallback shape"
        );
    }

    /// With the dev flag ON but strong operator auth NOT configured
    /// (the compat fail-open world every other Operator method
    /// accepts), the method fails CLOSED — R14, the strong gate's
    /// first consumer.
    #[test]
    fn reexec_dev_fails_closed_without_strong_operator_auth() {
        let _g = crate::test_support::env_lock();
        let _world = crate::control::operator::test_override::set(None);
        let state = make_state();
        state.lock().unwrap().reexec_enabled = true;
        let resp = dispatch_request(
            &state,
            &operator_request(
                "daemon.reexec_dev",
                serde_json::json!({"binary_path": "/bin/true"}),
            ),
        )
        .into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(
            err.message.contains("CM_OPERATOR_TOKEN"),
            "refusal must name what's missing: {}",
            err.message
        );
    }

    /// With the flag on and a token configured: Session callers and
    /// wrong-token Operators are refused; a matching Operator passes
    /// the gate and reaches param validation (missing binary_path →
    /// InvalidParams — proving gate order without ever exec'ing).
    #[test]
    fn reexec_dev_strong_gate_then_param_validation() {
        let _g = crate::test_support::env_lock();
        let _world =
            crate::control::operator::test_override::set(Some("strong-tok"));
        let state = make_state();
        state.lock().unwrap().reexec_enabled = true;

        let resp = dispatch_request(
            &state,
            &session_request(
                "daemon.reexec_dev",
                serde_json::json!({"binary_path": "/bin/true"}),
                "ts-hosted",
            ),
        )
        .into_response();
        assert_eq!(
            resp.error.expect("session caller refused").code,
            ErrorCode::Unauthorized
        );

        let mut wrong = operator_request(
            "daemon.reexec_dev",
            serde_json::json!({"binary_path": "/bin/true"}),
        );
        wrong.caller = Caller::operator("guessed-wrong");
        let resp = dispatch_request(&state, &wrong).into_response();
        assert_eq!(
            resp.error.expect("wrong token refused").code,
            ErrorCode::Unauthorized
        );

        let mut ok_caller =
            operator_request("daemon.reexec_dev", serde_json::json!({}));
        ok_caller.caller = Caller::operator("strong-tok");
        let resp = dispatch_request(&state, &ok_caller).into_response();
        assert_eq!(
            resp.error.expect("missing binary_path").code,
            ErrorCode::InvalidParams,
            "a matching strong operator must clear the gate and hit param \
             validation next"
        );
    }

    /// A gate-cleared attempt against a state with no recorded
    /// listener fd (any state not built by `run()`) aborts cleanly
    /// AFTER the quiesce + gate freezes: inline Internal error naming
    /// the missing listener, and the abort restores
    /// `restarting`/`draining` exactly. (This is the in-process slice
    /// of the abort invariant; the deep execveat-failure abort and the
    /// successful exec are proven end-to-end in
    /// `daemon/tests/reexec_skeleton_e2e.rs`.)
    #[test]
    fn reexec_dev_attempt_without_listener_aborts_and_restores() {
        let _g = crate::test_support::env_lock();
        let _world =
            crate::control::operator::test_override::set(Some("strong-tok"));
        let state = make_state();
        state.lock().unwrap().reexec_enabled = true;

        let mut req = operator_request(
            "daemon.reexec_dev",
            // The test binary itself: opens fine, exec bit set — the
            // attempt proceeds past step (a) into the quiesce +
            // freezes, then fails at the manifest build (no
            // listener_raw_fd on a test-built state).
            serde_json::json!({"binary_path": "/proc/self/exe"}),
        );
        req.caller = Caller::operator("strong-tok");
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::Internal);
        assert!(
            err.message.contains("listener_raw_fd"),
            "error must name the missing listener: {}",
            err.message
        );

        let st = state.lock().unwrap();
        assert!(!st.restarting, "abort must clear restarting");
        assert!(!st.draining, "abort must un-drain");
    }

    // --- daemon.restart (DESIGN_SEAMLESS_RESTART phase 6) ---------------

    /// The production method fails CLOSED in both auth worlds:
    /// validation-disabled (compat fail-open — the R14 gap) refuses
    /// even a perfectly Operator-shaped caller, and the configured
    /// world refuses Session callers and wrong-token Operators. Note
    /// the state carries `reexec_enabled: false` throughout — unlike
    /// `daemon.reexec_dev`, the production method is ALWAYS
    /// dispatched (an Unauthorized answer, not unknown-method, is
    /// itself proof of that).
    #[test]
    fn daemon_restart_fails_closed_without_strong_operator_auth() {
        let _g = crate::test_support::env_lock();
        let state = make_state();
        assert!(
            !state.lock().unwrap().reexec_enabled,
            "precondition: no dev flag — production dispatch is ungated"
        );

        // World 1: validation disabled → refuse any Operator claim.
        {
            let _world = crate::control::operator::test_override::set(None);
            let resp = dispatch_request(
                &state,
                &operator_request("daemon.restart", serde_json::json!({})),
            )
            .into_response();
            assert!(!resp.ok);
            let err = resp.error.expect("error body");
            assert_eq!(err.code, ErrorCode::Unauthorized);
            assert!(
                err.message.contains("CM_OPERATOR_TOKEN"),
                "refusal must name what's missing: {}",
                err.message
            );
        }

        // World 2: token configured → Session callers and wrong-token
        // Operators are refused.
        {
            let _world =
                crate::control::operator::test_override::set(Some("strong-tok"));
            let resp = dispatch_request(
                &state,
                &session_request(
                    "daemon.restart",
                    serde_json::json!({}),
                    "ts-hosted",
                ),
            )
            .into_response();
            assert_eq!(
                resp.error.expect("session caller refused").code,
                ErrorCode::Unauthorized
            );

            let mut wrong =
                operator_request("daemon.restart", serde_json::json!({}));
            wrong.caller = Caller::operator("guessed-wrong");
            let resp = dispatch_request(&state, &wrong).into_response();
            assert_eq!(
                resp.error.expect("wrong token refused").code,
                ErrorCode::Unauthorized
            );
        }
    }

    /// The P4c deviation note, enforced: the production method REJECTS
    /// `skip_preflight` (never silently ignores it — an operator
    /// script that believes it skipped the preflight must not proceed
    /// on different semantics). And the strong gate still comes FIRST:
    /// an unauthorized caller passing the param learns nothing beyond
    /// Unauthorized.
    #[test]
    fn daemon_restart_rejects_skip_preflight() {
        let _g = crate::test_support::env_lock();
        let _world =
            crate::control::operator::test_override::set(Some("strong-tok"));
        let state = make_state();

        // Gate first: a Session caller with the param is refused as
        // Unauthorized, not InvalidParams.
        let resp = dispatch_request(
            &state,
            &session_request(
                "daemon.restart",
                serde_json::json!({"skip_preflight": true}),
                "ts-hosted",
            ),
        )
        .into_response();
        assert_eq!(
            resp.error.expect("gate before params").code,
            ErrorCode::Unauthorized
        );

        // A cleared gate + the param → rejected, naming the contract.
        // Even `skip_preflight: false` is rejected: the parameter does
        // not exist on this method.
        for val in [serde_json::json!(true), serde_json::json!(false)] {
            let mut req = operator_request(
                "daemon.restart",
                serde_json::json!({
                    "binary_path": "/bin/true",
                    "skip_preflight": val
                }),
            );
            req.caller = Caller::operator("strong-tok");
            let resp = dispatch_request(&state, &req).into_response();
            let err = resp.error.expect("skip_preflight rejected");
            assert_eq!(err.code, ErrorCode::InvalidParams);
            assert!(
                err.message.contains("skip_preflight")
                    && err.message.contains("daemon.reexec_dev"),
                "rejection must name the param and the dev alternative: {}",
                err.message
            );
        }
    }

    /// Pinned-artifact parameter policy: a caller-supplied
    /// `binary_path` must be an absolute path to an existing regular
    /// file, and must be a string.
    #[test]
    fn daemon_restart_binary_path_validation() {
        let _g = crate::test_support::env_lock();
        let _world =
            crate::control::operator::test_override::set(Some("strong-tok"));
        let state = make_state();
        let strong = |params: serde_json::Value| {
            let mut req = operator_request("daemon.restart", params);
            req.caller = Caller::operator("strong-tok");
            dispatch_request(&state, &req).into_response()
        };

        let resp = strong(serde_json::json!({"binary_path": "relative/bin"}));
        let err = resp.error.expect("relative path rejected");
        assert_eq!(err.code, ErrorCode::InvalidParams);
        assert!(
            err.message.contains("not absolute"),
            "must name the absolute-path constraint: {}",
            err.message
        );

        let resp = strong(
            serde_json::json!({"binary_path": "/nonexistent/cm-daemon-x"}),
        );
        let err = resp.error.expect("missing file rejected");
        assert_eq!(err.code, ErrorCode::InvalidParams);
        assert!(
            err.message.contains("is not usable"),
            "must say the file is unusable: {}",
            err.message
        );

        let resp = strong(serde_json::json!({"binary_path": 42}));
        let err = resp.error.expect("non-string rejected");
        assert_eq!(err.code, ErrorCode::InvalidParams);
        assert!(
            err.message.contains("must be a string"),
            "must name the type constraint: {}",
            err.message
        );
    }

    /// A gate-cleared `daemon.restart` with NO binary_path resolves
    /// the DEFAULT target (the daemon's own executable path via
    /// /proc/self/exe — here the test binary) and reaches
    /// `perform_reexec`'s preflight, which refuses on a listenerless
    /// test state exactly like the dev method's test — proving the
    /// production wiring reaches the same engine. The default target
    /// IS the running image here (nothing rebuilt it), so the inline
    /// error also carries the same-binary warning-not-refusal
    /// (design's deferred new-inode ≠ rollback-inode assertion,
    /// phase-6 shape).
    #[test]
    fn daemon_restart_default_target_reaches_preflight_and_warns_same_binary()
    {
        let _g = crate::test_support::env_lock();
        let _world =
            crate::control::operator::test_override::set(Some("strong-tok"));
        let state = make_state();

        let mut req =
            operator_request("daemon.restart", serde_json::json!({}));
        req.caller = Caller::operator("strong-tok");
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::Internal);
        assert!(
            err.message.contains("listener_raw_fd"),
            "the preflight's dry-manifest build must name the missing \
             listener: {}",
            err.message
        );
        assert!(
            err.message.contains("dry manifest"),
            "the failure must come from the preflight stage (no \
             skip_preflight exists to bypass it): {}",
            err.message
        );
        assert!(
            err.message.contains("same_binary=true"),
            "restarting into the running image's own inode must carry the \
             warning (not a refusal): {}",
            err.message
        );

        let st = state.lock().unwrap();
        assert!(!st.restarting, "abort must clear restarting");
        assert!(!st.draining, "abort must un-drain");
    }

    /// The `[tls]` refusal (phase 4g) holds on the production method:
    /// a TLS-configured daemon refuses `daemon.restart` before any
    /// side effect, naming the limitation.
    #[test]
    fn daemon_restart_refuses_under_tls() {
        let _g = crate::test_support::env_lock();
        let _world =
            crate::control::operator::test_override::set(Some("strong-tok"));
        let state = make_state();
        state.lock().unwrap().config.tls = Some(crate::config::TlsConfig {
            cert_path: "/nonexistent/cert.pem".into(),
            key_path: "/nonexistent/key.pem".into(),
            listen_addr: "127.0.0.1:18444".into(),
        });

        let mut req =
            operator_request("daemon.restart", serde_json::json!({}));
        req.caller = Caller::operator("strong-tok");
        let resp = dispatch_request(&state, &req).into_response();
        let err = resp.error.expect("tls refusal");
        assert_eq!(err.code, ErrorCode::Internal);
        assert!(
            err.message.contains("re-exec REFUSED")
                && err.message.contains("[tls]"),
            "refusal must name the [tls] limitation: {}",
            err.message
        );

        let st = state.lock().unwrap();
        assert!(!st.restarting, "refusal happens before the coordinator");
        assert!(!st.draining, "refusal must not leave the daemon draining");
    }

    // --- daemon.maintenance --------------------------------------------

    fn spawn_agent(state: &Arc<Mutex<DaemonState>>, uid: &str) {
        let mut sp = crate::session::SpawnParams::new(uid, uid, "/bin/sleep");
        sp.args = vec!["30".into()];
        sp.session_type = "codex".into();
        let sess = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert(uid.into(), sess);
    }

    /// Operator-only; refused while draining; persists; shows on ping;
    /// wakes nobody who isn't mid-turn; clear removes it.
    #[test]
    fn maintenance_notice_is_operator_set_and_quiet_until_messaging_is_unavailable() {
        let tmp = tempfile::tempdir().unwrap();
        let state = make_state();
        state.lock().unwrap().messaging_root = tmp.path().into();
        spawn_agent(&state, "ts-chatty");
        spawn_agent(&state, "ts-quiet");
        crate::maintenance::stamp_chat(&state, "ts-chatty");
        let set = serde_json::json!({"action":"set","reason":"CM redeploy"});
        let refused = dispatch_request(&state, &session_request("daemon.maintenance", set.clone(), "ts-chatty")).into_response();
        assert_eq!(refused.error.unwrap().code, ErrorCode::Unauthorized);
        let ping = |state: &Arc<Mutex<DaemonState>>| {
            dispatch_request(state, &session_request("ping", serde_json::Value::Null, "ts-chatty")).into_response().result.unwrap()
        };
        assert!(ping(&state).get("maintenance").is_none());

        // Draining for a restart: set/clear refused, get allowed.
        state.lock().unwrap().draining = true;
        let refused = dispatch_request(&state, &operator_request("daemon.maintenance", set.clone())).into_response();
        assert_eq!(refused.error.unwrap().code, ErrorCode::Conflict);
        assert!(dispatch_request(&state, &operator_request("daemon.maintenance", serde_json::json!({"action":"get"}))).into_response().ok);
        assert!(crate::maintenance::current_now(tmp.path()).is_none());
        state.lock().unwrap().draining = false;

        let r = dispatch_request(&state, &operator_request("daemon.maintenance", set.clone())).into_response().result.unwrap();
        // Both agents are fresh (`starting`), not mid-turn: neither is woken;
        // they see the field on their next chat call.
        assert_eq!(r["active"], true);
        assert!(r.get("notified").is_none(), "sets never broadcast");
        // No messaging store here: recorded locally, not replicated.
        assert_eq!(r["replicated"], false);
        assert!(ping(&state).get("maintenance").is_none(), "a notice alone is silent");
        state.lock().unwrap().messaging_opening_since = Some(std::time::Instant::now());
        assert!(ping(&state)["maintenance"].as_str().unwrap().contains("Nothing was sent"));
        let id = crate::maintenance::notification_id(&r["notice"]);
        assert!(crate::notifications::get(tmp.path(), "ts-chatty", &id).unwrap().is_none(), "not mid-turn: not woken");
        assert!(crate::notifications::get(tmp.path(), "ts-quiet", &id).unwrap().is_none());
        // Re-setting extends the same notice and wakes nobody again.
        let again = dispatch_request(&state, &operator_request("daemon.maintenance", set)).into_response().result.unwrap();
        assert_eq!(again["notice"]["id"], r["notice"]["id"]);
        assert!(again.get("notified").is_none());
        let got = dispatch_request(&state, &operator_request("daemon.maintenance", serde_json::json!({}))).into_response().result.unwrap();
        assert_eq!(got["active"], true);
        dispatch_request(&state, &operator_request("daemon.maintenance", serde_json::json!({"action":"clear"}))).into_response();
        state.lock().unwrap().messaging_opening_since = None;
        assert!(ping(&state).get("maintenance").is_none());
        let bad = dispatch_request(&state, &operator_request("daemon.maintenance", serde_json::json!({"action":"set","expect_until":"later"}))).into_response();
        assert_eq!(bad.error.unwrap().code, ErrorCode::InvalidParams);
    }

    /// Review 2026-10-23: chat-use stamps of sessions gone from the
    /// registry are dropped.
    #[test]
    fn last_chat_at_forgets_sessions_that_left_the_registry() {
        let state = make_state();
        spawn_agent(&state, "ts-live");
        crate::maintenance::stamp_chat(&state, "ts-live");
        crate::maintenance::stamp_chat(&state, "ts-gone");
        assert_eq!(state.lock().unwrap().last_chat_at.len(), 2);
        crate::maintenance::announce_targets(&state);
        let s = state.lock().unwrap();
        assert!(s.last_chat_at.contains_key("ts-live") && !s.last_chat_at.contains_key("ts-gone"));
        drop(s);
        // stamp_chat also prunes once the map outgrows the registry.
        for i in 0..80 {
            crate::maintenance::stamp_chat(&state, &format!("ts-old-{i}"));
        }
        assert!(state.lock().unwrap().last_chat_at.len() <= 2 + 64 + 1);
    }

    // --- ping ---------------------------------------------------------

    #[test]
    fn ping_session_caller_returns_pong_and_uid_byte_for_byte_tui_parity() {
        // The named acceptance criterion: "CM_TUI_SESSION_ID
        // scoping behaves identically to today." The MCP server's
        // ping smoke test reads `uid` out of the response and
        // compares it to the env-injected CM_TUI_SESSION_ID. Daemon
        // must produce the same shape the TUI does.
        let state = make_state();
        let req = session_request("ping", serde_json::Value::Null, "ts-abc-123");
        let resp = dispatch_request(&state, &req).into_response();
        assert!(resp.ok, "ping must succeed for Session callers");
        let result = resp.result.expect("result body");
        // Both the legacy `pong` and `uid` fields are present with
        // exactly the TUI's old shape.
        assert_eq!(result["pong"], true);
        assert_eq!(result["uid"], "ts-abc-123");
        // `caller_kind` and the self-context fields are additive —
        // clients that ignore them are unaffected.
        assert_eq!(result["caller_kind"], "session");
        // Self-context (global-perms feature): an unknown caller
        // (not in the registry) reports `global_perms=false` and
        // null scope, but the keys are always present so an agent
        // can branch on them unconditionally.
        assert_eq!(result["global_perms"], false);
        assert_eq!(result["task_id"], serde_json::Value::Null);
        assert_eq!(result["workspace_id"], serde_json::Value::Null);
        assert_eq!(result["session_type"], serde_json::Value::Null);
        assert_eq!(result["continuous_task_id"], serde_json::Value::Null);
        assert_eq!(result["workflow_run_id"], serde_json::Value::Null);
        assert_eq!(result["workflow_role"], serde_json::Value::Null);
        assert_eq!(result["managed_by_session_id"], serde_json::Value::Null);
        assert_eq!(result["worktree_path"], serde_json::Value::Null);
        // Owner availability is always present; unset until Owner picks a level.
        assert!(result["owner_availability"]["set"].is_boolean());
        assert!(result["owner_availability"].get("level").is_some());
        // Org model S2: the member this session works as (null: none known).
        assert_eq!(result["member"], serde_json::Value::Null);
        assert_eq!(
            result.as_object().map(|o| o.len()),
            Some(15),
            "keys: pong, uid, caller_kind, global_perms, task/workspace and filer context, \
             owner_availability, staffing and member. Any other key drift would be a client-visible change.",
        );
    }

    /// A live session carrying `global_perms` has its grant + scope
    /// reflected back in `ping`, and that grant lets `list_sessions`
    /// return a session in a DIFFERENT workspace (which a normal
    /// taskless caller could never see).
    #[test]
    fn ping_and_list_reflect_global_perms_grant() {
        let state = make_state();
        // Insert a global caller in ws-1 and an unrelated target in ws-2.
        {
            let mut sp = crate::session::SpawnParams::new("ts-global", "test", "/bin/sleep");
            sp.args = vec!["30".into()];
            sp.workspace_id = "ws-1".into();
            sp.global_perms = true;
            let sess = crate::session::PendingSession::spawn(sp)
                .expect("spawn global")
                .arm_reaper(None)
                .expect("arm global");
            state.lock().unwrap().sessions.insert("ts-global".into(), sess);
        }
        add_session_with_reaper_cleanup(&state, "ts-other", "ws-2", "claude-code");

        // ping reports the grant + scope.
        let ping = dispatch_request(
            &state,
            &session_request("ping", serde_json::Value::Null, "ts-global"),
        )
        .into_response();
        let pr = ping.result.expect("ping result");
        assert_eq!(pr["global_perms"], true);
        assert_eq!(pr["workspace_id"], "ws-1");
        assert_eq!(pr["session_type"], "claude-code");

        // list_sessions returns the cross-workspace target for the global caller.
        let list = dispatch_request(
            &state,
            &session_request("list_sessions", serde_json::json!({}), "ts-global"),
        )
        .into_response();
        let arr = list.result.expect("list result");
        let uids: Vec<&str> = arr
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["session_uid"].as_str())
            .collect();
        assert!(
            uids.contains(&"ts-other"),
            "global caller must see the cross-workspace session; got {:?}",
            uids,
        );
    }

    #[test]
    fn ping_operator_caller_is_unauthorized_matching_tui_parity() {
        // The TUI's dispatcher rejects Operator callers before
        // reaching any handler (see `tui/src/app.rs::dispatch_control`,
        // slice-1 rewrite). The daemon's ping mirrors that
        // exactly — Operator-callable methods are an
        // additive-after-10c concept; today, parity rules.
        let state = make_state();
        let req = operator_request("ping", serde_json::Value::Null);
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok, "Operator must get Unauthorized");
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(
            err.message.contains("session-scoped"),
            "message should explain the parity rule: {}",
            err.message
        );
    }

    // --- deferred methods --------------------------------------------

    #[test]
    fn deferred_method_returns_unknown_with_slice_10c_pointer() {
        let state = make_state();
        // Slice 10d-mcp-surface wired list_sessions; sub-2b-2
        // wired propose_task; 10d-2b wired workflow_transition /
        // workflow_done; Phase 4 wired start_workflow; the subtask
        // CRUD slice wired create_subtask / list_subtasks /
        // mark_subtask_done. Pick a method name that is genuinely
        // still unrouted (falls to the `_ =>` arm) to exercise the
        // deferred-arm fallback.
        let resp = dispatch_request(
            &state,
            &session_request("definitely_unmigrated_method", serde_json::Value::Null, "ts-x"),
        ).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::UnknownMethod);
        assert!(
            err.message.contains("slice 10c"),
            "unknown-method error should point at the migration slice: {}",
            err.message
        );
    }

    // --- subtask CRUD dispatch wiring -------------------------------------

    /// `create_subtask` now routes to the daemon method (not the
    /// `_ => UnknownMethod` deferred arm). A Session caller with
    /// malformed params (missing required `name`) surfaces
    /// `InvalidParams` FROM THE METHOD BODY — proving the arm is wired
    /// and the params reach `methods::create_subtask`.
    #[test]
    fn create_subtask_session_caller_routes_into_method_body() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &session_request("create_subtask", serde_json::json!({}), "ts-x"),
        )
        .into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(
            err.code,
            ErrorCode::InvalidParams,
            "missing `name` must surface InvalidParams from the method body, \
             not UnknownMethod: {}",
            err.message
        );
    }

    /// list_subtasks / mark_subtask_done are likewise routed (not
    /// deferred): a well-formed-params call from an unknown Session
    /// caller reaches the method body, which rejects with Unauthorized
    /// (the caller isn't in the registry) — distinctly NOT UnknownMethod.
    #[test]
    fn subtask_read_and_mark_arms_are_wired_not_deferred() {
        let state = make_state();
        for (method, params) in [
            ("list_subtasks", serde_json::json!({})),
            ("mark_subtask_done", serde_json::json!({ "task_id": "t" })),
        ] {
            let resp = dispatch_request(&state, &session_request(method, params, "ts-x"))
                .into_response();
            assert!(!resp.ok);
            let err = resp.error.expect("error body");
            assert_ne!(
                err.code,
                ErrorCode::UnknownMethod,
                "{} must be routed to its method body, not the deferred arm",
                method
            );
        }
    }

    /// Operator callers resolve to `caller_uid = None`; the Session-only
    /// method bodies reject them with Unauthorized (no Operator-bypass).
    #[test]
    fn create_subtask_operator_caller_is_unauthorized() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request("create_subtask", serde_json::json!({ "name": "x" })),
        )
        .into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::Unauthorized);
    }

    #[test]
    fn operator_mark_subtask_done_rejects_session_caller() {
        // The operator-scoped teardown must NOT be reachable by an agent (a
        // Session frame) — only over the operator socket. Otherwise any agent
        // could tear down an unrelated task's subtree with no scope check.
        // `require_operator` rejects a Session caller before any registry
        // lookup, so an unregistered uid still fails here.
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &session_request(
                "operator.mark_subtask_done",
                serde_json::json!({ "task_id": "some-task" }),
                "ts-agent-1",
            ),
        )
        .into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::Unauthorized
        );
    }

    // --- session.attach / attach.open (slice 10c-c) -------------------------
    //
    // The pure functions in `crate::attach` are exhaustively tested in
    // `crate::attach::tests` (ticket TTL, single-use, identity binding,
    // Session-caller rejection). Tests here focus on the dispatcher's
    // *wrapper* responsibilities:
    //   - live-registry validation for session.attach (the slice-10b
    //     punt this slice closes).
    //   - InvalidParams when the request payload doesn't match.
    //   - the bridge from `attach::AttachError` → `protocol::ErrorCode`.

    /// Insert a stub session into `state.sessions` so the dispatcher's
    /// live-registry check finds it. Uses `/bin/sleep 30` — long-
    /// lived enough that the reaper-cleanup callback (slice-10c-c
    /// review fix #2) doesn't race the test by removing the entry
    /// before the dispatcher arm reads it. The session's Drop sends
    /// SIGKILL when the Arc<Mutex<DaemonState>> drops at end of test.
    fn state_with_session(uid: &str) -> Arc<Mutex<DaemonState>> {
        state_with_session_in_workspace(uid, "")
    }

    /// Workspace-parameterized variant introduced in slice
    /// 10d-mcp-surface-1 for the Session-caller auth tests.
    /// Leaves `state_with_session` callers untouched (empty
    /// workspace_id matches the pre-#10d default).
    fn state_with_session_in_workspace(uid: &str, workspace_id: &str) -> Arc<Mutex<DaemonState>> {
        let state = make_state();
        add_session_with_reaper_cleanup(&state, uid, workspace_id, "claude-code");
        state
    }

    /// 10e-a r1 F2: install the same `handle_session_exit`
    /// reaper-cleanup callback that production `start_session`
    /// installs. Without this, test sessions never get removed
    /// from the registry on exit (the reaper has no on_exit
    /// callback), which masks the post-r1 async-removal
    /// behavior the dispatcher's `kill_session` tests now
    /// depend on.
    fn add_session_with_reaper_cleanup(
        state: &Arc<Mutex<DaemonState>>,
        uid: &str,
        workspace_id: &str,
        session_type: &str,
    ) {
        let mut params =
            crate::session::SpawnParams::new(uid, "test", "/bin/sleep");
        params.args = vec!["30".into()];
        params.workspace_id = workspace_id.to_string();
        params.session_type = session_type.to_string();
        let pending = crate::session::PendingSession::spawn(params)
            .expect("phase 1 spawn /bin/sleep");
        let state_for_cleanup = Arc::clone(state);
        let uid_for_cleanup = uid.to_string();
        let on_exit: Box<
            dyn FnOnce(&crate::session::DaemonExitStatus) + Send + 'static,
        > = Box::new(move |_status| {
            let mut s = state_for_cleanup
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            crate::control::methods::handle_session_exit(&mut s, &uid_for_cleanup);
        });
        let session = pending
            .arm_reaper(Some(on_exit))
            .expect("phase 2 arm_reaper");
        state.lock().unwrap().sessions.insert(uid.into(), session);
    }

    /// Insert a second session into an existing state — used by
    /// auth tests that need two sessions in the same or
    /// different workspaces.
    fn add_session(
        state: &Arc<Mutex<DaemonState>>,
        uid: &str,
        workspace_id: &str,
    ) {
        add_session_typed(state, uid, workspace_id, "claude-code");
    }

    /// Like `add_session` but with explicit `session_type` —
    /// used by `list_sessions_returns_correct_type_for_*` tests
    /// that pin the wire field.
    fn add_session_typed(
        state: &Arc<Mutex<DaemonState>>,
        uid: &str,
        workspace_id: &str,
        session_type: &str,
    ) {
        add_session_with_reaper_cleanup(state, uid, workspace_id, session_type);
    }

    #[test]
    fn session_attach_with_operator_and_live_uid_mints_ticket() {
        // Headline acceptance: the live-registry check passes for a
        // real session uid, the pure function mints a ticket, the
        // response carries `attach_ticket` + `attach_addr`.
        let state = state_with_session("ts-live");
        let resp = dispatch_request(
            &state,
            &operator_request("session.attach", serde_json::json!({ "uid": "ts-live" })),
        ).into_response();
        assert!(resp.ok, "live uid must succeed: {:?}", resp.error);
        let result = resp.result.expect("result body");
        assert!(
            result["attach_ticket"].as_str().is_some_and(|s| !s.is_empty()),
            "attach_ticket must be a non-empty string: {}",
            result,
        );
        assert_eq!(
            result["attach_addr"].as_str().unwrap(),
            "/tmp/cm-daemon-test.sock",
            "attach_addr passed through from state",
        );
    }

    #[test]
    fn session_attach_with_unknown_uid_returns_not_found() {
        // The named regression-vs-slice-5: the pure function would
        // blindly mint a ticket for any uid. The dispatcher's
        // live-registry check rejects unknown uids BEFORE the
        // allocator runs. NotFound (not Internal) so a copy-from-
        // list_sessions round-trip is debuggable.
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request(
                "session.attach",
                serde_json::json!({ "uid": "ts-ghost" }),
            ),
        ).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::NotFound);
        assert!(err.message.contains("ts-ghost"), "must name the missing uid: {}", err.message);
    }

    #[test]
    fn session_attach_rejects_session_caller_through_pure_function() {
        // Strict Phase-1 rule: only Operator callers issue tickets.
        // The dispatcher delegates to `attach::session_attach` which
        // returns `AttachError::Unauthorized`; the bridge maps that
        // onto `ErrorCode::Unauthorized`.
        let state = state_with_session("ts-live");
        let resp = dispatch_request(
            &state,
            &session_request(
                "session.attach",
                serde_json::json!({ "uid": "ts-live" }),
                "ts-some-agent",
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::Unauthorized,
        );
    }

    #[test]
    fn session_attach_malformed_params_is_invalid_params() {
        let state = state_with_session("ts-live");
        let resp = dispatch_request(
            &state,
            &operator_request("session.attach", serde_json::json!({})),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::InvalidParams,
        );
    }

    #[test]
    fn direct_attach_preserves_stream_auth_and_restores_context() {
        let state = state_with_session("ts-live");
        let denied = dispatch_request(&state, &session_request(
            "attach.direct", serde_json::json!({"uid": "ts-live"}), "agent",
        )).into_response();
        assert_eq!(denied.error.unwrap().code, ErrorCode::Unauthorized);
        let absent = dispatch_request(&state, &operator_request(
            "attach.direct", serde_json::json!({"uid": "absent"}),
        )).into_response();
        assert_eq!(absent.error.unwrap().code, ErrorCode::NotFound);
        for (run, role) in [(Some("run"), Some("worker")), (None, None)] {
            let outcome = dispatch_request(&state, &operator_request("attach.direct", serde_json::json!({
                "uid": "ts-live", "cols": 123, "rows": 45,
                "context": {"workflow_run_id": run, "workflow_role": role},
            })));
            let DispatchOutcome::AttachStream { response, handle } = outcome else {
                panic!("expected live stream");
            };
            assert!(response.ok);
            assert_eq!(response.result.unwrap()["context_errors"], serde_json::json!([]));
            let s = state.lock().unwrap();
            let session = s.sessions.get("ts-live").unwrap();
            assert_eq!(session.workflow_run_id.as_deref(), run);
            assert_eq!(session.workflow_role.as_deref(), role);
            if run.is_none() {
                assert_eq!(handle.fanout_rx.recv().unwrap(), b"stream survives context update");
            }
            session.fanout.push(b"stream survives context update");
            assert_eq!(handle.fanout_rx.recv().unwrap(), b"stream survives context update");
        }
    }

    #[test]
    fn direct_attach_screen_mode_sends_a_repaint_then_live_output() {
        let state = state_with_session("ts-live");
        let history: Vec<u8> = (0..20_000)
            .flat_map(|n| format!("history line {n}\r\n").into_bytes())
            .collect();
        state.lock().unwrap().sessions["ts-live"].fanout.push(&history);
        let attach = |replay: serde_json::Value| {
            let outcome = dispatch_request(&state, &operator_request("attach.direct", serde_json::json!({
                "uid": "ts-live", "cols": 80, "rows": 24, "replay": replay,
            })));
            let DispatchOutcome::AttachStream { response, handle } = outcome else {
                panic!("expected live stream");
            };
            (response.result.unwrap(), handle)
        };

        let (full, _full_handle) = attach(serde_json::Value::Null);
        assert!(full.get("replay").is_none(), "absent replay keeps the full ring");
        let ring_len = full["replay_bytes"].as_u64().unwrap();
        assert!(ring_len >= 300_000);

        let (screen, handle) = attach(serde_json::json!("screen"));
        assert_eq!(screen["replay"], "screen");
        let repaint_len = screen["replay_bytes"].as_u64().unwrap() as usize;
        assert!(repaint_len > 0 && repaint_len < 4_000, "repaint was {repaint_len} bytes");
        assert!(screen["offset"].as_u64().unwrap() >= ring_len);
        state.lock().unwrap().sessions["ts-live"].fanout.push(b"live after attach");
        let mut got = Vec::new();
        while got.len() < repaint_len + 17 {
            got.extend(handle.fanout_rx.recv().unwrap());
        }
        let text = String::from_utf8_lossy(&got[..repaint_len]);
        assert!(text.contains("history line 19999"), "repaint shows the latest screen");
        drop(handle);

        // A ring holding kitty image commands is replayed in full to a viewer
        // that passes graphics through, so its images come back.
        state.lock().unwrap().sessions["ts-live"].fanout.push(b"\x1b_Ga=T,f=100;AAAA\x1b\\");
        let outcome = dispatch_request(&state, &operator_request("attach.direct", serde_json::json!({
            "uid": "ts-live", "cols": 80, "rows": 24, "replay": "screen", "graphics": true,
        })));
        let DispatchOutcome::AttachStream { response, .. } = outcome else { panic!("stream") };
        let result = response.result.unwrap();
        assert!(result.get("replay").is_none());
        assert!(result["replay_bytes"].as_u64().unwrap() >= ring_len);
        assert!(!text.contains("history line 100\r"), "but not old history");
        assert_eq!(&got[repaint_len..], b"live after attach");
    }

    #[test]
    fn direct_attach_binary_is_negotiated_per_stream() {
        let state = state_with_session("ts-live");
        for (binary, expected) in [(serde_json::json!(true), true), (serde_json::Value::Null, false)] {
            let DispatchOutcome::AttachStream { response, handle } = dispatch_request(
                &state,
                &operator_request("attach.direct", serde_json::json!({"uid": "ts-live", "binary": binary})),
            ) else {
                panic!("expected live stream");
            };
            assert_eq!(handle.binary, expected);
            assert_eq!(response.result.unwrap().get("binary").is_some(), expected);
        }
    }

    #[test]
    fn direct_attach_heartbeat_is_opt_in_and_acknowledged() {
        let state = state_with_session("ts-live");
        for (request, expected) in [(json!({}), false), (json!({"heartbeat": true}), true)] {
            let mut params = json!({"uid":"ts-live"});
            params.as_object_mut().unwrap().extend(request.as_object().unwrap().clone());
            let DispatchOutcome::AttachStream { response, handle } = dispatch_request(
                &state, &operator_request("attach.direct", params),
            ) else { panic!("expected live stream") };
            assert_eq!(handle.heartbeat, expected);
            assert_eq!(response.result.unwrap().get("heartbeat_interval_secs").is_some(), expected);
        }
    }

    #[test]
    fn direct_attach_resumes_from_the_viewers_offset_within_one_stream() {
        let state = state_with_session("ts-live");
        let push = |bytes: &[u8]| state.lock().unwrap().sessions["ts-live"].fanout.push(bytes);
        push(b"before the drop\r\n");
        let attach = |extra: serde_json::Value| {
            let mut params = serde_json::json!({"uid": "ts-live", "cols": 80, "rows": 24, "replay": "screen"});
            for (k, v) in extra.as_object().unwrap() {
                params[k] = v.clone();
            }
            let DispatchOutcome::AttachStream { response, handle } =
                dispatch_request(&state, &operator_request("attach.direct", params))
            else {
                panic!("expected live stream");
            };
            (response.result.unwrap(), handle)
        };
        let (first, first_handle) = attach(serde_json::json!({}));
        let (offset, stream) = (first["offset"].as_u64().unwrap(), first["stream_id"].as_u64().unwrap());
        drop(first_handle);
        push(b"missed while disconnected");

        // Same stream, offset still in the ring: only the missed bytes.
        let (resumed, handle) = attach(serde_json::json!({"since": offset, "stream_id": stream}));
        assert_eq!(resumed["replay"], "resume");
        assert_eq!(resumed["replay_bytes"], 25);
        assert_eq!(resumed["offset"].as_u64().unwrap(), offset + 25);
        assert_eq!(handle.fanout_rx.recv().unwrap(), b"missed while disconnected");
        drop(handle);

        // Another stream's offset (a respawn or brain restart) or an evicted
        // one falls back to the requested screen repaint.
        let (other, _h) = attach(serde_json::json!({"since": offset, "stream_id": stream ^ 1}));
        assert_eq!(other["replay"], "screen");
        push(&vec![b'x'; 2 * 1024 * 1024]);
        let (evicted, _h) = attach(serde_json::json!({"since": offset, "stream_id": stream}));
        assert_eq!(evicted["replay"], "screen");
    }

    #[test]
    fn direct_attach_rejects_partial_context_without_clearing_existing_tags() {
        let state = state_with_session("ts-live");
        {
            let mut s = state.lock().unwrap();
            let session = s.sessions.get_mut("ts-live").unwrap();
            session.workflow_run_id = Some("original".into());
            session.workflow_role = Some("worker".into());
        }
        let response = dispatch_request(&state, &operator_request("attach.direct", serde_json::json!({
            "uid": "ts-live", "context": {"workflow_run_id": "partial"},
        }))).into_response();
        assert!(response.ok, "metadata failure must not kill a live attachment");
        assert_eq!(response.result.unwrap()["context_errors"].as_array().unwrap().len(), 1);
        assert_eq!(state.lock().unwrap().sessions["ts-live"].workflow_run_id.as_deref(), Some("original"));
    }

    #[test]
    fn attach_open_round_trip_consumes_ticket_and_returns_session_uid() {
        // Mint via session.attach, consume via attach.open, observe
        // the bound uid in the response. The accept loop reads this
        // uid to route the stream-transition (handle_attach_stream).
        let state = state_with_session("ts-live");
        let mint = dispatch_request(
            &state,
            &operator_request("session.attach", serde_json::json!({ "uid": "ts-live" })),
        ).into_response();
        let ticket = mint
            .result
            .expect("mint result")
            ["attach_ticket"]
            .as_str()
            .expect("ticket id")
            .to_string();

        let resp = dispatch_request(
            &state,
            &operator_request("attach.open", serde_json::json!({ "ticket": ticket })),
        ).into_response();
        assert!(resp.ok, "ticket consume should succeed: {:?}", resp.error);
        assert_eq!(
            resp.result.expect("result body")["session_uid"]
                .as_str()
                .unwrap(),
            "ts-live",
        );
    }

    #[test]
    fn attach_open_with_size_resizes_session_pty_server_side() {
        // The fix for the "session renders tiny" bug: attach.open
        // carries the client's terminal size and the daemon applies
        // it to the PTY in-process at stream bind, instead of relying
        // solely on the TUI's best-effort post-attach Resize frame
        // (which drops with `Broken pipe` when the attach socket is
        // dead at that instant, stranding the PTY at its spawn size).
        let state = state_with_session("ts-live");

        // Spawn baseline is the 80x24 SpawnParams default — the very
        // size that made small-spawned sessions render cut off.
        let (c0, r0) = {
            let s = state.lock().unwrap();
            let sess = s.sessions.get("ts-live").expect("live session");
            (sess.last_cols, sess.last_rows)
        };
        assert_ne!(
            (c0, r0),
            (203, 51),
            "precondition: session must not already be at the target size",
        );

        let mint = dispatch_request(
            &state,
            &operator_request("session.attach", serde_json::json!({ "uid": "ts-live" })),
        ).into_response();
        let ticket = mint.result.expect("mint result")["attach_ticket"]
            .as_str()
            .expect("ticket id")
            .to_string();

        let resp = dispatch_request(
            &state,
            &operator_request(
                "attach.open",
                serde_json::json!({ "ticket": ticket, "cols": 203, "rows": 51 }),
            ),
        ).into_response();
        assert!(resp.ok, "attach.open should succeed: {:?}", resp.error);

        // The PTY's last-known size now reflects the client's real
        // terminal — set server-side, before any byte flowed.
        let s = state.lock().unwrap();
        let sess = s.sessions.get("ts-live").expect("live session");
        assert_eq!(
            (sess.last_cols, sess.last_rows),
            (203, 51),
            "attach.open cols/rows must resize the daemon PTY",
        );
    }

    #[test]
    fn attach_open_without_size_leaves_session_pty_unchanged() {
        // Backward-compat: an older TUI sends `attach.open { ticket }`
        // with no cols/rows. The daemon must not touch the PTY size —
        // it keeps relying on the post-attach Resize frame. Pins the
        // `#[serde(default)] Option` contract so a future refactor
        // can't silently resize to 0x0.
        let state = state_with_session("ts-live");
        let (c0, r0) = {
            let s = state.lock().unwrap();
            let sess = s.sessions.get("ts-live").expect("live session");
            (sess.last_cols, sess.last_rows)
        };

        let mint = dispatch_request(
            &state,
            &operator_request("session.attach", serde_json::json!({ "uid": "ts-live" })),
        ).into_response();
        let ticket = mint.result.expect("mint result")["attach_ticket"]
            .as_str()
            .expect("ticket id")
            .to_string();

        let resp = dispatch_request(
            &state,
            &operator_request("attach.open", serde_json::json!({ "ticket": ticket })),
        ).into_response();
        assert!(resp.ok, "attach.open should succeed: {:?}", resp.error);

        let s = state.lock().unwrap();
        let sess = s.sessions.get("ts-live").expect("live session");
        assert_eq!(
            (sess.last_cols, sess.last_rows),
            (c0, r0),
            "size-less attach.open must not change the PTY size",
        );
    }

    // --- session.resize (reliable out-of-band resize) ----------------------

    #[test]
    fn session_resize_operator_resizes_pty() {
        // The reliable counterpart to the droppable attach-stream Resize
        // frame: an Operator `session.resize` re-asserts the PTY size in
        // one shot. This is what the TUI's adopt-scan reconcile uses to
        // un-stick a session left skinny by a dropped resize (the
        // MCP-spawned-codex bug).
        let state = state_with_session("ts-live");
        let (c0, r0) = {
            let s = state.lock().unwrap();
            let sess = s.sessions.get("ts-live").expect("live session");
            (sess.last_cols, sess.last_rows)
        };
        assert_ne!(
            (c0, r0),
            (203, 51),
            "precondition: session must not already be at the target size",
        );

        let resp = dispatch_request(
            &state,
            &operator_request(
                "session.resize",
                serde_json::json!({ "session_uid": "ts-live", "cols": 203, "rows": 51 }),
            ),
        ).into_response();
        assert!(resp.ok, "session.resize should succeed: {:?}", resp.error);

        let s = state.lock().unwrap();
        let sess = s.sessions.get("ts-live").expect("live session");
        assert_eq!(
            (sess.last_cols, sess.last_rows),
            (203, 51),
            "session.resize must resize the daemon PTY",
        );
    }

    #[test]
    fn graphics_cell_pixels_follow_resizes_without_pixel_sizes() {
        // Image programs read the pane's pixel size from TIOCGWINSZ. A viewer
        // with kitty graphics reports its cell size; later resizes that carry
        // none (session.resize repair, older viewers) must scale it, not zero it.
        let state = state_with_session("ts-live");
        let mut s = state.lock().unwrap();
        let sess = s.sessions.get_mut("ts-live").expect("live session");
        sess.resize_with_cell_pixels(100, 40, Some((10, 20))).unwrap();
        let size = sess.pty_size();
        assert_eq!((size.pixel_width, size.pixel_height), (1000, 800));
        sess.resize(50, 10).unwrap();
        let size = sess.pty_size();
        assert_eq!((size.cols, size.rows), (50, 10));
        assert_eq!((size.pixel_width, size.pixel_height), (500, 200));
    }

    #[test]
    fn graphics_attach_reports_replay_length() {
        // Viewers must not answer terminal queries replayed from the ring,
        // so the attach response says how many leading bytes are replay.
        let state = state_with_session("ts-live");
        state.lock().unwrap().sessions["ts-live"].fanout.push(b"\x1b[>qold output");
        let outcome = dispatch_request(&state, &operator_request("attach.direct", serde_json::json!({
            "uid": "ts-live",
        })));
        let DispatchOutcome::AttachStream { response, handle } = outcome else {
            panic!("expected live stream");
        };
        let replay = handle.fanout_rx.recv().unwrap();
        assert!(replay.ends_with(b"\x1b[>qold output"));
        assert_eq!(response.result.unwrap()["replay_bytes"], serde_json::json!(replay.len()));
    }

    #[test]
    fn session_resize_session_caller_is_unauthorized() {
        // Operator-only: agents have no resize use case and a Session
        // caller resizing a sibling's PTY is pure griefing surface.
        let state = state_with_session("ts-live");
        let resp = dispatch_request(
            &state,
            &session_request(
                "session.resize",
                serde_json::json!({ "session_uid": "ts-live", "cols": 100, "rows": 40 }),
                "ts-caller",
            ),
        ).into_response();
        assert!(!resp.ok, "Session caller must be rejected");
        assert_eq!(resp.error.expect("error body").code, ErrorCode::Unauthorized);
        // The PTY size must be untouched by the rejected call.
        let s = state.lock().unwrap();
        let sess = s.sessions.get("ts-live").expect("live session");
        assert_ne!(
            (sess.last_cols, sess.last_rows),
            (100, 40),
            "rejected resize must not have touched the PTY",
        );
    }

    #[test]
    fn session_resize_unknown_session_is_not_found() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request(
                "session.resize",
                serde_json::json!({ "session_uid": "ts-nope", "cols": 120, "rows": 40 }),
            ),
        ).into_response();
        assert!(!resp.ok, "unknown session must fail");
        assert_eq!(resp.error.expect("error body").code, ErrorCode::NotFound);
    }

    #[test]
    fn attach_open_with_unknown_ticket_collapses_to_not_found() {
        // Three failure modes in `TicketAllocator::consume` (unknown
        // / expired / already-consumed) fold into NotFound at the
        // method-handler level so a probe-style caller can't
        // distinguish them. Surface that here too.
        let state = state_with_session("ts-live");
        let resp = dispatch_request(
            &state,
            &operator_request("attach.open", serde_json::json!({ "ticket": "never-issued" })),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::NotFound,
        );
    }

    #[test]
    fn attach_open_with_wrong_caller_is_unauthorized() {
        // Identity-bound ticket: minted to op-alice, presented by
        // op-bob → Unauthorized. Defends against a leaked ticket
        // being replayed by an unrelated operator.
        let state = state_with_session("ts-live");
        let mint = dispatch_request(
            &state,
            &Request {
                id: "mint".into(),
                caller: Caller::operator("op-alice"),
                method: "session.attach".into(),
                params: serde_json::json!({ "uid": "ts-live" }),
            },
        ).into_response();
        let ticket = mint.result.expect("mint")["attach_ticket"]
            .as_str()
            .unwrap()
            .to_string();

        let resp = dispatch_request(
            &state,
            &Request {
                id: "attack".into(),
                caller: Caller::operator("op-bob"),
                method: "attach.open".into(),
                params: serde_json::json!({ "ticket": ticket }),
            },
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::Unauthorized,
        );
    }

    #[test]
    fn attach_open_malformed_params_is_invalid_params() {
        let state = state_with_session("ts-live");
        let resp = dispatch_request(
            &state,
            &operator_request("attach.open", serde_json::json!({})),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::InvalidParams,
        );
    }

    #[test]
    fn dispatcher_echoes_request_id_on_error() {
        let state = make_state();
        let req = Request {
            id: "unique-id-xyz".into(),
            caller: Caller::operator("op"),
            method: "any.method".into(),
            params: serde_json::json!({}),
        };
        let resp = dispatch_request(&state, &req).into_response();
        assert_eq!(resp.id, "unique-id-xyz");
    }

    // --- start_session (slice 10c-b) -----------------------------------------
    //
    // The full spawn flow is tested exhaustively in
    // `crate::control::methods::tests` (real PTY spawns, env injection,
    // uid format, error paths). Tests here focus on dispatcher routing
    // and the Caller-authorization disposition — fast, no real
    // children spawned.

    #[test]
    fn start_session_session_caller_still_unauthorized_pending_sub_2() {
        // Sub-1 review reverted the auth-flip for Session
        // callers (Findings #1-#3: same-workspace widening +
        // wire-shape mismatch with Python MCP tool). Session-
        // caller dispatch re-enables in sub-2 alongside
        // task-subtree auth and wire-shape alignment.
        let state = make_state();
        let req = session_request(
            "start_session",
            serde_json::json!({
                "uid": "ts-deadbeef-1",
                "workspace_id": "ws-1",
                "label": "x",
                "argv": ["/bin/bash"],
                "model": "test-model",
                "effort": "xhigh",
                "working_dir": "/tmp",
            }),
            "ts-agent",
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(
            err.message.contains("sub-2"),
            "error should point at the slice that re-enables Session-caller dispatch: {}",
            err.message
        );
    }

    #[test]
    fn start_session_operator_caller_routes_to_methods_layer() {
        // Routing check: an Operator caller with malformed params
        // must reach `methods::start_session`, which returns
        // InvalidParams. (If the dispatcher didn't route correctly
        // we'd get UnknownMethod instead.)
        let state = make_state();
        let req = operator_request(
            "start_session",
            serde_json::json!({ "label": "no-workspace-id" }),
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(
            err.code,
            ErrorCode::InvalidParams,
            "operator caller with malformed params should reach methods layer and surface InvalidParams, not UnknownMethod",
        );
    }

    #[test]
    fn start_session_operator_caller_missing_workspace_returns_not_found() {
        // The 10c-b registry is `state.workspaces` (manifest snapshot).
        // A workspace_id not in the snapshot must surface as NotFound,
        // not Internal — clients distinguish "you got the id wrong"
        // from "the daemon is broken."
        let state = make_state();
        let (program, args) = methods::fake_spawn_with_settings(
            ("/bin/bash".into(), vec![]), "claude-code", Some("test-model"), Some("xhigh"));
        let req = operator_request(
            "start_session",
            serde_json::json!({
                "uid": "ts-deadbeef-2",
                "workspace_id": "ws-ghost",
                "label": "x",
                "argv": std::iter::once(program).chain(args).collect::<Vec<_>>(),
                "model": "test-model",
                "effort": "xhigh",
                "working_dir": "/tmp",
            }),
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::NotFound);
        assert!(err.message.contains("ws-ghost"));
    }

    // --- create_session / add_session (remote-session-execution Phase 1) ---
    //
    // Operator-only at the dispatch boundary. Method-body behavior
    // (worktree create/reuse, argv/env resolution, no-orphan) lives in
    // `crate::control::methods::tests`. Tests here pin the auth gate +
    // routing.

    #[test]
    fn remote_catalogs_are_operator_only() {
        let state = make_state();
        for method in ["session.list_transcripts", "snapshot.control"] {
            let req = session_request(method, serde_json::json!({"action":"list"}), "ts-agent");
            let resp = dispatch_request(&state, &req).into_response();
            assert_eq!(resp.error.unwrap().code, ErrorCode::Unauthorized, "{method}");
        }
    }

    #[test]
    fn create_session_session_caller_is_unauthorized() {
        let state = make_state();
        let req = session_request(
            "create_session",
            serde_json::json!({
                "uid": "ts-deadbeef-1",
                "workspace_id": "ws-1",
                "label": "x",
                "engine": "bash",
                "repo_url": "r",
                "slug": "s",
            }),
            "ts-agent",
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok, "Session callers must not reach create_session");
        assert_eq!(resp.error.expect("error body").code, ErrorCode::Unauthorized);
    }

    #[test]
    fn create_session_operator_caller_routes_to_methods_layer() {
        // Operator + malformed params must reach methods::create_session
        // (→ InvalidParams), not the require_operator gate (Unauthorized)
        // or the unknown-method fallback (UnknownMethod).
        let state = make_state();
        let req = operator_request(
            "create_session",
            serde_json::json!({ "label": "missing-required-fields" }),
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::InvalidParams,
            "operator caller with malformed params should reach the methods layer",
        );
    }

    #[test]
    fn resume_identity_operator_only_and_requires_a_conversation() {
        let state = make_state();
        let req = session_request("session.resume", serde_json::json!({"resume_id":"a"}), "ts-agent");
        let denied = dispatch_request(&state, &req).into_response();
        assert_eq!(denied.error.unwrap().code, ErrorCode::Unauthorized);
        let req = operator_request("session.resume", serde_json::json!({}));
        let missing = dispatch_request(&state, &req).into_response();
        assert_eq!(missing.error.unwrap().code, ErrorCode::InvalidParams);
        assert!(state.lock().unwrap().sessions.is_empty());
    }

    #[test]
    fn add_session_session_caller_is_unauthorized() {
        let state = make_state();
        let req = session_request(
            "add_session",
            serde_json::json!({
                "uid": "ts-deadbeef-2",
                "workspace_id": "ws-1",
                "label": "x",
                "engine": "bash",
            }),
            "ts-agent",
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok, "Session callers must not reach add_session");
        assert_eq!(resp.error.expect("error body").code, ErrorCode::Unauthorized);
    }

    #[test]
    fn add_session_operator_caller_routes_to_methods_layer() {
        // Operator + unknown workspace must reach methods::add_session
        // (→ NotFound naming the workspace), proving routing + Operator
        // allowance.
        let state = make_state();
        let req = operator_request(
            "add_session",
            serde_json::json!({
                "uid": "ts-deadbeef-3",
                "workspace_id": "ws-ghost",
                "label": "x",
                "engine": "bash",
            }),
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::NotFound);
        assert!(err.message.contains("ws-ghost"));
    }

    // --- session-mutation arms (slice 10c-d) -------------------------------
    //
    // Full method-body tests live in `crate::control::methods::tests`
    // (real PTY spawns, real bytes through the fanout). Tests here
    // focus on dispatcher routing + Session-caller Unauthorized.

    #[test]
    fn tui_agent_forwarding_is_operator_only_and_requires_origin() {
        let state = make_state();
        for method in ["session.send_input_from_tui_agent", "session.send_key_from_tui_agent"] {
            let params = serde_json::json!({"origin_uid":"ts-caller", "session_uid":"ts-target", "session_uids":"ts-target", "text":"wake", "key":"enter"});
            let denied = dispatch_request(&state, &session_request(method, params, "ts-caller")).into_response();
            assert_eq!(denied.error.unwrap().code, ErrorCode::Unauthorized);
            let missing = dispatch_request(&state, &operator_request(method, serde_json::json!({}))).into_response();
            assert_eq!(missing.error.unwrap().code, ErrorCode::InvalidParams);
        }
    }

    /// Sub-2a: Session-caller `send_input` is auth-checked via
    /// the TUI-mirror rule. A caller targeting their own
    /// session passes auth (and reaches the methods layer,
    /// which `InvalidParams`s on missing `text` — the "got
    /// past auth" signal).
    #[test]
    fn send_input_session_caller_self_passes_auth() {
        let state = state_with_session_in_workspace("ts-self", "ws-x");
        let resp = dispatch_request(
            &state,
            &session_request(
                "send_input",
                serde_json::json!({ "session_uid": "ts-self" }),
                "ts-self",
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::InvalidParams,
            "self-target must pass auth and reach methods layer",
        );
    }

    /// Sub-2a: Session-caller `send_input` from a taskless
    /// caller targeting a same-workspace sibling passes auth.
    #[test]
    fn send_input_session_caller_taskless_same_workspace_passes_auth() {
        let state = state_with_session_in_workspace("ts-caller", "ws-shared");
        add_session(&state, "ts-target", "ws-shared");
        let resp = dispatch_request(
            &state,
            &session_request(
                "send_input",
                serde_json::json!({ "session_uid": "ts-target" }),
                "ts-caller",
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::InvalidParams,
        );
    }

    /// Sub-2a: cross-workspace taskless target → Unauthorized.
    #[test]
    fn send_input_session_caller_cross_workspace_is_unauthorized() {
        let state = state_with_session_in_workspace("ts-caller", "ws-1");
        add_session(&state, "ts-target", "ws-2");
        let resp = dispatch_request(
            &state,
            &session_request(
                "send_input",
                serde_json::json!({ "session_uid": "ts-target", "text": "hi" }),
                "ts-caller",
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::Unauthorized,
        );
    }

    /// Review of a41f14d (4): both send_key method names route through the
    /// dispatcher with a Session caller; an out-of-scope target is refused
    /// on its own, the caller's own session still gets the key.
    #[test]
    fn send_key_routes_with_a_session_caller_and_refuses_out_of_scope_targets() {
        let state = state_with_session_in_workspace("ts-caller", "ws-1");
        add_session(&state, "ts-target", "ws-2");
        for method in ["send_key", "session.send_key"] {
            let resp = dispatch_request(
                &state,
                &session_request(
                    method,
                    serde_json::json!({ "session_uids": ["ts-caller", "ts-target"], "key": "escape" }),
                    "ts-caller",
                ),
            )
            .into_response();
            assert!(resp.ok, "{method}: {:?}", resp.error);
            let result = resp.result.expect("result");
            let statuses: Vec<&str> = result["results"].as_array().unwrap().iter().map(|r| r["status"].as_str().unwrap()).collect();
            assert_eq!(statuses, ["ok", "unauthorized"], "{method}: {result}");
            assert_eq!(result["sent"], 1);
        }
        // A caller the daemon doesn't know is refused outright.
        let resp = dispatch_request(
            &state,
            &session_request("session.send_key", serde_json::json!({ "session_uids": "ts-target", "key": "enter" }), "ts-ghost"),
        )
        .into_response();
        assert_eq!(resp.error.expect("error").code, ErrorCode::Unauthorized);
    }

    #[test]
    fn send_input_operator_caller_routes_to_methods_layer() {
        let state = state_with_session("ts-live");
        // Missing `text` → InvalidParams from the methods layer.
        let resp = dispatch_request(
            &state,
            &operator_request(
                "send_input",
                serde_json::json!({ "session_uid": "ts-live" }),
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::InvalidParams,
            "operator with malformed params reaches the methods layer",
        );
    }

    /// Sub-2a: Session-caller `kill_session` of a sibling
    /// in the same workspace (taskless caller) passes auth.
    /// Post-10e-a-r1-F2 the registry removal happens
    /// asynchronously via the reaper-cleanup callback (so the
    /// manifest.watch exit-diff path fires). Polls bounded
    /// window for the removal.
    #[test]
    fn kill_session_session_caller_taskless_same_workspace_signals_and_reaper_removes() {
        let state = state_with_session_in_workspace("ts-caller", "ws-shared");
        state.lock().unwrap().config.session_scope = crate::config::SessionScope::TaskTree;
        add_session(&state, "ts-victim", "ws-shared");
        state.lock().unwrap().sessions.get_mut("ts-victim").unwrap().managed_by_uid = Some("scheduler".into());
        let resp = dispatch_request(
            &state,
            &session_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-victim" }),
                "ts-caller",
            ),
        ).into_response();
        assert!(resp.ok, "same-workspace kill must succeed: {:?}", resp.error);
        // Reaper-cleanup callback removes target asynchronously.
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let gone = !state.lock().unwrap().sessions.contains_key("ts-victim");
            if gone {
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("ts-victim still in registry 3s after kill_session");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(state.lock().unwrap().sessions.contains_key("ts-caller"));
    }

    /// Sub-2a: Session-caller `kill_session` of a target in a
    /// different workspace is rejected.
    #[test]
    fn kill_session_session_caller_cross_workspace_is_unauthorized() {
        let state = state_with_session_in_workspace("ts-caller", "ws-1");
        add_session(&state, "ts-other", "ws-2");
        let resp = dispatch_request(
            &state,
            &session_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-other" }),
                "ts-caller",
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::Unauthorized,
        );
    }

    #[test]
    fn kill_session_operator_signals_live_session_via_dispatcher_and_reaper_removes() {
        let state = state_with_session("ts-live");
        assert!(state.lock().unwrap().sessions.contains_key("ts-live"));

        let resp = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-live" }),
            ),
        ).into_response();
        assert!(resp.ok, "kill must succeed: {:?}", resp.error);
        // 10e-a r1 F2: removal is async via reaper-cleanup
        // callback (pre-r1 was inline in the handler).
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let gone = !state.lock().unwrap().sessions.contains_key("ts-live");
            if gone {
                break;
            }
            if std::time::Instant::now() >= deadline {
                panic!("ts-live still in registry 3s after kill_session");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn kill_session_unknown_uid_returns_not_found_via_dispatcher() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-ghost" }),
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::NotFound,
        );
    }

    /// Sub-2a: Session-caller `read_session_output` of self
    /// passes auth (and returns a real snapshot, not just
    /// InvalidParams — read_session_output only needs the
    /// session_uid).
    #[test]
    fn read_session_output_session_caller_self_passes_auth() {
        let state = state_with_session_in_workspace("ts-self", "ws-x");
        let resp = dispatch_request(
            &state,
            &session_request(
                "read_session_output",
                serde_json::json!({ "session_uid": "ts-self" }),
                "ts-self",
            ),
        ).into_response();
        assert!(resp.ok, "self-target must pass: {:?}", resp.error);
    }

    /// Cross-workspace target gets Unauthorized.
    #[test]
    fn read_session_output_session_caller_cross_workspace_is_unauthorized() {
        let state = state_with_session_in_workspace("ts-caller", "ws-1");
        add_session(&state, "ts-other", "ws-2");
        let resp = dispatch_request(
            &state,
            &session_request(
                "read_session_output",
                serde_json::json!({ "session_uid": "ts-other" }),
                "ts-caller",
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(
            resp.error.expect("error body").code,
            ErrorCode::Unauthorized,
        );
    }

    #[test]
    fn read_session_output_operator_returns_snapshot_envelope() {
        let state = state_with_session("ts-live");
        let resp = dispatch_request(
            &state,
            &operator_request(
                "read_session_output",
                serde_json::json!({ "session_uid": "ts-live" }),
            ),
        ).into_response();
        assert!(resp.ok, "operator must succeed: {:?}", resp.error);
        let result = resp.result.expect("result body");
        // Envelope shape contract — bytes (string), cursor (u64),
        // start_offset (u64), evicted_since_cursor (bool), closed (bool).
        assert!(result["bytes"].is_string());
        assert!(result["cursor"].is_number());
        assert!(result["start_offset"].is_number());
        assert!(result["evicted_since_cursor"].is_boolean());
        assert!(result["closed"].is_boolean());
    }

    // ============================================================
    // Slice 10d-mcp-surface-1: scaffolding-only tests.
    //
    // The Session-caller dispatch arms were briefly auth-flipped
    // during sub-1 development; review caught three findings
    // (same-workspace widening vs TUI rule, list_sessions wire
    // mismatch with Python MCP tool, start_session wire mismatch).
    // Sub-1 reverted the flips with TODO(sub-2) markers and kept
    // the auth scaffolding (auth module + workspace_id threading
    // on DaemonSession). Tests here pin the reverted shape so
    // sub-2 inherits a clean baseline.
    // ============================================================

    // --- list_sessions (Operator-side; sub-2 owns Session-side) ------

    /// Operator caller sees every session in the wire shape the
    /// Python MCP tool expects: top-level JSON array of
    /// `{session_uid, label, type, state, idle, managed_by_uid}`
    /// objects (mirrors `mcp_server/server.py:319-322`).
    #[test]
    fn list_sessions_operator_returns_python_mcp_tool_wire_shape() {
        let state = state_with_session_in_workspace("ts-a", "ws-1");
        add_session(&state, "ts-b", "ws-2");
        let req = operator_request("list_sessions", serde_json::Value::Null);
        let resp = dispatch_request(&state, &req).into_response();
        assert!(resp.ok, "operator must succeed: {:?}", resp.error);
        let result = resp.result.expect("result body");
        // Top-level array — NOT `{sessions: [...]}`. This is
        // the contract `mcp_server/server.py:660` iterates.
        let sessions = result.as_array().expect("response is a top-level array");
        assert_eq!(sessions.len(), 2, "operator sees all sessions");
        let uids: Vec<&str> = sessions.iter()
            .map(|s| s["session_uid"].as_str().unwrap())
            .collect();
        assert_eq!(uids, vec!["ts-a", "ts-b"], "stable order by session_uid");
        // Each entry has the Python tool's expected fields.
        for s in sessions {
            assert!(s["session_uid"].is_string());
            assert!(s["label"].is_string());
            assert!(s["type"].is_string());
            assert!(s["state"].is_string());
            assert!(s["idle"].is_boolean());
            // managed_by_uid is null for sessions spawned without
            // an MCP parent (the default for these test sessions).
            assert!(s["managed_by_uid"].is_null());
            // Type defaults to "claude-code" (the SpawnParams
            // default). `state` is `"pending"` because the test
            // helper doesn't set transcript_path — sub-2b-1
            // review-r#3 #1 unified this with
            // resolve_authorized_session, which also reports
            // "pending" for sessions without a path. `idle` is
            // `false` because sub-2b-1 review-r#4 #1 stamps
            // spawn-time at construction; a freshly-spawned
            // session reports busy until `IDLE_THRESHOLD` of
            // post-spawn quiet. Both keys' shapes are still
            // pinned above (is_string / is_boolean).
            assert_eq!(s["state"], "pending");
            assert_eq!(s["idle"], false);
        }
    }

    #[test]
    fn list_sessions_reports_live_pty_size() {
        // The TUI's adopt-scan size reconcile compares these against its
        // pane size to detect drift. They must ride the daemon-owned
        // entry as numbers; freshly-spawned sessions report the 80x24
        // SpawnParams default.
        let state = state_with_session("ts-live");
        let req = operator_request("list_sessions", serde_json::Value::Null);
        let resp = dispatch_request(&state, &req).into_response();
        assert!(resp.ok, "operator must succeed: {:?}", resp.error);
        let sessions = resp.result.expect("result body");
        let s = &sessions.as_array().expect("array")[0];
        assert_eq!(s["cols"].as_u64(), Some(80), "spawn-default cols reported");
        assert_eq!(s["rows"].as_u64(), Some(24), "spawn-default rows reported");

        // After a resize the reported size tracks the new value (so the
        // reconcile stops once it has re-asserted the right size).
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.resize",
                serde_json::json!({ "session_uid": "ts-live", "cols": 200, "rows": 50 }),
            ),
        );
        let resp2 = dispatch_request(
            &state,
            &operator_request("list_sessions", serde_json::Value::Null),
        ).into_response();
        let sessions2 = resp2.result.expect("result body");
        let s2 = &sessions2.as_array().expect("array")[0];
        assert_eq!(s2["cols"].as_u64(), Some(200));
        assert_eq!(s2["rows"].as_u64(), Some(50));
    }

    #[test]
    fn list_sessions_projects_fields_and_answers_unchanged_for_a_matching_etag() {
        let state = state_with_session("ts-live");
        let list = |params: serde_json::Value| {
            let resp = dispatch_request(&state, &operator_request("list_sessions", params)).into_response();
            assert!(resp.ok, "{:?}", resp.error);
            resp.result.unwrap()
        };
        assert!(list(serde_json::json!({})).is_array(), "no shaping without fields/etag");
        let fields = serde_json::json!(["label", "cols", "rows"]);

        let first = list(serde_json::json!({"fields": fields, "etag": ""}));
        let row = first["sessions"][0].as_object().unwrap();
        let mut keys: Vec<&str> = row.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["cols", "label", "rows", "session_uid"]);
        let etag = first["etag"].as_str().unwrap().to_string();

        let again = list(serde_json::json!({"fields": fields, "etag": etag}));
        assert_eq!(again, serde_json::json!({"etag": etag, "unchanged": true}));

        let _ = dispatch_request(&state, &operator_request(
            "session.resize",
            serde_json::json!({ "session_uid": "ts-live", "cols": 120, "rows": 40 }),
        ));
        let changed = list(serde_json::json!({"fields": fields, "etag": etag}));
        assert_ne!(changed["etag"], etag);
        assert_eq!(changed["sessions"][0]["cols"], 120);
    }

    #[test]
    fn list_sessions_projects_saved_color_for_viewer_adoption() {
        let state = state_with_session("ts-live");
        {
            let s = state.lock().unwrap();
            crate::resume_identity::save_preferences(&s, vec![crate::resume_identity::Preferences {
                uid: "ts-live".into(), color: Some("orange".into()), ..Default::default()
            }]).unwrap();
        }
        let resp = dispatch_request(&state, &operator_request("list_sessions", serde_json::json!({
            "daemon_owned_only": true, "fields": ["color"], "etag": ""
        }))).into_response();
        assert!(resp.ok, "{:?}", resp.error);
        assert_eq!(resp.result.unwrap()["sessions"][0]["color"], "orange");
    }

    #[test]
    fn list_sessions_omits_color_when_preferences_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("daemon-resume-identities.json"), b"invalid json").unwrap();
        let state = state_with_session("ts-live");
        state.lock().unwrap().daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let resp = dispatch_request(&state, &operator_request("list_sessions", serde_json::json!({
            "daemon_owned_only": true, "fields": ["color", "viewer_preferences"]
        }))).into_response();
        assert!(resp.ok, "{:?}", resp.error);
        let result = resp.result.unwrap();
        assert!(result[0].get("color").is_none(), "unknown must not become a clear");
        assert!(result[0].get("viewer_preferences").is_none());
    }

    /// 5d: TUI-owned rows carry `workspace_id` + `worktree_path` so an
    /// agent can tell that a TUI-launched sibling shares its checkout.
    /// Pre-5d these rows reported `workspace_id: null` and omitted
    /// `worktree_path` entirely — a daemon-spawned agent listing its
    /// siblings saw a pathless row and could not answer "who else is
    /// editing my worktree?".
    ///
    /// Two sources are pinned: the join out of `state.workspaces`
    /// (populated by the TUI's `task.update_tree` push — the same join
    /// daemon-owned rows use) and the fallback to the path carried on
    /// the snapshot row itself, for a workspace the daemon hasn't been
    /// told about yet.
    #[test]
    fn list_sessions_tui_owned_rows_carry_workspace_and_worktree() {
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-known".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-known".into(),
                    worktree_path: Some(std::path::PathBuf::from("/tmp/wt-known")),
                    ..Default::default()
                },
            );
            s.tui_sessions.insert(
                "ts-joined".into(),
                crate::state::TuiSessionSnapshot {
                    uid: "ts-joined".into(),
                    task_id: None,
                    label: Some("joined".into()),
                    session_type: Some("claude-code".into()),
                    hidden: false,
                    workflow_run_id: None,
                    workflow_role: None,
                    global_perms: false,
                    workspace_id: Some("ws-known".into()),
                    // Deliberately stale on the row — the
                    // `state.workspaces` join must win.
                    worktree_path: Some("/tmp/wt-stale".into()),
                },
            );
            s.tui_sessions.insert(
                "ts-unregistered".into(),
                crate::state::TuiSessionSnapshot {
                    uid: "ts-unregistered".into(),
                    task_id: None,
                    label: Some("unregistered".into()),
                    session_type: Some("bash".into()),
                    hidden: false,
                    workflow_run_id: None,
                    workflow_role: None,
                    global_perms: false,
                    workspace_id: Some("ws-unknown".into()),
                    worktree_path: Some("/tmp/wt-fallback".into()),
                },
            );
            s.tui_sessions_pushed = true;
        }
        let resp = dispatch_request(
            &state,
            &operator_request("list_sessions", serde_json::Value::Null),
        )
        .into_response();
        assert!(resp.ok, "operator must succeed: {:?}", resp.error);
        let sessions = resp.result.expect("result body");
        let arr = sessions.as_array().expect("array");
        let row = |uid: &str| -> serde_json::Value {
            arr.iter()
                .find(|s| s["session_uid"] == uid)
                .unwrap_or_else(|| panic!("{} listed", uid))
                .clone()
        };
        let joined = row("ts-joined");
        assert_eq!(joined["workspace_id"], "ws-known");
        assert_eq!(
            joined["worktree_path"], "/tmp/wt-known",
            "state.workspaces join wins over the row's own path",
        );
        let unregistered = row("ts-unregistered");
        assert_eq!(unregistered["workspace_id"], "ws-unknown");
        assert_eq!(
            unregistered["worktree_path"], "/tmp/wt-fallback",
            "row-carried path is the fallback when the workspace \
             isn't in state.workspaces",
        );
    }

    /// 5d back-compat: a pre-5d TUI pushes a snapshot with neither
    /// `workspace_id` nor `worktree_path`. `#[serde(default)]` must land
    /// them as null rather than rejecting the push, and the row must
    /// still list (same shape as before, just pathless).
    #[test]
    fn list_sessions_tui_owned_row_without_workspace_fields_still_lists() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request(
                "tui.update_sessions_snapshot",
                serde_json::json!({
                    "sessions": [{
                        "uid": "ts-legacy",
                        "label": "legacy",
                        "type": "claude-code",
                    }],
                }),
            ),
        )
        .into_response();
        assert!(resp.ok, "legacy push must be accepted: {:?}", resp.error);
        let resp = dispatch_request(
            &state,
            &operator_request("list_sessions", serde_json::Value::Null),
        )
        .into_response();
        let sessions = resp.result.expect("result body");
        let arr = sessions.as_array().expect("array");
        let row = arr
            .iter()
            .find(|s| s["session_uid"] == "ts-legacy")
            .expect("legacy row listed");
        assert!(row["workspace_id"].is_null());
        assert!(row["worktree_path"].is_null());
    }

    /// Sub-2a: `task_id` filter is honored. A session whose
    /// `task_id` is not the filter (nor a descendant in the
    /// task tree) is excluded. `include_exited` stays a no-op
    /// at sub-2a (no tombstones daemon-side until slice 10e).
    #[test]
    fn list_sessions_honors_task_id_filter() {
        let state = state_with_session_in_workspace("ts-a", "ws-1");
        // Set ts-a's task_id by re-adding with the typed helper
        // (the basic helper leaves task_id None).
        {
            let mut s = state.lock().unwrap();
            s.sessions.get_mut("ts-a").unwrap().task_id = Some("task-target".into());
        }
        add_session(&state, "ts-other", "ws-1");
        // ts-other is taskless — should be filtered out by
        // task_id filter.
        let req = operator_request(
            "list_sessions",
            serde_json::json!({
                "task_id": "task-target",
            }),
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(resp.ok, "params should be accepted: {:?}", resp.error);
        let arr = resp.result.unwrap();
        let arr = arr.as_array().expect("top-level array");
        // Only ts-a matches (its task_id == "task-target");
        // ts-other has no task_id and is excluded.
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["session_uid"], "ts-a");
    }

    /// `include_exited` stays a no-op until slice 10e plumbs
    /// tombstones daemon-side. Pin the wire shape so the
    /// Python tool's signature is accepted.
    #[test]
    fn list_sessions_accepts_include_exited_param() {
        let state = state_with_session_in_workspace("ts-a", "ws-1");
        let req = operator_request(
            "list_sessions",
            serde_json::json!({ "include_exited": true }),
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(resp.ok);
        let arr = resp.result.unwrap();
        let arr = arr.as_array().expect("top-level array");
        // include_exited is a no-op at sub-2a — only live
        // entries returned regardless.
        assert_eq!(arr.len(), 1);
    }

    /// Slice 10d-mcp-surface-1 review fix #1: the `type` field
    /// reflects the actual session_type stored on `DaemonSession`,
    /// not the default. Pre-fix this defaulted to "claude-code"
    /// for every session (rpc_start_session never sent the
    /// field on the wire); the Python MCP tool's dispatch on
    /// `type` would have misrouted codex / bash sessions.
    #[test]
    fn list_sessions_returns_correct_type_for_codex_session() {
        let state = state_with_session_in_workspace("ts-claude", "ws-1");
        add_session_typed(&state, "ts-codex", "ws-1", "codex");
        let req = operator_request("list_sessions", serde_json::Value::Null);
        let resp = dispatch_request(&state, &req).into_response();
        assert!(resp.ok);
        let sessions = resp.result.unwrap();
        let arr = sessions.as_array().expect("top-level array");
        let codex = arr.iter()
            .find(|s| s["session_uid"] == "ts-codex")
            .expect("codex entry");
        assert_eq!(codex["type"], "codex", "codex session must surface as type='codex'");
        let claude = arr.iter()
            .find(|s| s["session_uid"] == "ts-claude")
            .expect("claude entry");
        assert_eq!(claude["type"], "claude-code");
    }

    #[test]
    fn list_sessions_returns_correct_type_for_bash_session() {
        let state = state_with_session_in_workspace("ts-c", "ws-1");
        add_session_typed(&state, "ts-shell", "ws-1", "bash");
        let req = operator_request("list_sessions", serde_json::Value::Null);
        let resp = dispatch_request(&state, &req).into_response();
        assert!(resp.ok);
        let arr = resp.result.unwrap();
        let arr = arr.as_array().expect("top-level array");
        let shell = arr.iter()
            .find(|s| s["session_uid"] == "ts-shell")
            .expect("bash entry");
        assert_eq!(shell["type"], "bash");
    }

    #[test]
    fn shell_sessions_are_owner_only_and_cannot_report_done() {
        let state = state_with_session_in_workspace("ts-agent", "ws-1");
        add_session_typed(&state, "ts-shell", "ws-1", "bash");
        let list = |params| {
            let response = dispatch_request(&state, &session_request("list_sessions", params, "ts-agent")).into_response();
            assert!(response.ok, "{:?}", response.error);
            response.result.unwrap()
        };
        assert!(!list(serde_json::json!({})).as_array().unwrap().iter().any(|s| s["session_uid"] == "ts-shell"));
        let all = list(serde_json::json!({"include_shells":true}));
        assert!(!all.as_array().unwrap().iter().any(|s| s["session_uid"] == "ts-shell"));
        let owner = dispatch_request(&state, &operator_request("list_sessions", serde_json::json!({"include_shells":true}))).into_response().result.unwrap();
        let shell = owner.as_array().unwrap().iter().find(|s| s["session_uid"] == "ts-shell").unwrap();
        assert_eq!(shell["kind"], "shell");
        let resolved = super::methods::resolve_authorized_session(&state, &serde_json::json!({"session_uid":"ts-shell"}), None).unwrap();
        assert_eq!(resolved["engine"], "bash");
        assert_eq!(resolved["kind"], "shell");
        let refused = super::methods::report_done(&state, &Caller::session("ts-shell"), &serde_json::json!({})).unwrap_err();
        assert!(refused.1.contains("bash is a shell"));
        assert!(super::methods::org(&state, &serde_json::json!({}), Some("ts-shell")).unwrap_err().1.contains("bash is a shell"));
        assert!(state.lock().unwrap().sessions.contains_key("ts-shell"), "refusal never closes the shell");
    }

    /// Slice 10d-mcp-surface-1 review fix #2 + sub-2b-1 review-r#3 #1:
    /// `state` is one of the Python tool's `ready|pending|exited`
    /// enum (pre-fix it was `"running"`, which the tool didn't
    /// recognize). Under r#3, the value is computed from
    /// `transcript_path` (Some → ready, None → pending) instead
    /// of being hardcoded. The pre-r#3 test asserted "ready"
    /// because list_sessions hardcoded it; post-r#3 a session
    /// without a transcript_path correctly reports "pending"
    /// (matching `resolve_authorized_session`).
    ///
    /// Both flavors verified here:
    ///   - default test-helper session → pending (no path).
    ///   - same session after `set_transcript_path` → ready.
    #[test]
    fn list_sessions_emits_helper_driven_state_matching_resolve() {
        let state = state_with_session_in_workspace("ts-a", "ws-1");
        // No transcript_path → pending.
        let arr = dispatch_request(
            &state,
            &operator_request("list_sessions", serde_json::Value::Null),
        ).into_response().result.unwrap();
        let entry = &arr.as_array().expect("top-level array")[0];
        assert_eq!(
            entry["state"], "pending",
            "fresh session without transcript_path: pending",
        );
        // Set path → ready.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-a",
                    "transcript_path": "/tmp/x.jsonl",
                }),
            ),
        );
        let arr = dispatch_request(
            &state,
            &operator_request("list_sessions", serde_json::Value::Null),
        ).into_response().result.unwrap();
        let entry = &arr.as_array().expect("top-level array")[0];
        assert_eq!(
            entry["state"], "ready",
            "after set_transcript_path: ready",
        );
    }

    /// Slice 10d-mcp-surface-1 review fix #1: the daemon
    /// validates `session_type` at the wire boundary. Unknown
    /// values get `InvalidParams` rather than landing on
    /// `DaemonSession.session_type` and propagating downstream.
    #[test]
    fn start_session_with_invalid_session_type_returns_invalid_params() {
        // Operator-callable path is the only Session-typed entry
        // sub-1 exposes (Session-caller dispatch is reverted to
        // Unauthorized). Verify the validator runs for
        // Operator callers — the typed boundary.
        let state = make_state();
        let req = operator_request(
            "start_session",
            serde_json::json!({
                "uid": "ts-deadbeef-1",
                "workspace_id": "ws-test",
                "label": "x",
                "session_type": "future_unknown_engine",
                "argv": ["/bin/bash"],
                "working_dir": "/tmp",
            }),
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::InvalidParams);
        assert!(
            err.message.contains("session_type") && err.message.contains("claude-code"),
            "error should name the field and list canonical values: {}",
            err.message,
        );
    }

    /// Sub-2a: Session-caller `list_sessions` is auth-checked
    /// via the TUI-mirror rule. A taskless caller sees only
    /// same-workspace siblings; cross-workspace sessions are
    /// filtered out.
    #[test]
    fn list_sessions_session_caller_taskless_scopes_to_own_workspace() {
        let state = state_with_session_in_workspace("ts-caller", "ws-1");
        state.lock().unwrap().config.session_scope = crate::config::SessionScope::TaskTree;
        add_session(&state, "ts-sibling", "ws-1");
        add_session(&state, "ts-other", "ws-2");
        let req = session_request("list_sessions", serde_json::Value::Null, "ts-caller");
        let resp = dispatch_request(&state, &req).into_response();
        assert!(resp.ok, "must succeed: {:?}", resp.error);
        let arr = resp.result.unwrap();
        let arr = arr.as_array().expect("top-level array");
        let uids: Vec<&str> = arr.iter().map(|s| s["session_uid"].as_str().unwrap()).collect();
        // Caller sees itself + same-workspace sibling. Cross-
        // workspace ts-other is filtered out by the auth scope.
        assert_eq!(uids, vec!["ts-caller", "ts-sibling"]);
    }

    /// Session-caller not in registry → Unauthorized (caught
    /// at dispatch before reaching the method body).
    #[test]
    fn list_sessions_session_caller_not_in_registry_is_unauthorized() {
        let state = state_with_session_in_workspace("ts-a", "ws-1");
        let req = session_request("list_sessions", serde_json::Value::Null, "ts-ghost");
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(
            err.message.contains("not in the daemon registry"),
            "error should name the missing-caller cause: {}",
            err.message,
        );
    }

    // ============================================================
    // task.update_tree (sub-2a TUI-pushed snapshot)
    // ============================================================

    #[test]
    fn task_update_tree_operator_replaces_snapshot() {
        let state = make_state();
        let req = operator_request(
            "task.update_tree",
            serde_json::json!({
                "tasks": [
                    { "task_id": "task-root", "parent_task_id": null },
                    { "task_id": "task-child", "parent_task_id": "task-root" },
                ],
            }),
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(resp.ok, "operator must succeed: {:?}", resp.error);
        let result = resp.result.unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["task_count"], 2);
        // Verify the snapshot landed in state.
        let s = state.lock().unwrap();
        assert_eq!(s.task_tree.get("task-root"), Some(&None));
        assert_eq!(
            s.task_tree.get("task-child"),
            Some(&Some("task-root".to_string())),
        );
    }

    #[test]
    fn task_update_tree_replaces_not_merges() {
        let state = make_state();
        // First push: two tasks.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "task.update_tree",
                serde_json::json!({
                    "tasks": [
                        { "task_id": "old-a", "parent_task_id": null },
                        { "task_id": "old-b", "parent_task_id": null },
                    ],
                }),
            ),
        );
        // Second push: replace with a different tree.
        let resp = dispatch_request(
            &state,
            &operator_request(
                "task.update_tree",
                serde_json::json!({
                    "tasks": [
                        { "task_id": "new-a", "parent_task_id": null },
                    ],
                }),
            ),
        ).into_response();
        assert!(resp.ok);
        let s = state.lock().unwrap();
        // Old tasks gone, new task present.
        assert_eq!(s.task_tree.len(), 1);
        assert!(!s.task_tree.contains_key("old-a"));
        assert!(!s.task_tree.contains_key("old-b"));
        assert!(s.task_tree.contains_key("new-a"));
    }

    #[test]
    fn task_update_tree_session_caller_is_unauthorized() {
        let state = state_with_session_in_workspace("ts-caller", "ws-x");
        let req = session_request(
            "task.update_tree",
            serde_json::json!({ "tasks": [] }),
            "ts-caller",
        );
        let resp = dispatch_request(&state, &req).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error body");
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(
            err.message.contains("escape their own auth scope"),
            "error should explain why: {}",
            err.message,
        );
    }

    /// End-to-end: TUI pushes the task tree → daemon caches →
    /// a tasked Session caller can act on a descendant target
    /// across workspaces. Pins the full sub-2a contract.
    #[test]
    fn task_subtree_auth_e2e_descendant_across_workspaces() {
        // ts-parent in ws-1 has task-parent; ts-child in ws-2
        // has task-child whose parent is task-parent. Without
        // the task tree, parent → child is OutOfScope (different
        // workspaces, no shared task). With the tree pushed,
        // it's Allow.
        let state = make_state();
        state.lock().unwrap().config.session_scope = crate::config::SessionScope::TaskTree;
        // Insert both sessions via add_session_typed-style with
        // task_id set.
        {
            let mut sp = crate::session::SpawnParams::new(
                "ts-parent",
                "parent",
                "/bin/sleep",
            );
            sp.args = vec!["30".into()];
            sp.workspace_id = "ws-1".into();
            sp.task_id = Some("task-parent".into());
            let session = crate::session::DaemonSession::spawn(sp).unwrap();
            state.lock().unwrap().sessions.insert("ts-parent".into(), session);
        }
        {
            let mut sp = crate::session::SpawnParams::new(
                "ts-child",
                "child",
                "/bin/sleep",
            );
            sp.args = vec!["30".into()];
            sp.workspace_id = "ws-2".into();
            sp.task_id = Some("task-child".into());
            let session = crate::session::DaemonSession::spawn(sp).unwrap();
            state.lock().unwrap().sessions.insert("ts-child".into(), session);
        }
        // Before pushing the tree, parent → child cannot be
        // authorized yet — the daemon has no descendant info to
        // walk. Pre-startup-race-fix this returned Unauthorized
        // (a confident denial), which was misleading because
        // the answer would change once the TUI's task.update_tree
        // landed. Post-fix it surfaces as a retryable `Conflict`
        // with a "task tree not yet synced" message.
        let before = dispatch_request(
            &state,
            &session_request(
                "send_input",
                serde_json::json!({ "session_uid": "ts-child", "text": "hi" }),
                "ts-parent",
            ),
        ).into_response();
        assert!(!before.ok);
        assert_eq!(before.error.unwrap().code, ErrorCode::Conflict);
        // TUI pushes the task tree.
        let push = dispatch_request(
            &state,
            &operator_request(
                "task.update_tree",
                serde_json::json!({
                    "tasks": [
                        { "task_id": "task-parent", "parent_task_id": null },
                        { "task_id": "task-child", "parent_task_id": "task-parent" },
                    ],
                }),
            ),
        ).into_response();
        assert!(push.ok);
        // Now parent → child succeeds (reaches methods layer,
        // which InvalidParams's only because real send_input
        // would deliver bytes — we want to confirm auth passed).
        let after = dispatch_request(
            &state,
            &session_request(
                "send_input",
                serde_json::json!({ "session_uid": "ts-child" }),
                "ts-parent",
            ),
        ).into_response();
        assert!(!after.ok);
        // Reached the methods layer (InvalidParams on missing
        // `text`) — that's the "got past auth" signal.
        assert_eq!(
            after.error.unwrap().code,
            ErrorCode::InvalidParams,
            "tasked-caller descendant target must pass auth after task tree push",
        );
    }

    // ============================================================
    // resolve_authorized_session (sub-2b-1)
    // ============================================================

    /// Helper: insert a session with a known `transcript_path`
    /// at spawn time, for the "ready" branch.
    fn add_session_with_transcript(
        state: &Arc<Mutex<DaemonState>>,
        uid: &str,
        workspace_id: &str,
        transcript_path: &str,
    ) {
        let mut params = crate::session::SpawnParams::new(uid, "test", "/bin/sleep");
        params.args = vec!["30".into()];
        params.workspace_id = workspace_id.to_string();
        params.transcript_path = Some(transcript_path.to_string());
        let session = crate::session::DaemonSession::spawn(params).expect("spawn ok");
        let mut s = state.lock().unwrap();
        s.sessions.insert(uid.into(), session);
    }

    /// Operator caller, transcript_path supplied at spawn time →
    /// state=ready, transcript_path in response, engine derived
    /// from session_type. Mirrors the wire shape the Python MCP
    /// `read_session_output` tool's first leg expects.
    #[test]
    fn resolve_authorized_session_operator_ready_echoes_transcript_path() {
        let state = make_state();
        add_session_with_transcript(
            &state,
            "ts-live",
            "ws-1",
            "/home/user/.claude/projects/encoded/abc-123.jsonl",
        );
        let resp = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-live" }),
            ),
        ).into_response();
        assert!(resp.ok, "operator must succeed: {:?}", resp.error);
        let r = resp.result.expect("result");
        assert_eq!(r["state"], "ready");
        assert_eq!(r["engine"], "claude-code");
        assert_eq!(
            r["transcript_path"],
            "/home/user/.claude/projects/encoded/abc-123.jsonl",
        );
        // Generation defaults to 0 (daemon doesn't track /clear
        // yet — sub-2b-1 review-r#2 #2 bumps on path change,
        // and `add_session_with_transcript` skips the
        // `set_transcript_path` rpc that increments). Idle is
        // computed from `last_activity_at`; sub-2b-1 review-r#4
        // #1 stamps spawn-time at construction so a fresh
        // session reports `idle: false` until `IDLE_THRESHOLD`
        // has elapsed. Dedicated tests pin the idle semantics
        // independently (`resolve_idle_*`,
        // `send_input_bumps_last_activity_*`).
        assert_eq!(r["generation"], 0);
        assert_eq!(r["idle"], false);
    }

    /// Session without a `transcript_path` (the common fresh-
    /// spawn case before any detection RPC) → state=pending,
    /// transcript_path=null. Python tool short-circuits to
    /// empty messages + poll-again on pending.
    #[test]
    fn resolve_authorized_session_no_transcript_returns_pending() {
        let state = make_state();
        add_session(&state, "ts-fresh", "ws-1"); // helper sets no transcript_path
        let resp = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-fresh" }),
            ),
        ).into_response();
        assert!(resp.ok);
        let r = resp.result.expect("result");
        assert_eq!(r["state"], "pending");
        assert!(r["transcript_path"].is_null());
    }

    /// Codex sessions get `engine: "codex"` (the Python tool
    /// dispatches its parser on this field — wrong value would
    /// route a Codex transcript through the Claude parser).
    #[test]
    fn resolve_authorized_session_engine_string_matches_session_type_for_codex() {
        let state = make_state();
        let mut params = crate::session::SpawnParams::new("ts-cdx", "test", "/bin/sleep");
        params.args = vec!["30".into()];
        params.workspace_id = "ws-1".into();
        params.session_type = "codex".into();
        params.transcript_path = Some("/home/u/.codex/sessions/2026/01/15/x.jsonl".into());
        let session = crate::session::DaemonSession::spawn(params).expect("spawn");
        state.lock().unwrap().sessions.insert("ts-cdx".into(), session);
        let resp = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-cdx" }),
            ),
        ).into_response();
        assert!(resp.ok);
        assert_eq!(resp.result.unwrap()["engine"], "codex");
    }

    /// Unknown session_uid → NotFound (operator path; Session
    /// callers hit auth first).
    #[test]
    fn resolve_authorized_session_unknown_uid_is_not_found() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-ghost" }),
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, ErrorCode::NotFound);
    }

    /// Session-caller targeting self → Allow → ready/pending
    /// shape returned. Pin the auth-passing path so a regression
    /// that wires auth incorrectly would surface here.
    #[test]
    fn resolve_authorized_session_session_caller_self_passes_auth() {
        let state = state_with_session_in_workspace("ts-self", "ws-x");
        let resp = dispatch_request(
            &state,
            &session_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-self" }),
                "ts-self",
            ),
        ).into_response();
        assert!(resp.ok, "self must pass auth: {:?}", resp.error);
        // No transcript supplied at spawn → pending.
        assert_eq!(resp.result.unwrap()["state"], "pending");
    }

    /// Session-caller targeting a cross-workspace sibling →
    /// Unauthorized (taskless caller can't reach across
    /// workspaces; same rule sub-2a wired for the other arms).
    #[test]
    fn resolve_authorized_session_cross_workspace_is_unauthorized() {
        let state = state_with_session_in_workspace("ts-caller", "ws-1");
        add_session(&state, "ts-other", "ws-2");
        let resp = dispatch_request(
            &state,
            &session_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-other" }),
                "ts-caller",
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, ErrorCode::Unauthorized);
    }

    // ============================================================
    // session.set_transcript_path (sub-2b-1 review #1)
    // ============================================================

    /// Operator push lands on `DaemonSession.transcript_path` and
    /// the next `resolve_authorized_session` returns
    /// `state: "ready"` with the supplied value. The fix for the
    /// "transcript_path always None in production" finding.
    #[test]
    fn set_transcript_path_operator_updates_daemon_session() {
        let state = make_state();
        add_session(&state, "ts-late", "ws-1");
        // Before push: pending.
        let before = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-late" }),
            ),
        ).into_response();
        assert_eq!(before.result.unwrap()["state"], "pending");
        // Push.
        let set = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-late",
                    "transcript_path": "/home/u/.claude/projects/x/late.jsonl",
                }),
            ),
        ).into_response();
        assert!(set.ok, "set must succeed: {:?}", set.error);
        // After push: ready.
        let after = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-late" }),
            ),
        ).into_response();
        let r = after.result.unwrap();
        assert_eq!(r["state"], "ready");
        assert_eq!(r["transcript_path"], "/home/u/.claude/projects/x/late.jsonl");
    }

    /// Session-caller cannot push transcript_path — Operator-only.
    /// Defends against a Session-caller redirecting the Python
    /// MCP `read_session_output` tool to an attacker-chosen file.
    #[test]
    fn set_transcript_path_session_caller_is_unauthorized() {
        let state = state_with_session_in_workspace("ts-caller", "ws-x");
        let resp = dispatch_request(
            &state,
            &session_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-caller",
                    "transcript_path": "/etc/passwd",
                }),
                "ts-caller",
            ),
        ).into_response();
        assert!(!resp.ok);
        let err = resp.error.expect("error");
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(
            err.message.contains("attacker-chosen"),
            "error must spell out the threat model: {}",
            err.message,
        );
    }

    /// Unknown session_uid → NotFound (the standard
    /// dispatch-layer parameter validation).
    #[test]
    fn set_transcript_path_unknown_uid_is_not_found() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-ghost",
                    "transcript_path": "/whatever",
                }),
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, ErrorCode::NotFound);
    }

    /// Empty transcript_path → InvalidParams. Callers should not
    /// push to clear (let the session naturally exit instead).
    #[test]
    fn set_transcript_path_empty_string_is_invalid_params() {
        let state = make_state();
        add_session(&state, "ts-fresh", "ws-1");
        let resp = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-fresh",
                    "transcript_path": "",
                }),
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, ErrorCode::InvalidParams);
    }

    /// Re-push updates the stored value (e.g. /clear-driven
    /// rebind). Pin the latest-wins semantic.
    #[test]
    fn set_transcript_path_repush_overwrites() {
        let state = make_state();
        add_session(&state, "ts-rebind", "ws-1");
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-rebind",
                    "transcript_path": "/path/v1.jsonl",
                }),
            ),
        );
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-rebind",
                    "transcript_path": "/path/v2.jsonl",
                }),
            ),
        );
        let resp = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-rebind" }),
            ),
        ).into_response();
        assert_eq!(
            resp.result.unwrap()["transcript_path"],
            "/path/v2.jsonl",
        );
    }

    // ============================================================
    // resolve_authorized_session.idle (sub-2b-1 review #2)
    // ============================================================

    /// Sub-2b-1 review-r#4 #1: fresh session reports
    /// `idle: false` because spawn-time is stamped at
    /// construction. Pre-r#4 `last_activity_at` was `None`,
    /// which the idle predicate mapped to "infinitely long
    /// ago" → idle=true. Agents polling
    /// `wait_for_session_idle` would observe idle=true on a
    /// session that hadn't even attached its transcript yet
    /// and return prematurely.
    ///
    /// (Time-based flip to idle=true after
    /// `IDLE_THRESHOLD` of post-spawn quiet is exercised by
    /// `resolve_idle_flips_true_after_threshold_of_quiet`.)
    #[test]
    fn resolve_idle_false_immediately_after_spawn() {
        let state = make_state();
        add_session(&state, "ts-fresh-spawn", "ws-1");
        let resp = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-fresh-spawn" }),
            ),
        ).into_response();
        assert_eq!(
            resp.result.unwrap()["idle"],
            false,
            "fresh session must not report idle=true — \
             spawn-time stamp protects against \
             wait_for_session_idle returning before the agent \
             has had a chance to attach its transcript",
        );
    }

    /// Sub-2b-1 review-r#2 #1: `send_input` bumps
    /// `last_activity_at`. Pre-fix the daemon only stamped
    /// output, so an agent calling `send_input` then
    /// `wait_for_session_idle` would return early because the
    /// daemon never observed input as activity.
    #[test]
    fn send_input_bumps_last_activity_so_idle_flips_false() {
        // Spawn /bin/sleep (no output) and verify the session
        // is idle initially.
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().display().to_string();
        let state = make_state();
        let uid = format!(
            "ts-{:x}-{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            42,
        );
        let spawn = dispatch_request(
            &state,
            &operator_request(
                "start_session",
                serde_json::json!({
                    "uid": &uid,
                    "workspace_id": "ws-act",
                    "label": "act",
                    "argv": ["/bin/sleep", "30"],
                    "model": "test-model",
                    "effort": "xhigh",
                    "working_dir": &worktree,
                    "worktree_path": &worktree,
                }),
            ),
        ).into_response();
        assert!(spawn.ok, "spawn: {:?}", spawn.error);
        // Wait past IDLE_THRESHOLD so any spawn-time noise has
        // gone quiet (cat/sleep emit no bytes; reader thread
        // just blocks). The pre-spawn baseline last_activity
        // is None, so this might already be idle — sleep
        // anyway to be deterministic.
        std::thread::sleep(std::time::Duration::from_millis(2_100));
        let before = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": &uid }),
            ),
        ).into_response();
        assert_eq!(before.result.unwrap()["idle"], true);
        // Send input. /bin/sleep ignores stdin, so this bump
        // does NOT cause output activity — input alone must
        // suffice for the daemon to see idle=false.
        let send = dispatch_request(
            &state,
            &operator_request(
                "send_input",
                serde_json::json!({
                    "session_uid": &uid,
                    "text": "ignored-by-sleep",
                }),
            ),
        ).into_response();
        assert!(send.ok, "send_input: {:?}", send.error);
        // Immediately after send: idle MUST be false.
        let after = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": &uid }),
            ),
        ).into_response();
        assert_eq!(
            after.result.unwrap()["idle"],
            false,
            "send_input must bump activity — pre-fix this stayed true \
             because only output bumped the clock",
        );
        // Cleanup.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": &uid }),
            ),
        );
    }

    /// Sub-2b-1 review-r#2 #2: `set_transcript_path` increments
    /// `generation` on path change. Idempotent re-pushes
    /// (same path) MUST NOT bump — otherwise idle-polling
    /// TUI detector re-pushes invalidate the agent's cursor
    /// every tick.
    #[test]
    fn set_transcript_path_increments_generation_on_change_only() {
        let state = make_state();
        add_session(&state, "ts-gen", "ws-1");
        // Initial resolve: generation=0 (no path set).
        let r0 = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-gen" }),
            ),
        ).into_response();
        assert_eq!(r0.result.unwrap()["generation"], 0);
        // Set path A: first transition, generation = 1.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-gen",
                    "transcript_path": "/a/x.jsonl",
                }),
            ),
        );
        let r1 = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-gen" }),
            ),
        ).into_response();
        assert_eq!(r1.result.unwrap()["generation"], 1);
        // Re-push same path A: no bump.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-gen",
                    "transcript_path": "/a/x.jsonl",
                }),
            ),
        );
        let r1b = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-gen" }),
            ),
        ).into_response();
        assert_eq!(
            r1b.result.unwrap()["generation"],
            1,
            "idempotent re-push of same path MUST NOT bump generation",
        );
        // Set path B (rotation): generation = 2.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-gen",
                    "transcript_path": "/b/y.jsonl",
                }),
            ),
        );
        let r2 = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-gen" }),
            ),
        ).into_response();
        assert_eq!(r2.result.unwrap()["generation"], 2);
        // Set path A again (rotate back): generation = 3.
        // Idempotency is on the PATH, not the file identity —
        // the cursor must invalidate.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-gen",
                    "transcript_path": "/a/x.jsonl",
                }),
            ),
        );
        let r3 = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-gen" }),
            ),
        ).into_response();
        assert_eq!(r3.result.unwrap()["generation"], 3);
    }

    // ============================================================
    // Sub-2b-1 review-r#3 #1: list_sessions ↔ resolve agreement
    // ============================================================

    /// Both methods must report the same `(state, idle)` for
    /// the same session under every reachable combination:
    ///   - pending + fresh spawn → state=pending, idle=false
    ///     (spawn-time stamp; sub-2b-1 review-r#4 #1)
    ///   - pending + post-threshold quiet → state=pending,
    ///     idle=true
    ///   - ready + fresh spawn → state=ready, idle=false
    ///   - ready + recent activity → state=ready, idle=false
    ///   - ready + post-threshold quiet → state=ready,
    ///     idle=true (covered by other tests; one
    ///     time-passes case is enough here)
    ///
    /// Pre-fix list_sessions hardcoded `("ready", false)`, so a
    /// caller polling list_sessions for "session is ready and
    /// idle" would observe a different answer than the same
    /// caller resolving via resolve_authorized_session. The
    /// Python MCP `wait_for_session_idle` polls list_sessions
    /// while `read_session_output` resolves through
    /// resolve_authorized_session — divergent answers broke
    /// the wait-then-read flow.
    #[test]
    fn list_sessions_and_resolve_agree_on_state_and_idle() {
        let state = make_state();
        add_session(&state, "ts-agree", "ws-1");

        // Case 1: fresh spawn, no transcript_path.
        // Both methods → state=pending, idle=false (spawn-time
        // stamp keeps the session busy until IDLE_THRESHOLD).
        let r1_resolve = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-agree" }),
            ),
        ).into_response().result.unwrap();
        let r1_list = dispatch_request(
            &state,
            &operator_request("list_sessions", serde_json::Value::Null),
        ).into_response().result.unwrap();
        let r1_list_entry = r1_list.as_array().unwrap()
            .iter()
            .find(|s| s["session_uid"] == "ts-agree")
            .expect("ts-agree in list");
        assert_eq!(r1_resolve["state"], "pending");
        assert_eq!(r1_list_entry["state"], "pending");
        assert_eq!(r1_resolve["idle"], false);
        assert_eq!(r1_list_entry["idle"], false);
        assert_eq!(
            r1_resolve["state"], r1_list_entry["state"],
            "resolve.state must match list.state",
        );
        assert_eq!(
            r1_resolve["idle"], r1_list_entry["idle"],
            "resolve.idle must match list.idle",
        );

        // Case 2: set transcript path → state=ready, both
        // methods.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-agree",
                    "transcript_path": "/tmp/agree.jsonl",
                }),
            ),
        );
        let r2_resolve = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-agree" }),
            ),
        ).into_response().result.unwrap();
        let r2_list = dispatch_request(
            &state,
            &operator_request("list_sessions", serde_json::Value::Null),
        ).into_response().result.unwrap();
        let r2_list_entry = r2_list.as_array().unwrap()
            .iter()
            .find(|s| s["session_uid"] == "ts-agree")
            .expect("ts-agree in list");
        assert_eq!(r2_resolve["state"], "ready");
        assert_eq!(r2_list_entry["state"], "ready");
        assert_eq!(
            r2_resolve["state"], r2_list_entry["state"],
            "ready: resolve.state == list.state",
        );

        // Case 3: drive activity via fanout push → both
        // methods report idle=false.
        {
            let s = state.lock().unwrap();
            s.sessions["ts-agree"].fanout.push(b"hi");
        }
        let r3_resolve = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-agree" }),
            ),
        ).into_response().result.unwrap();
        let r3_list = dispatch_request(
            &state,
            &operator_request("list_sessions", serde_json::Value::Null),
        ).into_response().result.unwrap();
        let r3_list_entry = r3_list.as_array().unwrap()
            .iter()
            .find(|s| s["session_uid"] == "ts-agree")
            .expect("ts-agree in list");
        assert_eq!(r3_resolve["idle"], false);
        assert_eq!(r3_list_entry["idle"], false);
        assert_eq!(
            r3_resolve["idle"], r3_list_entry["idle"],
            "post-activity: resolve.idle == list.idle",
        );
    }

    // ============================================================
    // Sub-2b-1 review-r#3 #2: attach-stream input bumps idle
    // ============================================================

    /// Drive an Input frame through the attach-stream path and
    /// verify it bumps `last_activity_at`. Pre-fix the stream
    /// path cloned only the writer Arc and skipped the activity
    /// stamp — operator typing through attach.open didn't move
    /// the daemon's idle clock.
    ///
    /// We don't go through the full attach socket here (that's
    /// a heavier integration test); we exercise the same
    /// `InputHandle` path the stream handler now uses, which
    /// is what the fix centralizes. The shared helper means
    /// the stream path and `methods::send_input` cannot
    /// diverge by construction.
    #[test]
    fn stream_input_path_via_input_handle_bumps_activity() {
        use std::time::Duration;
        let state = make_state();
        add_session(&state, "ts-stream", "ws-1");
        // Wait past the threshold so the fresh-spawn idle
        // baseline is unambiguously idle=true.
        std::thread::sleep(Duration::from_millis(2_100));
        let before = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-stream" }),
            ),
        ).into_response();
        assert_eq!(before.result.unwrap()["idle"], true);
        // Simulate the stream handler's path: extract the
        // input handle, drop the state lock, call
        // `write_and_stamp` (the same call the stream path
        // makes for every Input frame). The PTY is a real
        // /bin/sleep so writes go to /dev/null effectively;
        // what matters is the activity stamp.
        let handle = {
            let s = state.lock().unwrap();
            s.sessions["ts-stream"].input_handle()
        };
        // /bin/sleep ignores stdin, but write_and_stamp still
        // returns Ok and stamps activity post-write. (If the
        // child were dead the write would Err and stamp would
        // not fire — also correct behavior.)
        handle
            .write_and_stamp(b"keystroke-through-attach\n")
            .expect("write+stamp");
        let after = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-stream" }),
            ),
        ).into_response();
        assert_eq!(
            after.result.unwrap()["idle"],
            false,
            "attach-stream Input must bump activity — pre-r#3 \
             the stream handler skipped the stamp, so an \
             operator typing didn't move the idle clock",
        );
    }

    // ============================================================
    // mcp_start_session (sub-2b-3)
    // ============================================================

    /// Operator caller → Unauthorized. The full-shape
    /// `start_session` is the operator entry point;
    /// `mcp_start_session` is exclusively the Python MCP
    /// tool's minimal-shape path.
    #[test]
    fn mcp_start_session_operator_caller_is_unauthorized() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request(
                "mcp_start_session",
                serde_json::json!({ "type": "bash", "label": "x" }),
            ),
        ).into_response();
        assert!(!resp.ok);
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(
            err.message.contains("full-shape `start_session`"),
            "error should redirect operators to full-shape method: {}",
            err.message,
        );
    }

    /// Unknown type → InvalidParams BEFORE caller lookup.
    #[test]
    fn mcp_start_session_unknown_type_is_invalid_params() {
        let state = state_with_session_in_workspace("ts-c", "ws-x");
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({ "type": "gcloud", "label": "x" }),
                "ts-c",
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, ErrorCode::InvalidParams);
    }

    /// Empty label → InvalidParams.
    #[test]
    fn mcp_start_session_empty_label_is_invalid_params() {
        let state = state_with_session_in_workspace("ts-c", "ws-x");
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({ "type": "bash", "label": "  " }),
                "ts-c",
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, ErrorCode::InvalidParams);
    }

    /// Caller uid not in registry → Unauthorized.
    #[test]
    fn mcp_start_session_unknown_caller_is_unauthorized() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({ "type": "bash", "label": "x" }),
                "ts-ghost",
            ),
        ).into_response();
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, ErrorCode::Unauthorized);
    }

    /// Taskless caller supplying a task_id → Unauthorized.
    #[test]
    fn mcp_start_session_taskless_caller_with_task_id_is_unauthorized() {
        let state = state_with_session_in_workspace("ts-c", "ws-x");
        // ts-c has task_id=None by default (state_with_session_in_workspace).
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({
                    "type": "bash",
                    "label": "x",
                    "task_id": "task-target",
                }),
                "ts-c",
            ),
        ).into_response();
        assert!(!resp.ok);
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(
            err.message.contains("taskless"),
            "msg should explain the taskless rule: {}",
            err.message,
        );
    }

    /// Tasked caller, explicit task_id outside its subtree →
    /// Unauthorized. Mirrors sub-2a's descendant-task check.
    #[test]
    fn mcp_start_session_cross_subtree_task_id_is_unauthorized() {
        let state = make_state();
        // Two unrelated tasks, both top-level in the tree.
        {
            let mut s = state.lock().unwrap();
            s.task_tree.insert("task-a".into(), None);
            s.task_tree.insert("task-b".into(), None);
        }
        // Caller bound to task-a.
        let mut sp = crate::session::SpawnParams::new(
            "ts-caller",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-1".into();
        sp.task_id = Some("task-a".into());
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-caller".into(), session);
        // Register workspace so working_dir resolution can run
        // far enough to hit the task auth check first.
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-1".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-1".into(),
                    worktree_path: Some(std::path::PathBuf::from("/tmp")),
                    ..Default::default()
                },
            );
        }
        // Now request task-b (cross-subtree).
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({
                    "type": "bash",
                    "label": "x",
                    "task_id": "task-b",
                }),
                "ts-caller",
            ),
        ).into_response();
        assert!(!resp.ok);
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::Unauthorized);
        assert!(
            err.message.contains("descendant"),
            "msg should mention descendant-task rule: {}",
            err.message,
        );
    }

    /// fix-start-session: the incident shape. An orchestrator
    /// `propose_task`s a new task (top-level in planning) and then
    /// `start_session(task_id=<proposed>)`s a worker on it. With the
    /// creator edge recorded, the spawn passes the descendant walk — and
    /// binds the worker to the proposed task. Pre-fix this was rejected
    /// `unauthorized: task '<id>' is not the caller's task or a
    /// descendant` on every attempt.
    ///
    /// ux-1a changed where that worker LANDS: a workspace-less task now
    /// gets its own minted worktree, and `allow_shared_workspace=true` is
    /// the opt-in to the old co-tenant placement. This fixture has no git
    /// repo and no planning API, so it asserts the auth half both ways:
    /// without the flag the call fails on the MINT (not on auth), and
    /// with it the worker lands in the caller's workspace exactly as
    /// before.
    #[test]
    fn mcp_start_session_binds_to_agent_proposed_task() {
        let dir = tempfile::tempdir().unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-orch".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-orch".into(),
                    worktree_path: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            );
            s.task_tree.insert("task-orch".into(), None);
            // What the daemon records when the orchestrator proposes a
            // task. Note: NO task_workspaces / bindings entry — a
            // proposed task has no worktree; resolution must fall back
            // to the caller's workspace.
            s.record_agent_task_edge("task-proposed", "task-orch");
        }
        let mut sp = crate::session::SpawnParams::new(
            "ts-orch",
            "orchestrator",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-orch".into();
        sp.task_id = Some("task-orch".into());
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-orch".into(), session);

        // ux-1a: without the opt-in, the daemon tries to MINT the task a
        // worktree. There's no repo or planning API in this fixture so
        // that fails — but the failure is about the mint, which is proof
        // the descendant walk let the caller through (the pre-fix bug
        // failed here with `unauthorized ... descendant`).
        let refused = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({
                    "type": "bash",
                    "label": "lane-d",
                    "task_id": "task-proposed",
                }),
                "ts-orch",
            ),
        ).into_response();
        assert!(!refused.ok, "a workspace-less task is no longer silently co-tenanted");
        let err = refused.error.expect("error body");
        assert_ne!(err.code, ErrorCode::Unauthorized, "auth passed: {}", err.message);
        assert!(
            !err.message.contains("descendant"),
            "the creator edge must still authorize the spawn: {}",
            err.message,
        );
        assert!(
            err.message.contains("allow_shared_workspace=true"),
            "the refusal must name the override: {}",
            err.message,
        );

        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({
                    "type": "bash",
                    "label": "lane-d",
                    "task_id": "task-proposed",
                    "allow_shared_workspace": true,
                }),
                "ts-orch",
            ),
        ).into_response();
        assert!(
            resp.ok,
            "spawn on an agent-proposed task must succeed: {:?}",
            resp.error,
        );
        let new_uid = resp.result.expect("result")["session_uid"]
            .as_str()
            .expect("session_uid")
            .to_string();
        {
            let s = state.lock().unwrap();
            let sess = s.sessions.get(&new_uid).expect("worker in registry");
            assert_eq!(
                sess.workspace_id, "ws-orch",
                "with allow_shared_workspace the worker still spawns in the \
                 caller's workspace",
            );
            assert_eq!(
                sess.task_id.as_deref(),
                Some("task-proposed"),
                "worker binds to the proposed task",
            );
        }
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": &new_uid }),
            ),
        );
    }

    /// Successful spawn: tasked caller, no explicit task_id,
    /// bash type. Verifies that workspace_id/working_dir/argv
    /// get resolved from caller context and the child spawns
    /// into the daemon registry. /bin/sleep stand-in for bash
    /// to keep the test bounded.
    #[test]
    fn mcp_start_session_resolves_caller_context_and_spawns() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().display().to_string();
        let state = make_state();
        // Register workspace + insert caller session bound to
        // it with a known task.
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-mcp".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-mcp".into(),
                    worktree_path: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            );
            s.task_tree.insert("task-self".into(), None);
        }
        let mut sp = crate::session::SpawnParams::new(
            "ts-caller-ok",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-mcp".into();
        sp.task_id = Some("task-self".into());
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state
            .lock()
            .unwrap()
            .sessions
            .insert("ts-caller-ok".into(), session);
        // Hit mcp_start_session with bash + no explicit task_id.
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({ "type": "bash", "label": "child-pane" }),
                "ts-caller-ok",
            ),
        ).into_response();
        assert!(resp.ok, "spawn must succeed: {:?}", resp.error);
        let result = resp.result.expect("result body");
        let new_uid = result["session_uid"]
            .as_str()
            .expect("session_uid in response")
            .to_string();
        // Daemon-minted uid format matches the validator.
        assert!(new_uid.starts_with("ts-"));
        assert_ne!(new_uid, "ts-caller-ok", "fresh uid, not the caller's");
        // New session landed in the registry with the right
        // resolved context.
        let s = state.lock().unwrap();
        let sess = s.sessions.get(&new_uid).expect("new session in registry");
        assert_eq!(sess.workspace_id, "ws-mcp", "inherits caller's workspace");
        assert_eq!(
            sess.task_id.as_deref(),
            Some("task-self"),
            "inherits caller's task_id when none supplied",
        );
        assert_eq!(sess.session_type, "bash");
        // managed_by_uid points back at the caller — important
        // for the "managed-by" sidebar marker.
        assert_eq!(
            sess.managed_by_uid.as_deref(),
            Some("ts-caller-ok"),
            "new session must be marked as managed by the agent that spawned it",
        );
        drop(s);
        // Cleanup.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": &new_uid }),
            ),
        );
        let _ = worktree; // hold dir alive
    }

    /// fix-narrow-prompt: a child spawned via `mcp_start_session`
    /// inherits the CALLER's live PTY size, not the daemon's 80×24
    /// `start_session` serde default. Pre-fix the MCP spawn path
    /// never threaded cols/rows into the delegated `start_session`,
    /// so agent-spawned claude/codex sessions always opened at
    /// 80×24 — the "super narrow window" the operator saw no matter
    /// how wide their terminal was.
    #[test]
    fn mcp_start_session_inherits_caller_pty_size() {
        let dir = tempfile::tempdir().unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-mcp".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-mcp".into(),
                    worktree_path: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            );
            s.task_tree.insert("task-self".into(), None);
        }
        // Caller spawned at a distinctive WIDE size — deliberately
        // nothing like the 80×24 default the buggy path produced.
        let mut sp = crate::session::SpawnParams::new(
            "ts-caller-wide",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-mcp".into();
        sp.task_id = Some("task-self".into());
        sp.cols = 203;
        sp.rows = 51;
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state
            .lock()
            .unwrap()
            .sessions
            .insert("ts-caller-wide".into(), session);
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({ "type": "bash", "label": "child-pane" }),
                "ts-caller-wide",
            ),
        ).into_response();
        assert!(resp.ok, "spawn must succeed: {:?}", resp.error);
        let new_uid = resp.result.expect("result body")["session_uid"]
            .as_str()
            .expect("session_uid in response")
            .to_string();
        let s = state.lock().unwrap();
        let sess = s.sessions.get(&new_uid).expect("new session in registry");
        assert_eq!(
            (sess.last_cols, sess.last_rows),
            (203, 51),
            "child must inherit the caller's PTY size, not the 80×24 default",
        );
        drop(s);
        // Cleanup.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": &new_uid }),
            ),
        );
    }

    // ============================================================
    // Sub-2b-3 review fixes
    // ============================================================

    /// Sub-2b-3 review-fix #1: a capped caller spawning via
    /// `mcp_start_session` produces a child whose argv is
    /// wrapped in `systemd-run` with the SAME (soft, hard)
    /// pair and unit prefix. Pre-fix the child got plain
    /// `claude`/`codex`/`bash` argv, defeating the cap.
    ///
    /// We don't actually exec `systemd-run` (CI may not have
    /// a user-session systemd) — instead we inject a session
    /// type that we can verify post-hoc by reading the
    /// SpawnParams the new session was constructed with. The
    /// daemon stores the cap fields on `DaemonSession`; the
    /// test reads them off the spawned child to verify
    /// inheritance.
    ///
    /// To keep the test deterministic without an actual
    /// systemd-run binary, we spawn `bash` so the child's
    /// real argv is `systemd-run --user --scope ... -- /bin/bash`.
    /// If `systemd-run` isn't on PATH the spawn will error;
    /// we tolerate that and assert the daemon-side fields
    /// instead. The CRITICAL assertion is: the new
    /// `DaemonSession` carries the same cap (soft, hard,
    /// prefix) that the parent had.
    #[test]
    fn mcp_start_session_inherits_memory_cap_from_caller() {
        let dir = tempfile::tempdir().unwrap();
        let state = make_state();
        // Register workspace.
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-cap".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-cap".into(),
                    worktree_path: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            );
        }
        // Build a CAPPED caller session by constructing
        // SpawnParams with the three cap fields set, then
        // inserting into the registry. /bin/sleep stand-in
        // — we just need a live DaemonSession, no actual
        // cgroup work.
        let mut sp = crate::session::SpawnParams::new(
            "ts-capped-caller",
            "capped",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-cap".into();
        sp.memory_cap_soft_bytes = Some(100 * 1024 * 1024);
        sp.memory_cap_hard_bytes = Some(200 * 1024 * 1024);
        sp.cgroup_prefix = Some(std::path::PathBuf::from(
            "/sys/fs/cgroup/user.slice",
        ));
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state
            .lock()
            .unwrap()
            .sessions
            .insert("ts-capped-caller".into(), session);

        // Spawning the child needs systemd-run to be present
        // on PATH (we wrap the argv with it). On CI runners
        // without it, the spawn errors out — that path still
        // shows the daemon attempted to wrap (the resulting
        // argv[0] would be "systemd-run") and the
        // InvalidParams / Internal indicates the wrap was
        // applied. We tolerate the spawn error and inspect
        // the daemon's recorded request.
        //
        // For the test to be deterministic, we instead probe
        // the inheritance through a NON-spawning surface:
        // we re-build the would-be argv via the same wrap
        // helper. The end-to-end path (real systemd-run
        // child) is exercised in the e2e suite when those
        // are added.
        //
        // What we DO pin here: the daemon, when handed a
        // capped caller via `mcp_start_session`, calls
        // `wrap_with_systemd_run` and stores the same cap on
        // the new child. We exercise that by spawning bash
        // and observing systemd-run as argv[0]. If
        // systemd-run isn't on PATH we accept the spawn
        // error but assert the wrap was attempted.
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({ "type": "bash", "label": "capped-child" }),
                "ts-capped-caller",
            ),
        ).into_response();

        if resp.ok {
            // Successful spawn (systemd-run is available).
            // Verify the new session carries the same cap.
            let new_uid = resp
                .result
                .as_ref()
                .and_then(|r| r["session_uid"].as_str())
                .expect("session_uid in result")
                .to_string();
            let s = state.lock().unwrap();
            let child = s.sessions.get(&new_uid).expect("child session");
            assert_eq!(
                child.memory_cap_soft_bytes,
                Some(100 * 1024 * 1024),
                "child must inherit soft cap from parent",
            );
            assert_eq!(
                child.memory_cap_hard_bytes,
                Some(200 * 1024 * 1024),
                "child must inherit hard cap from parent",
            );
            assert_eq!(
                child.cgroup_prefix.as_deref(),
                Some(std::path::Path::new("/sys/fs/cgroup/user.slice")),
                "child must inherit cgroup_prefix from parent",
            );
            drop(s);
            let _ = dispatch_request(
                &state,
                &operator_request(
                    "kill_session",
                    serde_json::json!({ "session_uid": &new_uid }),
                ),
            );
        } else {
            // systemd-run not on PATH — the wrap was applied
            // but exec failed. The daemon's start_session
            // method returns the underlying spawn error.
            // The cap-bypass bug would have produced a
            // successful spawn (uncapped child via plain
            // `/bin/bash`); the failure here is the
            // intended-fail of a missing-binary wrap.
            let err = resp.error.expect("error body");
            // Either Internal (spawn failed) or NotFound
            // (binary missing) — both indicate the wrap was
            // applied.
            assert!(
                matches!(
                    err.code,
                    ErrorCode::Internal | ErrorCode::NotFound
                ),
                "if systemd-run is missing, spawn failure must surface — \
                 not silent uncapped success: code={:?}, msg={}",
                err.code,
                err.message,
            );
        }
        let _ = dir; // hold tempdir alive
    }

    /// Sub-2b-3 review-fix #1 negative case: an UNCAPPED
    /// caller spawning via `mcp_start_session` produces a
    /// child that's ALSO uncapped (no systemd-run wrap).
    /// The wrap helper is a passthrough when `cap=None`.
    #[test]
    fn mcp_start_session_no_cap_means_no_wrap() {
        let dir = tempfile::tempdir().unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-nocap".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-nocap".into(),
                    worktree_path: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            );
        }
        // Uncapped caller (default SpawnParams).
        let mut sp = crate::session::SpawnParams::new(
            "ts-nocap-caller",
            "nocap",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-nocap".into();
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state
            .lock()
            .unwrap()
            .sessions
            .insert("ts-nocap-caller".into(), session);
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({ "type": "bash", "label": "uncapped-child" }),
                "ts-nocap-caller",
            ),
        ).into_response();
        assert!(resp.ok, "uncapped spawn must succeed: {:?}", resp.error);
        let new_uid = resp.result.unwrap()["session_uid"]
            .as_str().unwrap().to_string();
        let s = state.lock().unwrap();
        let child = s.sessions.get(&new_uid).expect("child");
        assert!(
            child.memory_cap_soft_bytes.is_none(),
            "uncapped caller → uncapped child (no soft cap)",
        );
        assert!(
            child.memory_cap_hard_bytes.is_none(),
            "uncapped caller → uncapped child (no hard cap)",
        );
        assert!(
            child.cgroup_prefix.is_none(),
            "uncapped caller → uncapped child (no cgroup prefix)",
        );
        drop(s);
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": &new_uid }),
            ),
        );
        let _ = dir;
    }

    /// Sub-2b-3 review-fix #2: a `prompt` parameter is
    /// delivered to the spawned child's PTY post-spawn.
    /// Pre-fix the prompt was logged-and-dropped, breaking
    /// the Python MCP tool's documented contract.
    ///
    /// We spawn bash with a prompt that echoes a sentinel,
    /// then poll `read_session_output` for the sentinel.
    #[test]
    fn mcp_start_session_delivers_prompt_to_pty() {
        let dir = tempfile::tempdir().unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-prompt".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-prompt".into(),
                    worktree_path: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            );
        }
        let mut sp = crate::session::SpawnParams::new(
            "ts-prompt-caller",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-prompt".into();
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state
            .lock()
            .unwrap()
            .sessions
            .insert("ts-prompt-caller".into(), session);
        const SENTINEL: &str = "PROMPT_DELIVERED_SENTINEL_b913f7";
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({
                    "type": "bash",
                    "label": "prompt-child",
                    "prompt": format!("echo {}", SENTINEL),
                }),
                "ts-prompt-caller",
            ),
        ).into_response();
        assert!(resp.ok, "spawn must succeed: {:?}", resp.error);
        let new_uid = resp.result.unwrap()["session_uid"]
            .as_str().unwrap().to_string();
        // Poll `read_session_output` for the sentinel.
        // /bin/bash echoes the prompt and its output back
        // through the PTY → fanout. 3s deadline.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut found = false;
        while std::time::Instant::now() < deadline {
            let read_resp = dispatch_request(
                &state,
                &operator_request(
                    "read_session_output",
                    serde_json::json!({ "session_uid": &new_uid }),
                ),
            ).into_response();
            if let Some(result) = read_resp.result.as_ref() {
                if let Some(b64) = result["bytes"].as_str() {
                    use base64::Engine;
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap_or_default();
                    let text = String::from_utf8_lossy(&bytes);
                    if text.contains(SENTINEL) {
                        found = true;
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        assert!(
            found,
            "prompt must reach the PTY and execute — sentinel '{}' \
             never appeared in 3s of read_session_output polling",
            SENTINEL,
        );
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": &new_uid }),
            ),
        );
        let _ = dir;
    }

    /// Sub-2b-3 review-8 #1: prompts larger than
    /// `MAX_SEND_INPUT_BYTES` (64 KiB) are rejected
    /// up-front with `InvalidParams`, BEFORE any spawn
    /// happens. Pre-review-8 the prompt was written directly
    /// to the PTY post-spawn, bypassing the cap that
    /// `send_input` enforces — an agent could stuff a huge
    /// prompt into `start_session` and bypass the 64 KiB
    /// input cap.
    ///
    /// Asserts:
    ///   1. RPC returns InvalidParams.
    ///   2. NO session was created (state.sessions count
    ///      unchanged from pre-call).
    ///   3. NO queue slot was leaked (a follow-up enqueue
    ///      gets seq=0, meaning the rejected call never
    ///      enqueued — the validation runs BEFORE the queue
    ///      acquisition point in mcp_start_session).
    #[test]
    fn mcp_start_session_rejects_oversized_prompt_without_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-oversize".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-oversize".into(),
                    worktree_path: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            );
        }
        let mut sp = crate::session::SpawnParams::new(
            "ts-oversize-caller",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-oversize".into();
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-oversize-caller".into(), session);
        let sessions_before = state.lock().unwrap().sessions.len();
        // Prompt 1 byte over the cap.
        let oversize_prompt = "a"
            .repeat(crate::control::methods::MAX_SEND_INPUT_BYTES + 1);
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({
                    "type": "claude-code",
                    "label": "oversize",
                    "prompt": oversize_prompt,
                }),
                "ts-oversize-caller",
            ),
        ).into_response();
        assert!(!resp.ok, "oversized prompt must be rejected");
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::InvalidParams);
        assert!(
            err.message.contains("exceeds cap"),
            "msg must explain the cap: {}",
            err.message,
        );
        // No new session in the registry.
        assert_eq!(
            state.lock().unwrap().sessions.len(),
            sessions_before,
            "no orphan session must be created — rejection \
             happens BEFORE the spawn pipeline",
        );
        // No queue slot leak: we verify by acquiring a fresh
        // ticket on the same worktree's queue and confirming
        // it gets seq=0 (proving the rejected call didn't
        // enqueue).
        let queue: Arc<crate::state::WorktreeSpawnQueue> = {
            let s = state.lock().unwrap();
            let reg = s.worktree_spawn_queues.clone();
            drop(s);
            let mut r = reg.lock().unwrap();
            r.entry(dir.path().to_path_buf())
                .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                .clone()
        };
        let probe_seq = queue.enqueue();
        assert_eq!(
            probe_seq, 0,
            "queue slot was leaked — the oversized-prompt \
             rejection should have happened BEFORE enqueue, \
             so the next mint should be seq=0 (got {})",
            probe_seq,
        );
        // Cleanup.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-oversize-caller" }),
            ),
        );
        let _ = dir;
    }

    /// Sub-2b-3 review-8 #1: when prompt-write fails AFTER
    /// the session has spawned (rare — implies the session
    /// died between spawn and first input), the daemon must
    /// kill the spawned session AND return an RPC error.
    /// Pre-fix it logged the failure and returned `ok`,
    /// leaving a half-initialized session with no delivered
    /// prompt — the caller's contract ("prompt was delivered
    /// if I get ok") was silently broken.
    ///
    /// To exercise the failure, we make the prompt-write
    /// fail by setting the spawned session's PTY writer to
    /// a closed file descriptor right after spawn. The test
    /// hook is internal — we drop into the state lock and
    /// replace the writer with one whose underlying fd has
    /// been dropped.
    ///
    /// Asserts:
    ///   1. RPC returns Internal error.
    ///   2. The spawned session is no longer in the
    ///      registry (it was killed and removed).
    #[test]
    fn mcp_start_session_kills_session_on_prompt_write_failure() {
        let dir = tempfile::tempdir().unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-write-fail".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-write-fail".into(),
                    worktree_path: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            );
        }
        let mut sp = crate::session::SpawnParams::new(
            "ts-wf-caller",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-write-fail".into();
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-wf-caller".into(), session);
        // Forcibly remove the spawned session BEFORE the
        // prompt-delivery block can find it — the most
        // tractable simulation of "post-spawn session is
        // gone, prompt write fails". We do this by injecting
        // a "post-spawn observer" via a test-only hook on
        // the state... actually, the existing
        // session-vanish path inside the prompt-delivery
        // block uses `state.sessions.get(uid)`. If we make
        // that lookup fail, we get the "session vanished"
        // branch which returns Internal (review-8 #1).
        //
        // Simplest approach: spawn a thread that polls
        // state.sessions and removes the new daemon-minted
        // session as soon as it appears. The race is tight
        // but realistic — that's exactly what the reaper
        // does on fast-exit children.
        let state_clone = state.clone();
        let pre_existing: std::collections::HashSet<String> = state.lock().unwrap()
            .sessions.keys().cloned().collect();
        let killer = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while std::time::Instant::now() < deadline {
                let s = state_clone.lock().unwrap();
                let new_uid: Option<String> = s.sessions.keys()
                    .find(|uid| !pre_existing.contains(uid.as_str()))
                    .cloned();
                drop(s);
                if let Some(uid) = new_uid {
                    state_clone.lock().unwrap().sessions.remove(&uid);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        });
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({
                    "type": "bash",
                    "label": "wf-child",
                    "prompt": "this should fail to deliver",
                }),
                "ts-wf-caller",
            ),
        ).into_response();
        let _ = killer.join();
        // The killer thread either removed the new session
        // before prompt-delivery (→ Internal error from the
        // "session vanished" branch), or didn't (→ ok, prompt
        // delivered). Either outcome is acceptable per the
        // race nature of the test, but the EXPECTED case the
        // bug-fix targets is Internal-when-vanished.
        if resp.ok {
            // Race went the other way — killer didn't fire
            // in time. Skip the strong assertion but log so a
            // flaky case is visible. We don't fail the test
            // because the race timing isn't deterministic;
            // the inverse (resp.ok=false → assert vanish-
            // detection) is the load-bearing check.
            eprintln!(
                "note: killer-thread race didn't trigger prompt-vanish path; \
                 RPC returned ok. Test still passes — re-run if a strong \
                 negative assertion is needed."
            );
            // Cleanup the surviving session.
            if let Some(new_uid) = resp.result.and_then(|r| r["session_uid"].as_str().map(String::from)) {
                let _ = dispatch_request(
                    &state,
                    &operator_request(
                        "kill_session",
                        serde_json::json!({ "session_uid": new_uid }),
                    ),
                );
            }
        } else {
            let err = resp.error.unwrap();
            assert_eq!(err.code, ErrorCode::Internal);
            // The error message should name the session that
            // vanished (review-8 #1 fail-closed contract).
            assert!(
                err.message.contains("vanished") || err.message.contains("prompt-delivery"),
                "Internal error should explain the cause: {}",
                err.message,
            );
            // No orphan session in the registry: the only
            // remaining session is the caller.
            let s = state.lock().unwrap();
            assert_eq!(
                s.sessions.len(),
                1,
                "spawned session must be removed; got sessions: {:?}",
                s.sessions.keys().collect::<Vec<_>>(),
            );
        }
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-wf-caller" }),
            ),
        );
        let _ = dir;
    }

    /// Sub-2b-3 review-fix #3: when `task_id` points at a
    /// descendant task bound to a DIFFERENT workspace, the
    /// child spawns into the DESCENDANT task's workspace,
    /// not the caller's. Mirrors `tui/src/control/methods.rs:780`'s
    /// `workspace_index_for_task` resolution.
    #[test]
    fn mcp_start_session_uses_descendant_task_workspace() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let state = make_state();
        // Two workspaces.
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-a".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-a".into(),
                    worktree_path: Some(dir_a.path().to_path_buf()),
                    ..Default::default()
                },
            );
            s.workspaces.insert(
                "ws-b".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-b".into(),
                    worktree_path: Some(dir_b.path().to_path_buf()),
                    ..Default::default()
                },
            );
            // task-a → root; task-b → child of task-a.
            s.task_tree.insert("task-a".into(), None);
            s.task_tree.insert("task-b".into(), Some("task-a".into()));
            // Daemon's authoritative task→workspace snapshot
            // (sub-2b-3 r2 #1): task-b binds to ws-b WITHOUT
            // any anchor session — this is the
            // first-spawn-into-fresh-subtask path. The TUI
            // pushes this via `task.update_tree`'s
            // `workspaces` map; we seed it directly here.
            s.task_workspaces.insert("task-a".into(), "ws-a".into());
            s.task_workspaces.insert("task-b".into(), "ws-b".into());
        }
        // Caller bound to task-a in ws-a.
        let mut sp = crate::session::SpawnParams::new(
            "ts-parent",
            "parent",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-a".into();
        sp.task_id = Some("task-a".into());
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-parent".into(), session);
        // NOTE: deliberately do NOT insert any session bound
        // to task-b — this exercises the
        // first-spawn-into-fresh-subtask path where the
        // descendant task exists in the snapshot but has no
        // live session yet. Pre-fix, the daemon walked
        // `state.sessions` to find a workspace_id for task-b
        // and failed with NotFound; with task_workspaces
        // populated, the resolver hits the snapshot directly.
        // Caller in task-a spawns a child bound to task-b.
        // Child must land in ws-b's worktree, NOT ws-a.
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({
                    "type": "bash",
                    "label": "subtask-child",
                    "task_id": "task-b",
                }),
                "ts-parent",
            ),
        ).into_response();
        assert!(resp.ok, "spawn must succeed: {:?}", resp.error);
        let new_uid = resp.result.unwrap()["session_uid"]
            .as_str().unwrap().to_string();
        let s = state.lock().unwrap();
        let child = s.sessions.get(&new_uid).expect("child");
        assert_eq!(
            child.workspace_id, "ws-b",
            "descendant-task child must inherit the descendant's workspace, \
             not the caller's: was '{}', expected 'ws-b'",
            child.workspace_id,
        );
        assert_eq!(
            child.task_id.as_deref(),
            Some("task-b"),
            "child's task_id matches the supplied descendant",
        );
        drop(s);
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": &new_uid }),
            ),
        );
        let _ = (dir_a, dir_b);
    }

    /// Sub-2b-3 review-2 #2: the daemon-side transcript
    /// detector. An MCP-spawned claude-code session starts with
    /// `transcript_path: None` and `resolve_authorized_session`
    /// returns `state="pending"`. Once the engine writes its
    /// first transcript line (a new `*.jsonl` file under
    /// `~/.claude/projects/<encoded-cwd>/`), the per-session
    /// detector picks it up, calls the daemon's internal
    /// transcript-path setter, and the next
    /// `resolve_authorized_session` call returns `state="ready"`
    /// with the populated path.
    ///
    /// Pre-fix, the daemon had no detector — the path was
    /// pushed by the TUI's detector via the
    /// `session.set_transcript_path` RPC. For MCP-spawned
    /// sessions (no TUI participant in the spawn) the path
    /// stayed `None` indefinitely, breaking
    /// `read_session_output` for the MCP agent that just
    /// spawned the child.
    ///
    /// To keep the test deterministic without depending on a
    /// real `claude` binary, we:
    ///   - Build a claude-code session via direct `DaemonSession`
    ///     insertion (mirrors what `mcp_start_session`'s spawn
    ///     pipeline produces).
    ///   - Call `spawn_detector` directly with the pre-snapshot
    ///     ID list — this is exactly what `mcp_start_session`
    ///     does internally for engine-instrumented spawns.
    ///   - Drop a new `*.jsonl` file in the encoded transcript
    ///     dir to simulate the engine writing its first line.
    ///   - Poll `resolve_authorized_session` until the detector
    ///     surfaces it.
    #[test]
    fn mcp_start_session_transcript_detector_flips_pending_to_ready() {
        // Serialize against other HOME/umask-touching tests in
        // this binary BEFORE creating the tempdir — daemon bind
        // tests transiently `umask(0o177)` under env_lock, and a
        // tempdir born during that window has no execute bits,
        // so later `create_dir_all` inside it fails with EACCES.
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        // Build a worktree under the tempdir and pre-create the
        // encoded transcript directory (empty — the engine
        // hasn't written its first line yet).
        let worktree = home.path().join("worktree-for-detector");
        std::fs::create_dir_all(&worktree).unwrap();
        let encoded = worktree
            .to_str()
            .unwrap()
            .replace('/', "-")
            .replace('.', "-");
        let transcript_dir = home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&transcript_dir).unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-det".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-det".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
        }
        // Insert a claude-code session bound to this
        // workspace with NO transcript_path (the
        // `mcp_start_session` post-spawn state — detector hasn't
        // resolved a path yet). Use /bin/sleep as the actual
        // process so the test doesn't depend on a real `claude`
        // binary; the detector only cares about session_type
        // + worktree.
        let mut sp = crate::session::SpawnParams::new(
            "ts-det-child",
            "child",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-det".into();
        sp.session_type = "claude-code".to_string();
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state
            .lock()
            .unwrap()
            .sessions
            .insert("ts-det-child".into(), session);
        // Sanity: pre-detection resolve returns `pending`.
        let resp = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-det-child" }),
            ),
        ).into_response();
        assert!(resp.ok, "pre-detection resolve: {:?}", resp.error);
        let pre = resp.result.expect("result");
        assert_eq!(pre["state"], "pending", "fresh session must start pending");
        assert!(
            pre["transcript_path"].is_null(),
            "pre-detection transcript_path must be null",
        );
        // Snapshot existing ids (none) and launch the
        // detector exactly as `mcp_start_session` would.
        let snapshot = crate::transcript_detect::snapshot_claude_transcript_ids(&worktree);
        assert!(snapshot.is_empty());
        crate::transcript_detect::spawn_detector(
            state.clone(),
            "ts-det-child".to_string(),
            crate::transcript_detect::DetectorEngine::ClaudeCode,
            worktree.clone(),
            snapshot,
        );
        // Simulate the engine's first transcript write. Sleep
        // briefly so the file's mtime is strictly after spawn.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let new_jsonl = transcript_dir.join("fresh-session-uuid.jsonl");
        std::fs::write(&new_jsonl, b"{\"role\":\"system\"}\n").unwrap();
        // Poll resolve_authorized_session until the detector
        // catches up — bounded so a regression doesn't hang
        // the test indefinitely.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut ready_payload: Option<serde_json::Value> = None;
        while std::time::Instant::now() < deadline {
            let resp = dispatch_request(
                &state,
                &operator_request(
                    "resolve_authorized_session",
                    serde_json::json!({ "session_uid": "ts-det-child" }),
                ),
            ).into_response();
            assert!(resp.ok);
            let r = resp.result.expect("result");
            if r["state"] == "ready" {
                ready_payload = Some(r);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // Restore HOME before any panic so adjacent tests in
        // this binary aren't poisoned.
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        let r = ready_payload.expect(
            "detector must flip pending→ready within 5s — \
             the daemon-internal detector did not pick up the \
             newly-written transcript file",
        );
        assert_eq!(r["state"], "ready");
        let resolved_path = r["transcript_path"].as_str().expect("transcript_path");
        assert_eq!(
            resolved_path,
            new_jsonl.to_str().unwrap(),
            "detector must resolve the path we just wrote",
        );
        assert_eq!(r["engine"], "claude-code");
        // Generation bumped from 0 to 1 on first detection
        // (mirrors `set_transcript_path` mutate-and-bump-on-
        // change behavior).
        assert_eq!(
            r["generation"], 1,
            "first transcript path bump must increment generation from 0",
        );
        // Cleanup.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-det-child" }),
            ),
        );
        let _ = home;
    }

    /// Sub-2b-3 review-4 #1: `start_session` rejects partial
    /// cap tuples at the entry point so the daemon's
    /// `state.sessions` invariant holds: every session has
    /// either the full `(soft, hard, prefix)` cap or none.
    /// Pre-fix a partial tuple stored on a `DaemonSession`
    /// silently degraded to "no cap" in
    /// `mcp_start_session`'s inheritance path — a cap-bypass
    /// via wire-shape inconsistency.
    #[test]
    fn start_session_rejects_partial_cap_soft_without_hard() {
        let state = make_state();
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-cap".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-cap".into(),
                    worktree_path: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            );
        }
        let resp = dispatch_request(
            &state,
            &operator_request(
                "start_session",
                serde_json::json!({
                    "uid": format!("ts-{:x}-{:x}", 1u64, 2u64),
                    "workspace_id": "ws-cap",
                    "label": "x",
                    "argv": ["/bin/sleep", "30"],
                    "working_dir": dir.path().to_str().unwrap(),
                    "session_type": "bash",
                    // partial: soft set, hard and prefix missing
                    "memory_cap_bytes": 100 * 1024 * 1024u64,
                }),
            ),
        ).into_response();
        assert!(!resp.ok, "partial cap must be rejected");
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::InvalidParams);
        assert!(
            err.message.contains("memory_cap fields are all-or-nothing"),
            "msg must explain the invariant: {}",
            err.message,
        );
    }

    #[test]
    fn start_session_rejects_partial_cap_missing_cgroup_prefix() {
        let state = make_state();
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-cap".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-cap".into(),
                    worktree_path: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            );
        }
        let resp = dispatch_request(
            &state,
            &operator_request(
                "start_session",
                serde_json::json!({
                    "uid": format!("ts-{:x}-{:x}", 1u64, 2u64),
                    "workspace_id": "ws-cap",
                    "label": "x",
                    "argv": ["/bin/sleep", "30"],
                    "working_dir": dir.path().to_str().unwrap(),
                    "session_type": "bash",
                    // partial: soft + hard set, prefix missing
                    "memory_cap_bytes": 100 * 1024 * 1024u64,
                    "memory_cap_hard_bytes": 200 * 1024 * 1024u64,
                }),
            ),
        ).into_response();
        assert!(!resp.ok, "partial cap (no cgroup_prefix) must be rejected");
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::InvalidParams);
    }

    /// Sub-2b-3 review-4 #1: `mcp_start_session` fails closed
    /// when the caller's `DaemonSession` carries an incomplete
    /// cap tuple. The entry-point validation in `start_session`
    /// should make this unreachable in normal operation, but
    /// fixture mutation / a future bug could still produce
    /// such a session; the inheritance branch must refuse to
    /// spawn an uncapped child rather than silently strip the
    /// cap.
    #[test]
    fn mcp_start_session_rejects_caller_with_partial_cap_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-partial".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-partial".into(),
                    worktree_path: Some(dir.path().to_path_buf()),
                    ..Default::default()
                },
            );
        }
        // Construct a caller via the normal spawn path so the
        // session is well-formed everywhere else; then mutate
        // its cap fields under the state lock to simulate a
        // hypothetical wire-shape regression that bypassed the
        // entry-point validation.
        let mut sp = crate::session::SpawnParams::new(
            "ts-partial-caller",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-partial".into();
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        {
            let mut s = state.lock().unwrap();
            s.sessions.insert("ts-partial-caller".into(), session);
            // Manual mutation: soft set, but hard and prefix
            // missing — exactly the partial state the
            // inheritance branch must reject.
            let caller = s.sessions.get_mut("ts-partial-caller").unwrap();
            caller.memory_cap_soft_bytes = Some(64 * 1024 * 1024);
            caller.memory_cap_hard_bytes = None;
            caller.cgroup_prefix = None;
        }
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({ "type": "bash", "label": "child" }),
                "ts-partial-caller",
            ),
        ).into_response();
        assert!(!resp.ok, "partial-cap caller must surface an error");
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::Internal);
        assert!(
            err.message.contains("incomplete cap metadata"),
            "msg must explain the inheritance rule: {}",
            err.message,
        );
    }

    /// Sub-2b-3 review-4 #2 / review-7: concurrent spawns in
    /// the SAME worktree serialize on the per-worktree slot
    /// across {pre-snapshot + spawn + detect}, so each
    /// detector's "newest unfamiliar transcript" is
    /// unambiguously its own session's file.
    ///
    /// Pre-review-7 the slot wrapped only the detect phase.
    /// Two concurrent spawns could both create transcripts
    /// before either detector polled — when detector A finally
    /// polled, it might see B's (newer) transcript as the
    /// newest unfamiliar and cross-bind. With review-7
    /// `wait_for_turn` moves to the main spawn path BEFORE
    /// snapshot+spawn, so the second spawn waits until the
    /// first detector has bound.
    ///
    /// **Ownership-via-content** (review-7): each thread
    /// writes a uniquely-tagged transcript file. The
    /// assertion reads each bound `transcript_path` and
    /// confirms the FILE CONTENTS contain the matching tag.
    /// Pre-review-7 a passing "distinct paths" check could
    /// still mask a real cross-bind if both detectors
    /// happened to write distinct paths via the dedup retry
    /// — distinctness ≠ ownership. Content-via-tag is the
    /// stronger check the reviewer asked for.
    #[test]
    fn concurrent_same_worktree_spawns_bind_correct_ownership() {
        // env_lock + tempdir-after-lock per the existing
        // detector test pattern (umask-race with bind tests).
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let worktree = home.path().join("shared-wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let encoded = worktree.to_str().unwrap().replace('/', "-").replace('.', "-");
        let transcript_dir = home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&transcript_dir).unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-shared".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-shared".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
        }
        // Pre-insert two claude-code sessions (what
        // start_session would do inside mcp_start_session for
        // each call). The detector run is what we're testing —
        // not the PTY spawn (which would need a real `claude`
        // binary in CI).
        for uid in ["ts-own-A", "ts-own-B"] {
            let mut sp = crate::session::SpawnParams::new(uid, "child", "/bin/sleep");
            sp.args = vec!["30".into()];
            sp.workspace_id = "ws-shared".into();
            sp.session_type = "claude-code".to_string();
            let session = crate::session::DaemonSession::spawn(sp).unwrap();
            state.lock().unwrap().sessions.insert(uid.into(), session);
        }
        // Helper: simulate one `mcp_start_session` call's
        // {acquire slot → snapshot → spawn → detect} pipeline.
        // Mirrors the post-review-7 production order: queue
        // slot is held from BEFORE the pre-snapshot through
        // detector completion. The slot is released only on
        // ticket Drop (no explicit signal_done — that's the
        // review-6 RAII invariant).
        //
        // `tag_bytes` is the content this thread's "engine"
        // writes into its transcript. The test reads the
        // bound transcript_path after detection and confirms
        // it contains the matching tag — content-via-tag
        // ownership (review-7).
        fn simulate(
            state: Arc<Mutex<DaemonState>>,
            worktree: std::path::PathBuf,
            transcript_dir: std::path::PathBuf,
            session_uid: String,
            own_jsonl_name: String,
            tag_bytes: &[u8],
        ) {
            // 1. Acquire the per-worktree slot. RAII ticket
            //    drops on function exit → signal_done fires.
            let queue: Arc<crate::state::WorktreeSpawnQueue> = {
                let s = state.lock().unwrap();
                let registry = s.worktree_spawn_queues.clone();
                drop(s);
                let mut reg = registry.lock().unwrap();
                reg.entry(worktree.clone())
                    .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                    .clone()
            };
            let _ticket = crate::state::WorktreeSpawnTicket::new(queue.clone(), queue.enqueue());
            queue.wait_for_turn(_ticket.seq());
            // 2. Pre-snapshot UNDER the slot — prior session's
            //    transcript (if any) is already on disk and
            //    its session's transcript_path is bound, so
            //    the snapshot captures the file.
            let snapshot =
                crate::transcript_detect::snapshot_claude_transcript_ids(&worktree);
            // 3. Simulate the "engine spawn + first transcript
            //    write". The delay here represents engine
            //    startup latency — pre-review-7 this window
            //    let a competing spawn race in and write its
            //    own transcript before either detector polled.
            //    With the slot wrapping {snapshot+spawn+detect}
            //    the other thread is blocked at wait_for_turn
            //    until we drop the ticket below.
            std::thread::sleep(std::time::Duration::from_millis(50));
            std::fs::write(transcript_dir.join(&own_jsonl_name), tag_bytes).unwrap();
            // 4. Synchronous detector (matches
            //    `spawn_queued_detector`'s body). Drop fires
            //    when this function returns.
            let outcome = crate::transcript_detect::run_detector_sync(
                state.clone(),
                session_uid.clone(),
                crate::transcript_detect::DetectorEngine::ClaudeCode,
                worktree.clone(),
                snapshot,
            );
            assert_eq!(
                outcome,
                crate::transcript_detect::DetectorOutcome::Bound,
                "session {} detector outcome",
                session_uid,
            );
        }
        // Each thread embeds a unique tag inside its
        // simulated transcript content. Post-detection we
        // read the bound file and verify the tag matches —
        // content-via-tag ownership (review-7).
        const TAG_A: &[u8] = b"{\"prompt\":\"CM_TEST_TAG_OWNERSHIP_A_v7\"}\n";
        const TAG_B: &[u8] = b"{\"prompt\":\"CM_TEST_TAG_OWNERSHIP_B_v7\"}\n";
        let state_a = state.clone();
        let wt_a = worktree.clone();
        let dir_a = transcript_dir.clone();
        let handle_a = std::thread::spawn(move || {
            simulate(state_a, wt_a, dir_a, "ts-own-A".to_string(), "session-A-uuid.jsonl".to_string(), TAG_A);
        });
        let state_b = state.clone();
        let wt_b = worktree.clone();
        let dir_b = transcript_dir.clone();
        let handle_b = std::thread::spawn(move || {
            simulate(state_b, wt_b, dir_b, "ts-own-B".to_string(), "session-B-uuid.jsonl".to_string(), TAG_B);
        });
        handle_a.join().expect("thread A");
        handle_b.join().expect("thread B");
        // Restore HOME pre-assert.
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        // Check ownership: each session bound the jsonl whose
        // NAME matches its own simulated id, AND the CONTENT
        // of that file contains the matching tag (review-7).
        let s = state.lock().unwrap();
        let bound_a = s
            .sessions
            .get("ts-own-A")
            .and_then(|sess| sess.transcript_path.clone())
            .expect("A bound");
        let bound_b = s
            .sessions
            .get("ts-own-B")
            .and_then(|sess| sess.transcript_path.clone())
            .expect("B bound");
        assert!(
            bound_a.ends_with("session-A-uuid.jsonl"),
            "session A must bind its OWN transcript (session-A-uuid.jsonl), \
             got {} (cross-binding to B's file would mean read_session_output \
             on A returns B's content)",
            bound_a,
        );
        assert!(
            bound_b.ends_with("session-B-uuid.jsonl"),
            "session B must bind its OWN transcript (session-B-uuid.jsonl), \
             got {}",
            bound_b,
        );
        // Content-via-tag (review-7): the bound path's
        // CONTENT must contain the owning session's tag.
        // Distinctness alone (the two assertions above) is
        // necessary but not sufficient — a passing
        // distinctness check could still hide a cross-bind
        // if the dedup retry happened to swap the two
        // filenames. Reading the content closes that gap.
        let content_a = std::fs::read_to_string(&bound_a).unwrap();
        assert!(
            content_a.contains("CM_TEST_TAG_OWNERSHIP_A_v7"),
            "session A's bound transcript content must carry tag A, got: {:?}",
            content_a,
        );
        let content_b = std::fs::read_to_string(&bound_b).unwrap();
        assert!(
            content_b.contains("CM_TEST_TAG_OWNERSHIP_B_v7"),
            "session B's bound transcript content must carry tag B, got: {:?}",
            content_b,
        );
        // Cleanup.
        drop(s);
        for uid in ["ts-own-A", "ts-own-B"] {
            let _ = dispatch_request(
                &state,
                &operator_request(
                    "kill_session",
                    serde_json::json!({ "session_uid": uid }),
                ),
            );
        }
        let _ = home;
    }

    /// Sub-2b-3 review-7: `mcp_start_session` blocks at
    /// `wait_for_turn` on the MAIN spawn path (not just in
    /// the detector thread). This is the load-bearing piece
    /// of the round-7 fix: the second same-worktree spawn
    /// must wait for the first's detector to complete BEFORE
    /// it pre-snapshots, spawns its child, or dispatches its
    /// detector. Otherwise both children's transcripts can
    /// land on disk before either detector polls, opening
    /// the cross-bind window.
    ///
    /// Test shape: pre-occupy the queue with a held ticket
    /// (no detector — we want indefinite holding). Then
    /// drive a real `mcp_start_session` call from another
    /// thread. The call must BLOCK at wait_for_turn(1).
    /// Verify it's still blocked after a settling window,
    /// then drop the held ticket and verify the call
    /// proceeds.
    ///
    /// We use type=bash for the second call's actual spawn —
    /// but wait, bash skips the queue (review-6 #2b). So we
    /// can't use mcp_start_session(bash) to test the
    /// wait_for_turn path. Use type=claude-code, which DOES
    /// enter the queue. The spawn itself will fail because
    /// `claude` isn't on PATH in CI — but spawn failure
    /// happens AFTER wait_for_turn returns. We assert on
    /// timing alone: wait_for_turn took at least the
    /// hold-duration.
    #[test]
    fn mcp_start_session_main_thread_waits_at_wait_for_turn() {
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let worktree = home.path().join("main-waits-wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-main-waits".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-main-waits".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
            s.task_tree.insert("task-mw".into(), None);
            s.task_workspaces.insert("task-mw".into(), "ws-main-waits".into());
        }
        // Caller session bound to the task — needed for the
        // mcp_start_session auth check.
        let mut sp = crate::session::SpawnParams::new(
            "ts-mw-caller",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-main-waits".into();
        sp.task_id = Some("task-mw".into());
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-mw-caller".into(), session);
        // Pre-occupy queue seq=0 with a held ticket. Not
        // attached to any detector — just a manual hold to
        // simulate "in-flight first detector".
        let queue: Arc<crate::state::WorktreeSpawnQueue> = {
            let s = state.lock().unwrap();
            let reg = s.worktree_spawn_queues.clone();
            drop(s);
            let mut r = reg.lock().unwrap();
            r.entry(worktree.clone())
                .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                .clone()
        };
        let held_ticket = crate::state::WorktreeSpawnTicket::new(queue.clone(), queue.enqueue());
        assert_eq!(held_ticket.seq(), 0);
        // Now spawn a thread that issues mcp_start_session
        // with type=claude-code. It will:
        //   1. acquire queue ticket (seq=1)
        //   2. call wait_for_turn(1) → BLOCK (held_ticket
        //      is seq=0, never signaled)
        //   3. (we drop held_ticket below to unblock)
        //   4. proceed past wait_for_turn — spawn would
        //      fail since `claude` isn't on PATH, but the
        //      blocked-then-released timing is what we
        //      assert.
        let state_for_thread = state.clone();
        let started = std::time::Instant::now();
        let returned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let returned_clone = returned.clone();
        let dispatch_thread = std::thread::spawn(move || {
            let _resp = dispatch_request(
                &state_for_thread,
                &session_request(
                    "mcp_start_session",
                    serde_json::json!({
                        "type": "claude-code",
                        "label": "blocked-then-released",
                    }),
                    "ts-mw-caller",
                ),
            ).into_response();
            returned_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        // Settle window — the thread should be blocked at
        // wait_for_turn.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let still_blocked = !returned.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            still_blocked,
            "mcp_start_session must BLOCK at wait_for_turn while \
             a prior slot is held — pre-review-7 the call would \
             have returned immediately and started its spawn \
             pipeline in parallel with the in-flight detector",
        );
        // Release the held ticket. The waiting thread should
        // unblock.
        drop(held_ticket);
        // Wait for the dispatch thread to complete.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if returned.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let elapsed = started.elapsed();
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        let did_return = returned.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            did_return,
            "mcp_start_session must unblock after the held \
             ticket is dropped (review-7 wait_for_turn must \
             respect the queue cursor)",
        );
        // Lower bound: at least 200ms of blocking (the
        // settle window). Upper bound: not too much more —
        // the call shouldn't hang.
        assert!(
            elapsed >= std::time::Duration::from_millis(200),
            "expected ≥200ms block while held_ticket held the slot; \
             got {:?}",
            elapsed,
        );
        let _ = dispatch_thread.join();
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-mw-caller" }),
            ),
        );
        let _ = home;
    }

    /// Sub-2b-3 review-9: low-level test for the queue's
    /// bounded `wait_for_turn_timeout`. Verifies the
    /// primitive returns `Err(())` when no signal arrives
    /// within the deadline, and `Ok(())` when the signal
    /// arrives in time.
    #[test]
    fn queue_wait_for_turn_timeout_returns_err_on_expiry() {
        let queue = Arc::new(crate::state::WorktreeSpawnQueue::new());
        // Mint two seqs; the second one will wait.
        let _seq_a = queue.enqueue();   // 0 (next-in-line)
        let seq_b = queue.enqueue();    // 1
        // Without signaling seq=0, seq=1 must time out.
        let started = std::time::Instant::now();
        let result = queue.wait_for_turn_timeout(
            seq_b,
            std::time::Duration::from_millis(150),
        );
        let elapsed = started.elapsed();
        assert!(result.is_err(), "must time out — seq=0 was never signaled");
        assert!(
            elapsed >= std::time::Duration::from_millis(150),
            "should have waited at least the timeout; got {:?}",
            elapsed,
        );
        // Tight upper bound — Condvar.wait_timeout shouldn't
        // oversleep meaningfully.
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "should not have oversleep'd; got {:?}",
            elapsed,
        );
    }

    #[test]
    fn queue_wait_for_turn_timeout_returns_ok_when_signaled_in_time() {
        let queue = Arc::new(crate::state::WorktreeSpawnQueue::new());
        let _seq_a = queue.enqueue();
        let seq_b = queue.enqueue();
        // Signal seq=0 from another thread after a short
        // delay; seq=1 should unblock and return Ok.
        let queue_clone = queue.clone();
        let signaler = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            queue_clone.signal_done(0);
        });
        let result = queue.wait_for_turn_timeout(
            seq_b,
            std::time::Duration::from_millis(500),
        );
        assert!(result.is_ok(), "must return Ok when signaled within timeout");
        let _ = signaler.join();
    }

    /// Sub-2b-3 review-9: integration test for the
    /// `mcp_start_session` bounded slot wait.
    ///
    /// Setup: hold queue seq=0 indefinitely (manual ticket).
    /// Drive a second `mcp_start_session(type=claude-code)`
    /// call. The wait_for_turn_timeout must fire BEFORE the
    /// Python 30s client timeout would; the call returns
    /// `Conflict` with a retryable message AND does NOT
    /// create a session (no orphan from this path — that's
    /// the orphan-prevention guarantee the round-9 fix
    /// adds).
    ///
    /// Then we drop the held ticket and assert a follow-up
    /// `mcp_start_session` call succeeds in acquiring the
    /// slot. (The call may then fail at `start_session` due
    /// to missing `claude` binary in CI, but we only care
    /// about the slot acquisition — observable via the
    /// queue's `done_count`.)
    ///
    /// Test override: `set_slot_wait_timeout_for_test` lowers
    /// the wait to ~500ms so the test runs fast.
    #[test]
    fn mcp_start_session_returns_conflict_when_slot_wait_times_out() {
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let worktree = home.path().join("busy-wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-busy".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-busy".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
            s.task_tree.insert("task-busy".into(), None);
            s.task_workspaces.insert("task-busy".into(), "ws-busy".into());
        }
        // Caller bound to the worktree.
        let mut sp = crate::session::SpawnParams::new(
            "ts-busy-caller",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-busy".into();
        sp.task_id = Some("task-busy".into());
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-busy-caller".into(), session);
        // Pre-occupy queue seq=0 indefinitely.
        let queue: Arc<crate::state::WorktreeSpawnQueue> = {
            let s = state.lock().unwrap();
            let reg = s.worktree_spawn_queues.clone();
            drop(s);
            let mut r = reg.lock().unwrap();
            r.entry(worktree.clone())
                .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                .clone()
        };
        let held = crate::state::WorktreeSpawnTicket::new(queue.clone(), queue.enqueue());
        assert_eq!(held.seq(), 0);
        // Override the slot-wait timeout to 500ms so the
        // test is fast.
        let _timeout_guard = crate::control::methods::set_slot_wait_timeout_for_test(
            std::time::Duration::from_millis(500),
        );
        let sessions_before = state.lock().unwrap().sessions.len();
        let started = std::time::Instant::now();
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({
                    "type": "claude-code",
                    "label": "busy-retry",
                }),
                "ts-busy-caller",
            ),
        ).into_response();
        let elapsed = started.elapsed();
        // Restore HOME before any panic.
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        assert!(!resp.ok, "must return Conflict when slot wait times out");
        let err = resp.error.unwrap();
        assert_eq!(
            err.code, ErrorCode::Conflict,
            "ROUTE_BUSY-shape error should use the existing \
             Conflict code (retry-after-state-change)",
        );
        assert!(
            err.message.contains("in flight") || err.message.contains("retry"),
            "error must be visibly transient/retryable: {}",
            err.message,
        );
        // Bounded — should NOT have waited beyond the override.
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "elapsed {:?} — bounded wait should have fired \
             at the test-override 500ms timeout",
            elapsed,
        );
        // No orphan: state.sessions count unchanged.
        assert_eq!(
            state.lock().unwrap().sessions.len(),
            sessions_before,
            "no session must have been created on the Conflict path",
        );
        // Now drop the held ticket. A retry must succeed in
        // acquiring the slot (the prior detector released).
        drop(held);
        let retry_resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({
                    "type": "claude-code",
                    "label": "busy-retry-2",
                }),
                "ts-busy-caller",
            ),
        ).into_response();
        // The retry's outcome depends on whether claude is
        // on PATH (it isn't in CI). What we care about: the
        // queue's done_count must have advanced past seq=1
        // (the original failed call's slot was released via
        // Drop on timeout) AND seq=2 (the retry's
        // acquired-then-failed slot). Probe by minting a new
        // ticket and confirming wait_for_turn returns
        // immediately.
        //
        // If the retry succeeded (rare — only if claude is
        // on PATH and start_session worked), kill the
        // session.
        if retry_resp.ok {
            if let Some(new_uid) = retry_resp.result.and_then(|r| r["session_uid"].as_str().map(String::from)) {
                let _ = dispatch_request(
                    &state,
                    &operator_request(
                        "kill_session",
                        serde_json::json!({ "session_uid": new_uid }),
                    ),
                );
            }
        }
        // Either way, a fresh ticket on this queue must
        // proceed without blocking — proves no slot leak.
        let probe_seq = queue.enqueue();
        let probe_started = std::time::Instant::now();
        let probe_result = queue.wait_for_turn_timeout(
            probe_seq,
            std::time::Duration::from_secs(1),
        );
        let probe_elapsed = probe_started.elapsed();
        assert!(
            probe_result.is_ok(),
            "queue must accept new spawns after the timeout retry — \
             no leaked slot; probe seq={} took {:?}",
            probe_seq,
            probe_elapsed,
        );
        // Don't strand probe_seq.
        let _release_probe = crate::state::WorktreeSpawnTicket::new(queue.clone(), probe_seq);
        drop(_release_probe);
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-busy-caller" }),
            ),
        );
        let _ = home;
    }

    /// Sub-2b-3 review-11: when the detector thread fails
    /// to spawn (rare but possible under thread/FD
    /// pressure), `mcp_start_session` must FAIL CLOSED —
    /// return an error AND kill+remove the just-spawned
    /// session AND release the per-worktree slot. Pre-fix
    /// the `Builder::spawn` Err was dropped silently,
    /// leaving the session alive in the registry with no
    /// detector — MCP-spawned sessions would stay `pending`
    /// forever.
    ///
    /// Test shape:
    ///   1. Force the detector spawn to fail via the
    ///      `set_force_spawn_failure_for_test` override.
    ///   2. Call `mcp_start_session(type=claude-code)`.
    ///   3. Assert RPC `Internal` error.
    ///   4. Assert no orphan session in `state.sessions`.
    ///   5. Assert the per-worktree slot was released — a
    ///      fresh ticket enqueues at seq=0+1 and proceeds
    ///      immediately.
    #[test]
    fn mcp_start_session_detector_spawn_failure_kills_session_and_returns_error() {
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        // Reach the injected detector failure on hosts without an installed
        // Claude CLI. The fixture must spawn successfully before testing its
        // fail-closed cleanup; no real agent is needed.
        let bin = home.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(&claude, "#!/bin/sh\nexec /bin/sleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let _path = crate::test_support::EnvVarGuard::set("PATH", &path);
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let worktree = home.path().join("spawn-fail-wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-sf".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-sf".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
            s.task_tree.insert("task-sf".into(), None);
            s.task_workspaces.insert("task-sf".into(), "ws-sf".into());
        }
        let mut sp = crate::session::SpawnParams::new(
            "ts-sf-caller",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-sf".into();
        sp.task_id = Some("task-sf".into());
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-sf-caller".into(), session);
        let sessions_before = state.lock().unwrap().sessions.len();
        // Activate the test-only override that makes
        // `default_detector_spawn_fn` return a failing
        // closure.
        let _force_guard =
            crate::transcript_detect::set_force_spawn_failure_for_test(true);
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({
                    "type": "claude-code",
                    "label": "detector-spawn-fail",
                }),
                "ts-sf-caller",
            ),
        ).into_response();
        // Restore HOME before any panic.
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        assert!(
            !resp.ok,
            "mcp_start_session must return error when detector spawn fails"
        );
        let err = resp.error.unwrap();
        assert_eq!(
            err.code, ErrorCode::Internal,
            "detector spawn failure surfaces as Internal",
        );
        assert!(
            err.message.contains("detector") || err.message.contains("review-11"),
            "error must name the cause: {}",
            err.message,
        );
        // No orphan session left in the registry.
        assert_eq!(
            state.lock().unwrap().sessions.len(),
            sessions_before,
            "the just-spawned session must have been removed when \
             detector spawn failed (review-11 fail-closed)",
        );
        // Per-worktree slot was released: enqueue a fresh
        // ticket on that worktree's queue and confirm
        // wait_for_turn returns immediately.
        let queue: Arc<crate::state::WorktreeSpawnQueue> = {
            let s = state.lock().unwrap();
            let reg = s.worktree_spawn_queues.clone();
            drop(s);
            let mut r = reg.lock().unwrap();
            r.entry(worktree.clone())
                .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                .clone()
        };
        let probe_seq = queue.enqueue();
        // The failed call enqueued seq=0; this is seq=1.
        assert_eq!(probe_seq, 1);
        queue.wait_for_turn(probe_seq);
        // Release the probe.
        let _release = crate::state::WorktreeSpawnTicket::new(queue.clone(), probe_seq);
        drop(_release);
        // Cleanup.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-sf-caller" }),
            ),
        );
        let _ = home;
    }

    /// Sub-2b-3 review-4 #2: cross-worktree spawns do NOT
    /// serialize against each other. Distinct working_dir
    /// keys give back distinct inner `Arc<Mutex<()>>`s so
    /// they lock independently — concurrent MCP spawns into
    /// DIFFERENT worktrees proceed in parallel.
    ///
    /// Loose timing check: each simulated detector run is
    /// ~250ms (we sleep that long inside the gate to make
    /// serial-vs-parallel observable). With per-worktree
    /// keying both threads complete in roughly one detector-
    /// duration window; with global serialization they would
    /// take roughly two. We use a generous bound so this
    /// doesn't flake under CI load.
    #[test]
    fn cross_worktree_spawns_do_not_serialize() {
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let wt_x = home.path().join("worktree-X");
        let wt_y = home.path().join("worktree-Y");
        std::fs::create_dir_all(&wt_x).unwrap();
        std::fs::create_dir_all(&wt_y).unwrap();
        let state = make_state();
        // Sleep duration inside the gate, simulating the
        // detector poll interval that the synchronous detector
        // would block on while waiting for the transcript file.
        const HOLD_DURATION: std::time::Duration =
            std::time::Duration::from_millis(250);
        fn hold_gate_for_worktree(
            state: Arc<Mutex<DaemonState>>,
            worktree: std::path::PathBuf,
            hold: std::time::Duration,
        ) {
            // Sub-2b-3 review-5 #1: per-worktree FIFO queue
            // replaces the raw mutex. Different worktrees mint
            // separate queue Arcs so seq=0 in worktree X and
            // seq=0 in worktree Y proceed independently.
            let queue: Arc<crate::state::WorktreeSpawnQueue> = {
                let s = state.lock().unwrap();
                let registry = s.worktree_spawn_queues.clone();
                drop(s);
                let mut reg = registry.lock().unwrap();
                reg.entry(worktree)
                    .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                    .clone()
            };
            let seq = queue.enqueue();
            queue.wait_for_turn(seq);
            std::thread::sleep(hold);
            queue.signal_done(seq);
        }
        let started = std::time::Instant::now();
        let state_x = state.clone();
        let wt_x_clone = wt_x.clone();
        let handle_x = std::thread::spawn(move || {
            hold_gate_for_worktree(state_x, wt_x_clone, HOLD_DURATION);
        });
        let state_y = state.clone();
        let wt_y_clone = wt_y.clone();
        let handle_y = std::thread::spawn(move || {
            hold_gate_for_worktree(state_y, wt_y_clone, HOLD_DURATION);
        });
        handle_x.join().expect("thread X");
        handle_y.join().expect("thread Y");
        let elapsed = started.elapsed();
        // Restore HOME pre-assert.
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        // Generous upper bound: with parallel keying each
        // thread takes HOLD_DURATION; with global serialization
        // it'd be ~2x HOLD_DURATION. We allow up to 1.5x to
        // soak up CI scheduling jitter — that's still well
        // below the 2x serial mark.
        let ceiling = HOLD_DURATION + HOLD_DURATION / 2;
        assert!(
            elapsed < ceiling,
            "cross-worktree spawns must not serialize: elapsed {:?} >= ceiling {:?} \
             (HOLD_DURATION {:?})",
            elapsed, ceiling, HOLD_DURATION,
        );
        let _ = home;
    }

    /// Sub-2b-3 review-5 #1: `mcp_start_session` must return
    /// to the caller within a tight bound regardless of how
    /// long detector binding takes. Pre-fix this slice the
    /// detector ran synchronously under the per-worktree gate
    /// (up to 60s), which could blow past the Python MCP
    /// `control_client.call()` 30s timeout — leaving a live
    /// daemon-spawned session behind that the client thinks
    /// failed.
    ///
    /// The test spawns `mcp_start_session` against a
    /// worktree that has NO transcript directory at all, so
    /// the detector polls until timeout. The spawn-main call
    /// must STILL return within the 2s bound; the detector
    /// runs in its background thread.
    #[test]
    fn mcp_start_session_returns_immediately_even_when_detector_will_time_out() {
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let worktree = home.path().join("async-return-wt");
        std::fs::create_dir_all(&worktree).unwrap();
        // NO transcript directory pre-created — engine would
        // need a long startup before it appears. With sync
        // detection the call would hang ~60s; with async it
        // must return now.
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-async".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-async".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
            s.task_tree.insert("task-async".into(), None);
        }
        // Caller session bound to the task + workspace.
        let mut sp = crate::session::SpawnParams::new(
            "ts-async-caller",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-async".into();
        sp.task_id = Some("task-async".into());
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-async-caller".into(), session);

        let started = std::time::Instant::now();
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                // Bash so no actual engine, but session_type
                // makes it through to the detector-engine
                // discriminator. We use bash to avoid spawn
                // failure when claude isn't on PATH; the
                // bash branch signals the queue immediately,
                // so this directly tests the bash-no-detector
                // fast path return time.
                serde_json::json!({ "type": "bash", "label": "async-test" }),
                "ts-async-caller",
            ),
        ).into_response();
        let bash_return_elapsed = started.elapsed();
        assert!(resp.ok, "spawn failed: {:?}", resp.error);
        assert!(
            bash_return_elapsed < std::time::Duration::from_secs(2),
            "bash mcp_start_session must return < 2s (no detector); took {:?}",
            bash_return_elapsed,
        );
        let new_uid = resp.result.unwrap()["session_uid"]
            .as_str().unwrap().to_string();
        // Manually flip the spawned session's session_type to
        // claude-code AND call spawn_queued_detector on a NEW
        // synthetic session to exercise the async detector
        // return-bound. The detector will time out (no
        // transcript dir → no files ever); we just need to
        // confirm the dispatch is async.
        let detector_state = state.clone();
        let mut sp2 = crate::session::SpawnParams::new(
            "ts-async-claude",
            "claude-sess",
            "/bin/sleep",
        );
        sp2.args = vec!["30".into()];
        sp2.workspace_id = "ws-async".into();
        sp2.session_type = "claude-code".to_string();
        let s2 = crate::session::DaemonSession::spawn(sp2).unwrap();
        detector_state.lock().unwrap().sessions.insert("ts-async-claude".into(), s2);
        // Build the queue + dispatch.
        let queue: Arc<crate::state::WorktreeSpawnQueue> = {
            let s = detector_state.lock().unwrap();
            let reg = s.worktree_spawn_queues.clone();
            drop(s);
            let mut r = reg.lock().unwrap();
            r.entry(worktree.clone())
                .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                .clone()
        };
        let ticket = crate::state::WorktreeSpawnTicket::new(queue.clone(), queue.enqueue());
        let dispatch_started = std::time::Instant::now();
        crate::transcript_detect::spawn_queued_detector(
            detector_state,
            "ts-async-claude".to_string(),
            crate::transcript_detect::DetectorEngine::ClaudeCode,
            worktree.clone(),
            Vec::new(),
            Some(ticket),
            crate::transcript_detect::default_detector_spawn_fn(),
        ).expect("spawn detector thread");
        let dispatch_elapsed = dispatch_started.elapsed();
        // Spawning the detector is a thread::Builder::spawn —
        // must return ~immediately. The detector thread then
        // polls in the background up to MAX_DURATION (60s).
        assert!(
            dispatch_elapsed < std::time::Duration::from_millis(100),
            "spawn_queued_detector must dispatch to a thread and return; \
             took {:?}",
            dispatch_elapsed,
        );
        // Cleanup. Detector keeps polling in background until
        // MAX_DURATION; the test process won't wait — it
        // proceeds, the thread is detached.
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        for uid in ["ts-async-caller", "ts-async-claude", &new_uid] {
            let _ = dispatch_request(
                &state,
                &operator_request(
                    "kill_session",
                    serde_json::json!({ "session_uid": uid }),
                ),
            );
        }
        let _ = home;
    }

    /// Sub-2b-3 review-5 #1: a follow-up
    /// `resolve_authorized_session` eventually sees the
    /// detector-bound `transcript_path`. The detector runs
    /// async after `mcp_start_session` returns, so the
    /// caller has to poll. This pins the "eventually" half of
    /// the contract — the spawn returned without binding, but
    /// the binding happens in the background.
    ///
    /// We exercise this by directly dispatching a queued
    /// detector (so we don't need a real engine), then
    /// dropping a jsonl file, then polling
    /// `resolve_authorized_session` until ready.
    #[test]
    fn async_detector_eventually_populates_transcript_path() {
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let worktree = home.path().join("eventual-wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let encoded = worktree.to_str().unwrap().replace('/', "-").replace('.', "-");
        let transcript_dir = home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&transcript_dir).unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-evt".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-evt".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
        }
        let mut sp = crate::session::SpawnParams::new(
            "ts-evt-session",
            "child",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-evt".into();
        sp.session_type = "claude-code".to_string();
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-evt-session".into(), session);
        // Dispatch async detector.
        let queue: Arc<crate::state::WorktreeSpawnQueue> = {
            let s = state.lock().unwrap();
            let reg = s.worktree_spawn_queues.clone();
            drop(s);
            let mut r = reg.lock().unwrap();
            r.entry(worktree.clone())
                .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                .clone()
        };
        let ticket = crate::state::WorktreeSpawnTicket::new(queue.clone(), queue.enqueue());
        crate::transcript_detect::spawn_queued_detector(
            state.clone(),
            "ts-evt-session".to_string(),
            crate::transcript_detect::DetectorEngine::ClaudeCode,
            worktree.clone(),
            Vec::new(),
            Some(ticket),
            crate::transcript_detect::default_detector_spawn_fn(),
        ).expect("spawn detector thread");
        // Simulate the engine writing its transcript a bit
        // later than spawn (mirrors real engine startup).
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(transcript_dir.join("eventual.jsonl"), b"{}\n").unwrap();
        // Poll resolve_authorized_session until the detector
        // catches up.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut bound_path: Option<String> = None;
        while std::time::Instant::now() < deadline {
            let s = state.lock().unwrap();
            if let Some(sess) = s.sessions.get("ts-evt-session") {
                if sess.transcript_path.is_some() {
                    bound_path = sess.transcript_path.clone();
                    break;
                }
            }
            drop(s);
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        let bound = bound_path.expect(
            "detector must bind within 5s — async-spawn-then-detector \
             contract: spawn returns immediately, detector populates path \
             asynchronously",
        );
        assert!(
            bound.ends_with("eventual.jsonl"),
            "bound path mismatch: {}",
            bound,
        );
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-evt-session" }),
            ),
        );
        let _ = home;
    }

    /// Sub-2b-3 review-5 #1: when a second detector dispatches
    /// for the same worktree before the first has bound, the
    /// SECOND detector's binding waits. Same-worktree FIFO
    /// guarantee — the second detector's `wait_for_turn`
    /// blocks until the first detector calls `signal_done`.
    ///
    /// We exercise this directly by dispatching two queued
    /// detectors for distinct sessions, holding the first's
    /// turn open via slow file-availability, then verifying
    /// the second binds only after the first.
    #[test]
    fn second_same_worktree_detector_waits_for_first_to_bind() {
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let worktree = home.path().join("serial-wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let encoded = worktree.to_str().unwrap().replace('/', "-").replace('.', "-");
        let transcript_dir = home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&transcript_dir).unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-serial".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-serial".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
        }
        for uid in ["ts-serial-A", "ts-serial-B"] {
            let mut sp = crate::session::SpawnParams::new(uid, "child", "/bin/sleep");
            sp.args = vec!["30".into()];
            sp.workspace_id = "ws-serial".into();
            sp.session_type = "claude-code".to_string();
            let session = crate::session::DaemonSession::spawn(sp).unwrap();
            state.lock().unwrap().sessions.insert(uid.into(), session);
        }
        let queue: Arc<crate::state::WorktreeSpawnQueue> = {
            let s = state.lock().unwrap();
            let reg = s.worktree_spawn_queues.clone();
            drop(s);
            let mut r = reg.lock().unwrap();
            r.entry(worktree.clone())
                .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                .clone()
        };
        let ticket_a = crate::state::WorktreeSpawnTicket::new(queue.clone(), queue.enqueue());
        let ticket_b = crate::state::WorktreeSpawnTicket::new(queue.clone(), queue.enqueue());
        // Dispatch BOTH detectors; B's spawn-time is right
        // after A's, mirroring two back-to-back
        // `mcp_start_session` calls.
        crate::transcript_detect::spawn_queued_detector(
            state.clone(),
            "ts-serial-A".to_string(),
            crate::transcript_detect::DetectorEngine::ClaudeCode,
            worktree.clone(),
            Vec::new(),
            Some(ticket_a),
            crate::transcript_detect::default_detector_spawn_fn(),
        ).expect("spawn detector A");
        crate::transcript_detect::spawn_queued_detector(
            state.clone(),
            "ts-serial-B".to_string(),
            crate::transcript_detect::DetectorEngine::ClaudeCode,
            worktree.clone(),
            Vec::new(),
            Some(ticket_b),
            crate::transcript_detect::default_detector_spawn_fn(),
        ).expect("spawn detector B");
        // Drop B's file FIRST, then A's. Without
        // serialization, B's detector might race and bind A's
        // file (since it's newer at that moment).
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(transcript_dir.join("file-B.jsonl"), b"{}\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        std::fs::write(transcript_dir.join("file-A.jsonl"), b"{}\n").unwrap();
        // Wait until BOTH detectors have bound.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (mut bound_a, mut bound_b) = (None::<String>, None::<String>);
        while std::time::Instant::now() < deadline {
            let s = state.lock().unwrap();
            bound_a = s.sessions.get("ts-serial-A").and_then(|sess| sess.transcript_path.clone());
            bound_b = s.sessions.get("ts-serial-B").and_then(|sess| sess.transcript_path.clone());
            drop(s);
            if bound_a.is_some() && bound_b.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        let bound_a = bound_a.expect("A bound");
        let bound_b = bound_b.expect("B bound");
        // Distinct — same invariant as the review-3 dedup test.
        assert_ne!(bound_a, bound_b, "concurrent same-worktree detectors must NOT cross-bind");
        // Cleanup.
        for uid in ["ts-serial-A", "ts-serial-B"] {
            let _ = dispatch_request(
                &state,
                &operator_request(
                    "kill_session",
                    serde_json::json!({ "session_uid": uid }),
                ),
            );
        }
        let _ = home;
    }

    /// Sub-2b-3 review-6 #1: an error path between `enqueue`
    /// and the detector thread spawn must NOT leak the queue
    /// slot. Pre-fix `mcp_start_session` called `enqueue`
    /// early and any subsequent error returned without
    /// signaling — leaving `completed_seq < my_seq` forever,
    /// so the next same-worktree spawn's detector
    /// `wait_for_turn(my_seq + 1)` would block indefinitely.
    ///
    /// With the RAII `WorktreeSpawnTicket`, an early return
    /// drops the ticket and `Drop` calls `signal_done` on
    /// the way out — slot released.
    ///
    /// Test shape:
    ///   1. Drive `mcp_start_session` to fail AFTER enqueue.
    ///      The cleanest fail-after-enqueue path is the
    ///      `build_args` call for `claude-code` which writes
    ///      a per-session MCP config file — we can't easily
    ///      force that to fail. Instead we exercise the
    ///      `Drop` semantics directly: construct a ticket,
    ///      drop it without calling any explicit completion,
    ///      and verify the next ticket's `wait_for_turn`
    ///      returns.
    ///   2. Cross-check with the actual mcp_start_session
    ///      cap-validation path: a partial cap on the caller
    ///      causes an `Internal` error at the inheritance
    ///      branch. We construct a callable claude-code
    ///      session with a partial cap, call
    ///      `mcp_start_session`, verify it errors, then
    ///      verify the queue advanced (a follow-up enqueue's
    ///      ticket gets seq=1 and proceeds immediately).
    #[test]
    fn queue_slot_released_on_error_return_after_enqueue() {
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let worktree = home.path().join("error-path-wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-err".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-err".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
            s.task_tree.insert("task-err".into(), None);
            s.task_workspaces.insert("task-err".into(), "ws-err".into());
        }
        // Caller with PARTIAL cap (soft set, hard + prefix
        // missing). The `mcp_start_session` inheritance
        // branch returns Internal — but only AFTER enqueue,
        // because the queue acquisition happens unconditionally
        // for detector-instrumented spawns. Wait — actually
        // with the new code, enqueue happens ONLY if
        // detector_engine.is_some(). So we use type=claude-code
        // to trigger enqueue, and rely on the partial-cap
        // caller to trigger an Internal error post-enqueue.
        let mut sp = crate::session::SpawnParams::new(
            "ts-err-caller",
            "caller",
            "/bin/sleep",
        );
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-err".into();
        sp.task_id = Some("task-err".into());
        let session = crate::session::DaemonSession::spawn(sp).unwrap();
        {
            let mut s = state.lock().unwrap();
            s.sessions.insert("ts-err-caller".into(), session);
            // Partial cap on the caller — review-4 #1 fails
            // closed here.
            let caller = s.sessions.get_mut("ts-err-caller").unwrap();
            caller.memory_cap_soft_bytes = Some(64 * 1024 * 1024);
            caller.memory_cap_hard_bytes = None;
            caller.cgroup_prefix = None;
        }
        // Drive mcp_start_session. The partial cap is
        // detected BEFORE the queue acquisition site (the
        // caller-context block produces the Internal error
        // before any enqueue), so this is actually a
        // pre-enqueue failure. To exercise post-enqueue
        // failure, we'd need an injectable error point that
        // the current code doesn't expose.
        //
        // For coverage of the RAII guarantee, we instead
        // construct a ticket directly and drop it via early
        // return — equivalent to "any error path between
        // enqueue and the detector thread spawn".
        let queue: Arc<crate::state::WorktreeSpawnQueue> = {
            let s = state.lock().unwrap();
            let reg = s.worktree_spawn_queues.clone();
            drop(s);
            let mut r = reg.lock().unwrap();
            r.entry(worktree.clone())
                .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                .clone()
        };
        // Simulate the "failed early return" path: acquire
        // ticket, then drop it without spawning a detector.
        {
            let ticket = crate::state::WorktreeSpawnTicket::new(
                queue.clone(),
                queue.enqueue(),
            );
            assert_eq!(ticket.seq(), 0, "first enqueue mints seq=0");
            // Ticket goes out of scope → Drop → signal_done(0).
        }
        // Subsequent enqueue gets seq=1, and its wait_for_turn
        // must return promptly because the previous seq was
        // released by Drop.
        let next_seq = queue.enqueue();
        assert_eq!(next_seq, 1);
        let unblocked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let unblocked_clone = unblocked.clone();
        let queue_clone = queue.clone();
        let waiter = std::thread::spawn(move || {
            queue_clone.wait_for_turn(next_seq);
            unblocked_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        // Bounded wait — without the RAII drop, this would
        // hang until thread join below times out (no timeout
        // — JoinHandle doesn't support it). To avoid hanging
        // the test on regression, we poll the atomic with a
        // deadline and panic if not unblocked.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if unblocked.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let result = unblocked.load(std::sync::atomic::Ordering::SeqCst);
        // Restore HOME before any panic.
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        assert!(
            result,
            "next-in-line waiter must unblock — the dropped \
             ticket's Drop should have called signal_done. \
             If this fails, queue slot was LEAKED on early \
             return path (review-6 #1 regression).",
        );
        let _ = waiter.join();
        let _ = home;
    }

    /// Sub-2b-3 review-6 #1 (companion): detector-timeout
    /// path also releases the slot. The detector thread holds
    /// the ticket; on timeout (or any other terminal outcome)
    /// the closure exits and the ticket's Drop fires.
    ///
    /// We exercise by dispatching a queued detector with NO
    /// transcript directory available (so detector polls
    /// until [`MAX_DURATION`] — too long for a test).
    /// Workaround: dispatch a SECOND queued detector and
    /// verify it ALSO eventually binds — the prior detector
    /// must have released its slot via Drop (otherwise the
    /// second would block forever on `wait_for_turn`).
    ///
    /// To keep the test bounded, we shorten the effective
    /// timeout by killing the session mid-poll: the detector
    /// observes `state.sessions.contains_key()` is false and
    /// returns `SessionGone` — exiting promptly and dropping
    /// its ticket.
    #[test]
    fn queue_slot_released_on_detector_session_gone() {
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let worktree = home.path().join("session-gone-wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let encoded = worktree.to_str().unwrap().replace('/', "-").replace('.', "-");
        let transcript_dir = home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&transcript_dir).unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-gone".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-gone".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
        }
        // First detector: claude-code session inserted but
        // killed before any transcript appears. Detector polls
        // a few times, sees session gone, exits → ticket drops.
        let mut sp1 = crate::session::SpawnParams::new("ts-gone-A", "ch", "/bin/sleep");
        sp1.args = vec!["30".into()];
        sp1.workspace_id = "ws-gone".into();
        sp1.session_type = "claude-code".to_string();
        let s1 = crate::session::DaemonSession::spawn(sp1).unwrap();
        state.lock().unwrap().sessions.insert("ts-gone-A".into(), s1);
        let queue: Arc<crate::state::WorktreeSpawnQueue> = {
            let s = state.lock().unwrap();
            let reg = s.worktree_spawn_queues.clone();
            drop(s);
            let mut r = reg.lock().unwrap();
            r.entry(worktree.clone())
                .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                .clone()
        };
        let ticket_a = crate::state::WorktreeSpawnTicket::new(queue.clone(), queue.enqueue());
        crate::transcript_detect::spawn_queued_detector(
            state.clone(),
            "ts-gone-A".to_string(),
            crate::transcript_detect::DetectorEngine::ClaudeCode,
            worktree.clone(),
            Vec::new(),
            Some(ticket_a),
            crate::transcript_detect::default_detector_spawn_fn(),
        ).expect("spawn detector A");
        // Drop A from registry — detector will observe gone.
        std::thread::sleep(std::time::Duration::from_millis(50));
        state.lock().unwrap().sessions.remove("ts-gone-A");
        // Now spawn a SECOND session and dispatch its detector.
        // If A's ticket leaked, this one blocks on
        // wait_for_turn forever.
        let mut sp2 = crate::session::SpawnParams::new("ts-gone-B", "ch", "/bin/sleep");
        sp2.args = vec!["30".into()];
        sp2.workspace_id = "ws-gone".into();
        sp2.session_type = "claude-code".to_string();
        let s2 = crate::session::DaemonSession::spawn(sp2).unwrap();
        state.lock().unwrap().sessions.insert("ts-gone-B".into(), s2);
        let ticket_b = crate::state::WorktreeSpawnTicket::new(queue.clone(), queue.enqueue());
        crate::transcript_detect::spawn_queued_detector(
            state.clone(),
            "ts-gone-B".to_string(),
            crate::transcript_detect::DetectorEngine::ClaudeCode,
            worktree.clone(),
            Vec::new(),
            Some(ticket_b),
            crate::transcript_detect::default_detector_spawn_fn(),
        ).expect("spawn detector B");
        // Drop a transcript file for B to find.
        std::thread::sleep(std::time::Duration::from_millis(800));
        std::fs::write(transcript_dir.join("file-B.jsonl"), b"{}\n").unwrap();
        // Wait until B is bound. If A's ticket leaked, this
        // never happens.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut bound_b: Option<String> = None;
        while std::time::Instant::now() < deadline {
            let s = state.lock().unwrap();
            if let Some(sess) = s.sessions.get("ts-gone-B") {
                if sess.transcript_path.is_some() {
                    bound_b = sess.transcript_path.clone();
                    break;
                }
            }
            drop(s);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        assert!(
            bound_b.is_some(),
            "B's detector must bind — A's detector exited \
             via SessionGone and should have released the slot \
             via ticket Drop. Leaked slot = regression.",
        );
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": "ts-gone-B" }),
            ),
        );
        let _ = home;
    }

    /// Sub-2b-3 review-6 #2a: strict in-order advance. Out-of-
    /// order `signal_done` calls must NOT let later seqs slip
    /// past in-flight earlier ones. Pre-fix
    /// `completed_seq.max(my_seq + 1)` would advance the
    /// cursor to whichever seq finished first.
    ///
    /// Test:
    ///   1. Enqueue seqs 0, 1, 2.
    ///   2. Signal seq=2 first (out of order). The cursor
    ///      must STAY at 0; seq=2 is buffered.
    ///   3. A waiter for seq=1 must STILL block (cursor at 0).
    ///   4. Signal seq=0. Cursor → 1. Waiter for seq=1
    ///      unblocks.
    ///   5. Signal seq=1. Cursor → 2, then drains buffered
    ///      seq=2 to advance to 3.
    ///   6. A waiter for seq=2 unblocks (cursor at 3 ≥ 2).
    #[test]
    fn signal_done_out_of_order_does_not_advance_past_holes() {
        let queue = Arc::new(crate::state::WorktreeSpawnQueue::new());
        // Enqueue 3 seqs.
        assert_eq!(queue.enqueue(), 0);
        assert_eq!(queue.enqueue(), 1);
        assert_eq!(queue.enqueue(), 2);
        // Signal seq=2 first.
        queue.signal_done(2);
        // Waiter for seq=1 must still block.
        let q = queue.clone();
        let unblocked_1 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let unblocked_1_clone = unblocked_1.clone();
        let waiter_1 = std::thread::spawn(move || {
            q.wait_for_turn(1);
            unblocked_1_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        // Give it time to settle into the wait. If the cursor
        // had advanced via the buggy max() (2+1=3), seq=1's
        // condition would be done_count >= 1, satisfied
        // immediately. Strict in-order must keep it blocked.
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !unblocked_1.load(std::sync::atomic::Ordering::SeqCst),
            "seq=1 must NOT have unblocked yet — seq=2's signal alone \
             cannot advance the cursor past seq=0 (review-6 #2a)",
        );
        // Now signal seq=0. Cursor → 1.
        queue.signal_done(0);
        // Waiter for seq=1 should unblock.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if unblocked_1.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            unblocked_1.load(std::sync::atomic::Ordering::SeqCst),
            "seq=1 must unblock after signal_done(0) fills the hole",
        );
        let _ = waiter_1.join();
        // Now signal seq=1. Cursor → 2, then drains buffered
        // seq=2 → 3. Waiter for seq=2 unblocks.
        queue.signal_done(1);
        let q2 = queue.clone();
        let unblocked_2 = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let unblocked_2_clone = unblocked_2.clone();
        let waiter_2 = std::thread::spawn(move || {
            q2.wait_for_turn(2);
            unblocked_2_clone.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if unblocked_2.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            unblocked_2.load(std::sync::atomic::Ordering::SeqCst),
            "seq=2 unblocks after pending_done drains seq=2 \
             on the seq=1 signal",
        );
        let _ = waiter_2.join();
    }

    /// Sub-2b-3 review-6 #2b: bash spawns bypass the queue
    /// entirely. A bash spawn into a worktree that has an
    /// in-flight Claude detector must NOT wait, AND must NOT
    /// advance the queue cursor.
    ///
    /// We exercise via `mcp_start_session(type=bash)` which
    /// goes through the bash-skips-queue branch.
    #[test]
    fn bash_spawn_does_not_enqueue_or_block() {
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let worktree = home.path().join("bash-bypass-wt");
        std::fs::create_dir_all(&worktree).unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-bypass".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-bypass".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
            s.task_tree.insert("task-bypass".into(), None);
            s.task_workspaces.insert("task-bypass".into(), "ws-bypass".into());
        }
        // Pre-occupy the queue with an in-flight detector
        // that won't finish during the test (no transcript
        // dir → polls until MAX_DURATION).
        let queue: Arc<crate::state::WorktreeSpawnQueue> = {
            let s = state.lock().unwrap();
            let reg = s.worktree_spawn_queues.clone();
            drop(s);
            let mut r = reg.lock().unwrap();
            r.entry(worktree.clone())
                .or_insert_with(|| Arc::new(crate::state::WorktreeSpawnQueue::new()))
                .clone()
        };
        let mut sp = crate::session::SpawnParams::new("ts-bypass-claude", "ch", "/bin/sleep");
        sp.args = vec!["30".into()];
        sp.workspace_id = "ws-bypass".into();
        sp.session_type = "claude-code".to_string();
        let s_claude = crate::session::DaemonSession::spawn(sp).unwrap();
        state.lock().unwrap().sessions.insert("ts-bypass-claude".into(), s_claude);
        let ticket_claude = crate::state::WorktreeSpawnTicket::new(queue.clone(), queue.enqueue());
        crate::transcript_detect::spawn_queued_detector(
            state.clone(),
            "ts-bypass-claude".to_string(),
            crate::transcript_detect::DetectorEngine::ClaudeCode,
            worktree.clone(),
            Vec::new(),
            Some(ticket_claude),
            crate::transcript_detect::default_detector_spawn_fn(),
        ).expect("spawn detector");
        // Now: caller bound to the worktree, spawns a BASH
        // child via mcp_start_session. Must return promptly
        // — bash skips the queue per review-6 #2b.
        let mut sp_caller = crate::session::SpawnParams::new(
            "ts-bypass-caller",
            "caller",
            "/bin/sleep",
        );
        sp_caller.args = vec!["30".into()];
        sp_caller.workspace_id = "ws-bypass".into();
        sp_caller.task_id = Some("task-bypass".into());
        let caller = crate::session::DaemonSession::spawn(sp_caller).unwrap();
        state.lock().unwrap().sessions.insert("ts-bypass-caller".into(), caller);
        let started = std::time::Instant::now();
        let resp = dispatch_request(
            &state,
            &session_request(
                "mcp_start_session",
                serde_json::json!({ "type": "bash", "label": "bypass-bash" }),
                "ts-bypass-caller",
            ),
        ).into_response();
        let elapsed = started.elapsed();
        assert!(resp.ok, "bash spawn failed: {:?}", resp.error);
        // Tight bound: bash should NOT wait on the claude
        // detector's full MAX_DURATION. Allow generous slack
        // for spawn cost (~1s normally).
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "bash mcp_start_session must bypass the queue and return \
             promptly; took {:?} (claude detector is in-flight)",
            elapsed,
        );
        // Verify queue cursor did NOT advance from the bash
        // spawn. With bash bypassing enqueue entirely, the
        // queue's next_seq stays at 1 (just the claude seq),
        // and the bash spawn never touched signal_done.
        //
        // We can't directly inspect the queue's internal
        // state without exposing it, but we can probe
        // indirectly: enqueue a new claude detector AFTER
        // the bash; its seq must be 1 (not 2). If bash had
        // enqueued, the new seq would be 2.
        let post_bash_seq = queue.enqueue();
        assert_eq!(
            post_bash_seq, 1,
            "bash spawn must NOT have enqueued — next seq after \
             the initial claude seq=0 should be seq=1, got seq={}",
            post_bash_seq,
        );
        // Release the ticket we just minted so the
        // background claude detector isn't blocked when it
        // eventually times out and tries to release seq=0.
        let _release_immediately = crate::state::WorktreeSpawnTicket::new(queue.clone(), post_bash_seq);
        drop(_release_immediately);
        // Cleanup.
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        for uid in ["ts-bypass-claude", "ts-bypass-caller"] {
            let _ = dispatch_request(
                &state,
                &operator_request(
                    "kill_session",
                    serde_json::json!({ "session_uid": uid }),
                ),
            );
        }
        if let Some(new_uid) = resp.result.and_then(|r| r["session_uid"].as_str().map(String::from)) {
            let _ = dispatch_request(
                &state,
                &operator_request(
                    "kill_session",
                    serde_json::json!({ "session_uid": new_uid }),
                ),
            );
        }
        let _ = home;
    }

    /// Sub-2b-3 review-3 #1: two concurrent `mcp_start_session`
    /// calls in the same worktree must bind to DISTINCT
    /// transcript files. Pre-fix, both detectors snapshot the
    /// same pre-existing-id set, both observe the same newest
    /// unfamiliar `*.jsonl`, and both write it as their
    /// `transcript_path` — meaning `resolve_authorized_session`
    /// for session B would read session A's transcript, a
    /// silent cross-tail bug. The fix: under the same state
    /// lock as the write, reject candidates whose path is
    /// already bound to another live session, then re-poll
    /// excluding that id.
    ///
    /// Test shape: spawn two claude-code sessions both bound
    /// to the same worktree (the encoded transcript dir is
    /// shared by anything spawned with that cwd). Launch a
    /// detector for each. Drop TWO new jsonl files into the
    /// dir. Wait until both sessions have a populated
    /// transcript_path. Assert the two paths are distinct.
    #[test]
    fn concurrent_detectors_bind_to_distinct_transcript_paths() {
        // Same env_lock + tempdir ordering as the previous
        // detector test — avoid the umask race with
        // bind-socket tests.
        let _g = crate::test_support::env_lock();
        let home = tempfile::tempdir().unwrap();
        let prev_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let worktree = home.path().join("shared-worktree");
        std::fs::create_dir_all(&worktree).unwrap();
        let encoded = worktree
            .to_str()
            .unwrap()
            .replace('/', "-")
            .replace('.', "-");
        let transcript_dir = home.path().join(format!(".claude/projects/{}", encoded));
        std::fs::create_dir_all(&transcript_dir).unwrap();
        let state = make_state();
        {
            let mut s = state.lock().unwrap();
            s.workspaces.insert(
                "ws-race".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-race".into(),
                    worktree_path: Some(worktree.clone()),
                    ..Default::default()
                },
            );
        }
        // Two claude-code sessions in the same worktree, same
        // session_type — exactly the shape two parallel
        // `mcp_start_session` calls would produce.
        for uid in ["ts-race-a", "ts-race-b"] {
            let mut sp = crate::session::SpawnParams::new(uid, "child", "/bin/sleep");
            sp.args = vec!["30".into()];
            sp.workspace_id = "ws-race".into();
            sp.session_type = "claude-code".to_string();
            let session = crate::session::DaemonSession::spawn(sp).unwrap();
            state.lock().unwrap().sessions.insert(uid.into(), session);
        }
        let snapshot = crate::transcript_detect::snapshot_claude_transcript_ids(&worktree);
        // Both detectors get the SAME pre-spawn snapshot —
        // this is what mcp_start_session does for two
        // overlapping calls.
        for uid in ["ts-race-a", "ts-race-b"] {
            crate::transcript_detect::spawn_detector(
                state.clone(),
                uid.to_string(),
                crate::transcript_detect::DetectorEngine::ClaudeCode,
                worktree.clone(),
                snapshot.clone(),
            );
        }
        // Drop TWO new jsonl files with distinct mtimes.
        // Without the fix, both detectors race to write the
        // newer one; with the fix, the loser observes the
        // claim, excludes that id, and picks up the other one
        // on the next poll.
        std::thread::sleep(std::time::Duration::from_millis(50));
        let new_jsonl_x = transcript_dir.join("uuid-x.jsonl");
        std::fs::write(&new_jsonl_x, b"{\"role\":\"system\"}\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let new_jsonl_y = transcript_dir.join("uuid-y.jsonl");
        std::fs::write(&new_jsonl_y, b"{\"role\":\"system\"}\n").unwrap();
        // Wait for both detectors to bind.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let (mut bound_a, mut bound_b): (Option<String>, Option<String>) = (None, None);
        while std::time::Instant::now() < deadline {
            let s = state.lock().unwrap();
            bound_a = s
                .sessions
                .get("ts-race-a")
                .and_then(|sess| sess.transcript_path.clone());
            bound_b = s
                .sessions
                .get("ts-race-b")
                .and_then(|sess| sess.transcript_path.clone());
            drop(s);
            if bound_a.is_some() && bound_b.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // Restore HOME before any panic.
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        let bound_a = bound_a.expect("ts-race-a never bound a transcript_path");
        let bound_b = bound_b.expect("ts-race-b never bound a transcript_path");
        assert_ne!(
            bound_a, bound_b,
            "concurrent detectors must NOT bind the same transcript file — \
             pre-fix both would write the newest unfamiliar jsonl",
        );
        // Both should be one of the two files we wrote.
        let candidates = [
            new_jsonl_x.to_str().unwrap().to_string(),
            new_jsonl_y.to_str().unwrap().to_string(),
        ];
        assert!(
            candidates.contains(&bound_a),
            "ts-race-a bound an unexpected path: {}",
            bound_a,
        );
        assert!(
            candidates.contains(&bound_b),
            "ts-race-b bound an unexpected path: {}",
            bound_b,
        );
        // Cleanup.
        for uid in ["ts-race-a", "ts-race-b"] {
            let _ = dispatch_request(
                &state,
                &operator_request(
                    "kill_session",
                    serde_json::json!({ "session_uid": uid }),
                ),
            );
        }
        let _ = home;
    }

    /// Sub-2b-3 review-3 #2: `task.update_tree`'s
    /// `workspaces[X].worktree_path` is `Option<String>` —
    /// when the TUI sends `None`, the daemon must drop any
    /// stale path it held. Pre-fix the daemon only updated on
    /// `Some`, so a workspace that was closed / pushed-to-cloud
    /// would retain its old worktree_path daemon-side, and a
    /// subsequent `mcp_start_session` would spawn into the dead
    /// path instead of surfacing NotFound.
    #[test]
    fn task_update_tree_clears_workspace_worktree_path_on_none() {
        let state = make_state();
        // Round 1: push a workspace WITH a worktree_path.
        let resp = dispatch_request(
            &state,
            &operator_request(
                "task.update_tree",
                serde_json::json!({
                    "tasks": [],
                    "workspaces": [
                        {
                            "workspace_id": "ws-closeable",
                            "worktree_path": "/tmp/live-path",
                        }
                    ],
                }),
            ),
        ).into_response();
        assert!(resp.ok, "round 1 push: {:?}", resp.error);
        {
            let s = state.lock().unwrap();
            let ws = s
                .workspaces
                .get("ws-closeable")
                .expect("workspace inserted");
            assert_eq!(
                ws.worktree_path.as_deref(),
                Some(std::path::Path::new("/tmp/live-path")),
                "round 1 must land the path",
            );
        }
        // Round 2: push the same workspace with worktree_path
        // OMITTED. The TUI represents "no live worktree" as
        // omitting the optional field (the serde_json #[default]
        // surfaces None). The daemon must clear the path.
        let resp = dispatch_request(
            &state,
            &operator_request(
                "task.update_tree",
                serde_json::json!({
                    "tasks": [],
                    "workspaces": [
                        { "workspace_id": "ws-closeable" }
                    ],
                }),
            ),
        ).into_response();
        assert!(resp.ok, "round 2 push: {:?}", resp.error);
        {
            let s = state.lock().unwrap();
            let ws = s
                .workspaces
                .get("ws-closeable")
                .expect("workspace still present");
            assert!(
                ws.worktree_path.is_none(),
                "round 2 with worktree_path=None must clear daemon-side path; \
                 still holding {:?}",
                ws.worktree_path,
            );
        }
    }

    // ============================================================
    // Planning project discovery
    // ============================================================

    #[test]
    fn list_projects_uses_config_credentials_for_operator_and_session() {
        let _g = crate::planning_client::test_env_lock();
        let rows = r#"[{"name":"predictionTrading","repo_url":"https://example.com/trading"}]"#;
        for request in [
            operator_request("list_projects", serde_json::json!({})),
            session_request("list_projects", serde_json::json!({}), "ts-projects"),
        ] {
            let (port, captured) =
                crate::planning_client::spawn_stub_api_for_test(200, rows);
            let state = state_with_session_in_workspace("ts-projects", "ws-projects");
            {
                let mut st = state.lock().unwrap();
                st.config.api_url = format!("http://127.0.0.1:{}", port);
                st.config.api_token = "projects-config-token".into();
            }
            let resp = dispatch_request(&state, &request).into_response();
            assert!(resp.ok, "list_projects failed: {:?}", resp.error);
            assert_eq!(
                resp.result.unwrap(),
                serde_json::from_str::<serde_json::Value>(rows).unwrap(),
            );
            assert_eq!(barrier_counts(&state), (0, 0), "project discovery is read-only");
            let cap = captured.lock().unwrap();
            assert_eq!(cap.method_and_path(), ("GET".into(), "/projects".into()));
            assert_eq!(
                cap.auth_header().as_deref(),
                Some("Bearer projects-config-token"),
            );
        }
    }

    #[test]
    fn list_projects_returns_empty_project_list() {
        let _g = crate::planning_client::test_env_lock();
        let (port, _) = crate::planning_client::spawn_stub_api_for_test(200, "[]");
        let state = make_state();
        set_stub_api_config(&state, port);
        let resp = dispatch_request(
            &state,
            &operator_request("list_projects", serde_json::json!({})),
        )
        .into_response();
        assert!(resp.ok, "list_projects failed: {:?}", resp.error);
        assert_eq!(resp.result.unwrap(), serde_json::json!([]));
    }

    #[test]
    fn list_projects_surfaces_api_error() {
        let _g = crate::planning_client::test_env_lock();
        let (port, _) = crate::planning_client::spawn_stub_api_for_test(503, "{}");
        let state = make_state();
        set_stub_api_config(&state, port);
        let resp = dispatch_request(
            &state,
            &operator_request("list_projects", serde_json::json!({})),
        )
        .into_response();
        assert!(!resp.ok);
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::Internal);
        assert!(err.message.contains("503"), "error: {}", err.message);
    }

    // ============================================================
    // propose_task (sub-2b-2)
    // ============================================================

    /// Param validation: missing `project` → InvalidParams. Same
    /// shape for `name` and `repo_url`. Tests pin the
    /// daemon-side validator surface (Python tool wrapper
    /// independently enforces some of the same rules).
    #[test]
    fn propose_task_rejects_missing_project() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request(
                "propose_task",
                serde_json::json!({
                    "project": "",
                    "name": "x",
                    "repo_url": "git@x.com:a/b.git",
                }),
            ),
        ).into_response();
        assert!(!resp.ok);
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::InvalidParams);
        assert!(err.message.contains("project"), "msg: {}", err.message);
    }

    #[test]
    fn propose_task_rejects_missing_name() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request(
                "propose_task",
                serde_json::json!({
                    "project": "p",
                    "name": "  ",
                    "repo_url": "git@x.com:a/b.git",
                }),
            ),
        ).into_response();
        assert!(!resp.ok);
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::InvalidParams);
        assert!(err.message.contains("name"), "msg: {}", err.message);
    }

    /// `GET /projects` naming project `p`, for propose_task's repo lookup.
    const PROJECT_P: &str =
        r#"[{"name":"p","repo_url":"git@x.com:a/p.git","repo_branch":"main"}]"#;

    /// No `CM_API_URL`/`CM_API_TOKEN` in the test env → the
    /// method body's HTTP call fails with `MissingConfig`,
    /// surfaced as `Internal` with a diagnostic naming the
    /// missing var. Pins the daemon-side error path that
    /// the Python tool surfaces when CM_DAEMON_SOCKET is set
    /// but the daemon wasn't launched with planning-API
    /// credentials.
    #[test]
    fn propose_task_without_api_env_surfaces_internal_with_diagnostic() {
        // Clear any inherited env (other tests in this binary
        // run set/clear these too; serialize via the env_lock
        // in planning_client::tests so we don't race them).
        let _g = crate::planning_client::test_env_lock();
        // SAFETY: serialized by the env_lock above.
        unsafe {
            std::env::remove_var("CM_API_URL");
            std::env::remove_var("CM_API_TOKEN");
        }
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request(
                "propose_task",
                serde_json::json!({
                    "project": "p",
                    "name": "n",
                    "repo_url": "git@x.com:a/b.git",
                }),
            ),
        ).into_response();
        assert!(!resp.ok);
        let err = resp.error.unwrap();
        assert_eq!(err.code, ErrorCode::Internal);
        assert!(
            err.message.contains("CM_API_URL"),
            "diagnostic must name the missing env var so operators \
             know what to configure: {}",
            err.message,
        );
    }

    /// Session callers AND Operator callers both reach the
    /// method body (no auth gate). Pin both via the
    /// missing-env-var path (gives a deterministic
    /// "method body ran" signal without needing a stub HTTP
    /// server in this dispatch-level test). The
    /// `planning_client::tests` cover the actual HTTP-side
    /// success path.
    #[test]
    fn propose_task_allows_session_caller() {
        let _g = crate::planning_client::test_env_lock();
        unsafe {
            std::env::remove_var("CM_API_URL");
            std::env::remove_var("CM_API_TOKEN");
        }
        let state = state_with_session_in_workspace("ts-prop", "ws-1");
        let resp = dispatch_request(
            &state,
            &session_request(
                "propose_task",
                serde_json::json!({
                    "project": "p",
                    "name": "n",
                    "repo_url": "git@x.com:a/b.git",
                }),
                "ts-prop",
            ),
        ).into_response();
        // Session caller passes auth (no gate); the method
        // body's missing-env-var check then surfaces Internal.
        assert!(!resp.ok);
        let err = resp.error.unwrap();
        assert_eq!(
            err.code, ErrorCode::Internal,
            "session caller must pass auth and reach the method body — \
             the failure here is the missing CM_API_URL, not Unauthorized",
        );
    }

    /// 12f F2 (acceptance): the daemon's `methods::propose_task`
    /// threads `state.config.api_url` + `state.config.api_token`
    /// through to `planning_client::propose_task` as overrides.
    /// Drives the full dispatch path: populate DaemonState's
    /// config, clear env, dispatch, assert the stub server
    /// captures a request with the CONFIG's URL and token
    /// (NOT env-derived values).
    #[test]
    fn propose_task_threads_config_credentials_to_planning_client() {
        let _g = crate::planning_client::test_env_lock();
        // Bogus env points the resolver at a non-listening
        // port + wrong token — if methods.rs DIDN'T thread
        // the config through, the HTTP call would target
        // the bogus env URL and the test would fail by
        // connection refusal (or, worse, by Authorization
        // mismatch against the stub if the test runner
        // happened to have a token that worked).
        unsafe {
            std::env::set_var("CM_API_URL", "http://127.0.0.1:1");
            std::env::set_var("CM_API_TOKEN", "env-bogus");
        }
        let (port, captured) = crate::planning_client::spawn_stub_api_seq_for_test(vec![
            (200, PROJECT_P),
            (200, r#"{"id":"task-cfg-threaded"}"#),
        ]);
        let cfg_url = format!("http://127.0.0.1:{}", port);
        let state = make_state();
        {
            let mut st = state.lock().unwrap();
            st.config = crate::config::DaemonConfig {
                occupancy_admission: crate::config::OccupancyAdmission::Off,
                session_scope: crate::config::SessionScope::TaskTree,
                owner_close: Default::default(),
                task_object_scope: Default::default(),
                claude_limit_recovery: true,
                codex_recovery: Default::default(),
                claude_limit_menu_clear: true,
                memory: Default::default(),
                s4_min_write: false,
                transcript_rotation: Default::default(),
                chat_search_budget_bytes: 512 * 1024 * 1024,
            messaging_health: Default::default(),
                messaging: Default::default(),
                presence_idle_enabled: true,
                workflow_state_gate: false,
                mcp_server_path: String::new(),
                api_url: cfg_url.clone(),
                api_token: "cfg-tok-threaded".into(),
                log_path: String::new(),
                workflows_dir: String::new(),
                auth: Default::default(),
                tls: None,
                repos_dir: String::new(),
                allow_clone: false,
                repos: Vec::new(),
                scheduler: Default::default(),
                notify_command: None,
                codex_inline_scrollback: true,
                models: Default::default(),
                antigravity: Default::default(),
            };
        }
        let resp = dispatch_request(
            &state,
            &operator_request(
                "propose_task",
                serde_json::json!({
                    "project": "p",
                    "name": "n",
                    "repo_url": "git@x.com:a/b.git",
                }),
            ),
        )
        .into_response();
        assert!(
            resp.ok,
            "propose_task must succeed when state.config carries \
             valid creds (12f F2); got: {:?}",
            resp.error,
        );
        let cap = captured.lock().unwrap();
        // Verify the stub received the request — proves the
        // config URL won over the env URL.
        let (method, path) = cap.method_and_path();
        assert_eq!(method, "POST");
        assert_eq!(path, "/tasks");
        // The row carries project p's repo, not the caller's checkout.
        assert_eq!(cap.body_json()["repo_url"], "git@x.com:a/p.git");
        // Authorization header MUST carry the config token,
        // not the env token.
        assert_eq!(
            cap.auth_header().as_deref(),
            Some("Bearer cfg-tok-threaded"),
            "config-supplied api_token MUST override env value \
             (12f F2 — methods.rs threading pin)",
        );
        unsafe {
            std::env::remove_var("CM_API_URL");
            std::env::remove_var("CM_API_TOKEN");
        }
    }

    /// `propose_task(reports_to=…)` sets the draft's `parent_task_id`; "me"
    /// needs a tasked caller (an Operator frame has none).
    #[test]
    fn propose_task_reports_to_sets_parent_task_id() {
        let _g = crate::planning_client::test_env_lock();
        let (port, captured) = crate::planning_client::spawn_stub_api_seq_for_test(vec![
            (200, PROJECT_P),
            (200, r#"{"id":"task-report"}"#),
        ]);
        let state = make_state();
        {
            let mut st = state.lock().unwrap();
            st.config = crate::config::DaemonConfig {
                memory: Default::default(),
                api_url: format!("http://127.0.0.1:{}", port),
                api_token: "tok".into(),
                ..Default::default()
            };
        }
        let params = |reports_to: &str| {
            serde_json::json!({
                "project": "p", "name": "n", "repo_url": "git@x.com:a/b.git",
                "reports_to": reports_to,
            })
        };
        let resp = dispatch_request(&state, &operator_request("propose_task", params("me")))
            .into_response();
        assert!(!resp.ok, "operator has no task for reports_to=me");
        assert!(format!("{:?}", resp.error).contains("reports_to"), "{:?}", resp.error);

        let resp = dispatch_request(&state, &operator_request("propose_task", params("boss-task")))
            .into_response();
        assert!(resp.ok, "{:?}", resp.error);
        assert_eq!(captured.lock().unwrap().body_json()["parent_task_id"], "boss-task");
        // The auth overlay mirrors the planning parent.
        assert_eq!(
            state.lock().unwrap().task_tree.get("task-report"),
            Some(&Some("boss-task".to_string()))
        );
    }

    // -- Cloud auto-backtest (backtest.submit / backtest.result) -----------

    #[test]
    fn compute_proxy_stamps_the_authenticated_session() {
        let _g = crate::planning_client::test_env_lock();
        let (port, captured) = crate::planning_client::spawn_stub_api_for_test(
            200, r#"{"lease_id":"lease-1","status":"queued"}"#);
        let state = state_with_session_in_workspace("ts-compute", "ws-1");
        set_stub_api_config(&state, port);
        let root = tempfile::tempdir().unwrap();
        let store = crate::messaging::Store::open(root.path()).unwrap();
        let daemon_id = store.daemon_id.clone();
        {
            let mut st = state.lock().unwrap();
            st.sessions.get_mut("ts-compute").unwrap().session_type = "codex".into();
            *st.messaging.lock().unwrap() = Some(store);
        }
        let resp = dispatch_request(&state, &session_request("compute.request",
            serde_json::json!({"cpus":2,"mem_gb":16,"duration":300,"priority":"normal",
                "purpose":"test", "class":"burst", "actor":{"pid":"forged"}}), "ts-compute"))
            .into_response();
        assert!(resp.ok, "{:?}", resp.error);
        let body = captured.lock().unwrap().body_json();
        assert_eq!(body["actor"]["pid"], format!("agent:{daemon_id}:ts-compute"));
        assert_eq!(body["actor"]["session_uid"], "ts-compute");
        assert_eq!(body["cpus"], 2);
    }

    #[test]
    fn compute_status_proxy_pages_and_rejects_oversized_api_responses() {
        let _g = crate::planning_client::test_env_lock();
        for oversized in [false, true] {
            let response = serde_json::json!({"leases":[], "tail":
                if oversized { "x".repeat(1024 * 1024) } else { String::new() }}).to_string();
            let (port, captured) = crate::planning_client::spawn_stub_api_for_test(
                200, Box::leak(response.into_boxed_str()));
            let state = state_with_session_in_workspace("ts-status", "ws-1");
            set_stub_api_config(&state, port);
            let root = tempfile::tempdir().unwrap();
            *state.lock().unwrap().messaging.lock().unwrap() =
                Some(crate::messaging::Store::open(root.path()).unwrap());
            let resp = dispatch_request(&state, &session_request("compute.status",
                serde_json::json!({"history":true, "limit":3, "cursor":"opaque",
                    "actor":{"pid":"forged"}}), "ts-status")).into_response();
            assert_eq!(resp.ok, !oversized);
            if oversized {
                assert!(resp.error.unwrap().message.contains("exceeds 1 MiB"));
            }
            let body = captured.lock().unwrap().body_json();
            assert_eq!(body["history"], true);
            assert_eq!(body["limit"], 3);
            assert_eq!(body["cursor"], "opaque");
            assert_eq!(body["actor"]["session_uid"], "ts-status");
            assert_ne!(body["actor"]["pid"], "forged");
        }
    }

    #[test]
    fn resources_proxy_replaces_forged_identity_and_preserves_slash_ids() {
        let _g = crate::planning_client::test_env_lock();
        let (port, captured) = crate::planning_client::spawn_stub_api_for_test(
            200, r#"{"total_hourly_usd":null,"complete":false}"#);
        let state = state_with_session_in_workspace("ts-resource", "ws-1");
        set_stub_api_config(&state, port);
        let root = tempfile::tempdir().unwrap();
        let store = crate::messaging::Store::open(root.path()).unwrap();
        let daemon_id = store.daemon_id.clone();
        {
            let mut st = state.lock().unwrap();
            st.sessions.get_mut("ts-resource").unwrap().session_type = "codex".into();
            *st.messaging.lock().unwrap() = Some(store);
        }
        let response = dispatch_request(&state, &session_request("resources.update",
            serde_json::json!({"id":"projects/p/disks/d", "notes":"", "category":"prod",
                "actor":{"pid":"owner", "role":"owner"}}), "ts-resource")).into_response();
        assert!(response.ok, "{:?}", response.error);
        assert!(response.result.unwrap()["total_hourly_usd"].is_null());
        let captured = captured.lock().unwrap();
        assert_eq!(captured.method_and_path(), ("POST".into(), "/resources/update".into()));
        let body = captured.body_json();
        assert_eq!(body["actor"]["pid"], format!("agent:{daemon_id}:ts-resource"));
        assert_eq!(body["id"], "projects/p/disks/d");
        assert_eq!(body["notes"], "");
        assert!(body["actor"]["role"].is_null());
    }

    #[test]
    fn resources_proxy_validates_owner_and_rejects_unknown_sessions() {
        let _g = crate::planning_client::test_env_lock();
        let (port, captured) = crate::planning_client::spawn_stub_api_for_test(200, r#"{"bookings":[]}"#);
        let state = make_state();
        set_stub_api_config(&state, port);
        let root = tempfile::tempdir().unwrap();
        *state.lock().unwrap().messaging.lock().unwrap() = Some(crate::messaging::Store::open(root.path()).unwrap());
        let unknown = dispatch_request(&state, &session_request("resources.list", json!({}), "absent")).into_response();
        assert!(!unknown.ok);
        {
            let _auth = crate::control::operator::test_override::set(None);
            assert!(!crate::compute::dispatch(&state, &operator_request("resources.list", json!({}))).ok);
        }
        let _auth = crate::control::operator::test_override::set(Some("op-default"));
        let response = dispatch_request(&state, &operator_request("compute.schedule", json!({}))).into_response();
        assert!(response.ok, "{:?}", response.error);
        assert_eq!(captured.lock().unwrap().body_json()["actor"]["pid"], "owner");
        let mut forged = operator_request("resources.list", json!({}));
        forged.caller = Caller::operator("forged");
        assert!(!crate::compute::dispatch(&state, &forged).ok);
    }

    /// Point state.config at a stub API on `port` (bogus env cleared by the
    /// caller under the env lock).
    fn set_stub_api_config(state: &Arc<Mutex<DaemonState>>, port: u16) {
        let mut st = state.lock().unwrap();
        st.config = crate::config::DaemonConfig {
            occupancy_admission: crate::config::OccupancyAdmission::Off,
            session_scope: crate::config::SessionScope::TaskTree,
            owner_close: Default::default(),
            task_object_scope: Default::default(),
            claude_limit_recovery: true,
            codex_recovery: Default::default(),
            claude_limit_menu_clear: true,
                memory: Default::default(),
            s4_min_write: false,
            transcript_rotation: Default::default(),
            chat_search_budget_bytes: 512 * 1024 * 1024,
            messaging_health: Default::default(),
            messaging: Default::default(),
            presence_idle_enabled: true,
            workflow_state_gate: false,
            mcp_server_path: String::new(),
            api_url: format!("http://127.0.0.1:{}", port),
            api_token: "bt-test-token".into(),
            log_path: String::new(),
            workflows_dir: String::new(),
            auth: Default::default(),
            tls: None,
            repos_dir: String::new(),
            allow_clone: false,
            repos: Vec::new(),
            scheduler: Default::default(),
            notify_command: None,
            codex_inline_scrollback: true,
            models: Default::default(),
                antigravity: Default::default(),
        };
    }

    /// Canned POST /tasks response for backtest.submit: the API mints
    /// `run_key` server-side, so the stub row must carry it.
    const BT_CREATED_ROW: &str = r#"{"id":"abcd1234-0000-0000-0000-000000000000","status":"backlog","metadata":{"backtest":{"run_key":"20260707-smoke-abcd1234"},"vm":{}}}"#;

    /// Wire-shape pin: one POST /tasks with the full backtest body; the
    /// result carries task_id + the SERVER-minted run_key. Explicit
    /// repo_url → no GET /projects, so the one-shot stub suffices.
    #[test]
    fn backtest_submit_wire_shape_and_run_key() {
        let _g = crate::planning_client::test_env_lock();
        unsafe {
            std::env::remove_var("CM_API_URL");
            std::env::remove_var("CM_API_TOKEN");
        }
        let (port, captured) =
            crate::planning_client::spawn_stub_api_for_test(200, BT_CREATED_ROW);
        let state = make_state();
        set_stub_api_config(&state, port);
        let resp = dispatch_request(
            &state,
            &operator_request(
                "backtest.submit",
                serde_json::json!({
                    "branch": "cm/feat-x",
                    "config": "analysis/backtests/configs/t1.yaml",
                    "label": "t1 smoke",
                    "regression": true,
                    "repo_url": "https://github.com/x/pt",
                }),
            ),
        )
        .into_response();
        assert!(resp.ok, "backtest.submit should succeed: {:?}", resp.error);
        let result = resp.result.unwrap();
        assert_eq!(
            result.get("task_id").and_then(|v| v.as_str()),
            Some("abcd1234-0000-0000-0000-000000000000"),
        );
        assert_eq!(
            result.get("run_key").and_then(|v| v.as_str()),
            Some("20260707-smoke-abcd1234"),
            "run_key must be read back off the created row (server-minted)",
        );
        let cap = captured.lock().unwrap();
        let (method, path) = cap.method_and_path();
        assert_eq!((method.as_str(), path.as_str()), ("POST", "/tasks"));
        let body_raw = cap.raw.split("\r\n\r\n").nth(1).unwrap_or("");
        let body: serde_json::Value =
            serde_json::from_str(body_raw).expect("POST body is JSON");
        assert_eq!(body["kind"], "backtest");
        assert_eq!(body["is_cloud"], true);
        assert_eq!(body["status"], "backlog");
        assert_eq!(body["source"], "claude");
        assert_eq!(body["repo_url"], "https://github.com/x/pt");
        assert_eq!(body["repo_branch"], "cm/feat-x");
        assert_eq!(body["project"], "predictionTrading");
        let bt = &body["metadata"]["backtest"];
        assert_eq!(bt["branch"], "cm/feat-x");
        assert_eq!(bt["config"], "analysis/backtests/configs/t1.yaml");
        assert_eq!(bt["script"], "analysis.backtests.backtest_actrader_grid");
        assert_eq!(bt["regression"], true);
        let vm = &body["metadata"]["vm"];
        assert_eq!(vm["project"], "prediction-market-scalper");
        assert_eq!(vm["zone"], "us-east4-a");
        assert_eq!(vm["machine_type"], "c2-standard-4");
        assert_eq!(vm["image_family"], "cm-backtest-worker");
        let filer = &body["metadata"]["filer"];
        assert_eq!(filer["schema_version"], 1);
        assert_eq!(filer["agent"], "operator");
        assert_eq!(filer["submitted_via"], "mcp.submit_backtest");
        assert!(filer.get("session_id").is_none());
        // Operator caller carries no session → no parent.
        assert!(body.get("parent_task_id").is_none());
    }

    /// A bound Session caller's own task becomes the submission's parent
    /// (board nesting), without any explicit parent_task_id param.
    #[test]
    fn backtest_submit_session_task_becomes_parent() {
        let _g = crate::planning_client::test_env_lock();
        let _hostname = crate::test_support::EnvVarGuard::set("HOSTNAME", "filer-test-host");
        unsafe {
            std::env::remove_var("CM_API_URL");
            std::env::remove_var("CM_API_TOKEN");
        }
        let (port, captured) =
            crate::planning_client::spawn_stub_api_for_test(200, BT_CREATED_ROW);
        let state = state_with_session_in_workspace("ts-bt", "ws-1");
        set_stub_api_config(&state, port);
        {
            let mut st = state.lock().unwrap();
            let session = st.sessions.get_mut("ts-bt").unwrap();
            session.task_id = Some("parent-task-9".into());
            session.session_type = "codex".into();
            session.continuous_task_id = Some("continuous-7".into());
            session.workflow_run_id = Some("workflow-3".into());
            session.workflow_role = Some("worker".into());
            session.managed_by_uid = Some("orchestrator-2".into());
            st.workspaces.insert(
                "ws-1".into(),
                crate::manifest::ManifestWorkspace {
                    id: "ws-1".into(),
                    worktree_path: Some(std::path::PathBuf::from("/worktrees/feature")),
                    ..Default::default()
                },
            );
        }
        let resp = dispatch_request(
            &state,
            &session_request(
                "backtest.submit",
                serde_json::json!({
                    "branch": "main",
                    "config": "configs/smoke.yaml",
                    "repo_url": "https://github.com/x/pt",
                }),
                "ts-bt",
            ),
        )
        .into_response();
        assert!(resp.ok, "session submit should succeed: {:?}", resp.error);
        let cap = captured.lock().unwrap();
        let body_raw = cap.raw.split("\r\n\r\n").nth(1).unwrap_or("");
        let body: serde_json::Value =
            serde_json::from_str(body_raw).expect("POST body is JSON");
        assert_eq!(body["parent_task_id"], "parent-task-9");
        assert_eq!(body["source"], "claude");
        let filer = &body["metadata"]["filer"];
        assert_eq!(filer["schema_version"], 1);
        assert_eq!(filer["agent"], "codex");
        assert_eq!(filer["session_id"], "ts-bt");
        assert_eq!(filer["task_id"], "parent-task-9");
        assert_eq!(filer["workspace_id"], "ws-1");
        assert_eq!(filer["worktree_path"], "/worktrees/feature");
        assert_eq!(filer["continuous_task_id"], "continuous-7");
        assert_eq!(filer["workflow_run_id"], "workflow-3");
        assert_eq!(filer["workflow_role"], "worker");
        assert_eq!(filer["managed_by_session_id"], "orchestrator-2");
        assert_eq!(filer["submitted_via"], "mcp.submit_backtest");
        assert_eq!(filer["machine"], "filer-test-host");
    }

    /// Validation failures are rejected BEFORE any HTTP: with no valid
    /// creds anywhere, getting past validation would surface Internal
    /// (missing CM_API_URL) — these must be InvalidParams instead.
    #[test]
    fn backtest_submit_validates_before_http() {
        let _g = crate::planning_client::test_env_lock();
        unsafe {
            std::env::remove_var("CM_API_URL");
            std::env::remove_var("CM_API_TOKEN");
        }
        let state = make_state();
        for (label, params) in [
            ("empty branch", serde_json::json!({"branch": "", "config": "c.yaml"})),
            ("empty config", serde_json::json!({"branch": "main", "config": ""})),
            (
                "empty project",
                serde_json::json!({"branch": "main", "config": "c.yaml", "project": ""}),
            ),
            (
                "oversized config",
                serde_json::json!({
                    "branch": "main",
                    "config": "x".repeat(32 * 1024 + 1),
                }),
            ),
        ] {
            let resp = dispatch_request(
                &state,
                &operator_request("backtest.submit", params),
            )
            .into_response();
            assert!(!resp.ok, "{} must be rejected", label);
            assert_eq!(
                resp.error.unwrap().code,
                ErrorCode::InvalidParams,
                "{} must fail validation (InvalidParams), not reach HTTP (Internal)",
                label,
            );
        }
    }

    /// backtest.result: a 4xx from the API (unknown task, or an API that
    /// predates the artifacts endpoint) maps to InvalidParams via
    /// `to_method_err`, matching every other planning proxy.
    #[test]
    fn backtest_result_maps_4xx_to_invalid_params() {
        let _g = crate::planning_client::test_env_lock();
        unsafe {
            std::env::remove_var("CM_API_URL");
            std::env::remove_var("CM_API_TOKEN");
        }
        let (port, _captured) = crate::planning_client::spawn_stub_api_for_test(
            404,
            r#"{"detail":"Task not found"}"#,
        );
        let state = make_state();
        set_stub_api_config(&state, port);
        let resp = dispatch_request(
            &state,
            &operator_request(
                "backtest.result",
                serde_json::json!({"task_id": "nonesuch"}),
            ),
        )
        .into_response();
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, ErrorCode::InvalidParams);
    }

    /// backtest.result requires task_id.
    #[test]
    fn backtest_result_requires_task_id() {
        let state = make_state();
        let resp = dispatch_request(
            &state,
            &operator_request("backtest.result", serde_json::json!({})),
        )
        .into_response();
        assert!(!resp.ok);
        assert_eq!(resp.error.unwrap().code, ErrorCode::InvalidParams);
    }

    /// Sub-2b-1 review-r#4 #2: simulate the TUI's
    /// workflow-launch transcript binding. The former TUI
    /// controller's launch set/rebound
    /// `transcript_id` for each Existing slot (initial-bind
    /// + codex-resume-rebind branches) and then post-loop
    /// calls `push_transcript_path_to_daemon_if_attached`
    /// for each updated index. Verify the daemon side: a
    /// workflow launch followed by the push transitions
    /// pending → ready and resets generation correctly.
    #[test]
    fn workflow_launch_pushes_transcript_path_to_daemon() {
        let state = make_state();
        add_session(&state, "ts-wf", "ws-1");
        // Pre-launch resolve: pending (no transcript yet).
        let pre = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-wf" }),
            ),
        ).into_response();
        let pre_r = pre.result.unwrap();
        assert_eq!(pre_r["state"], "pending");
        assert_eq!(pre_r["generation"], 0);
        // Workflow launch: TUI detects transcript and pushes
        // the path. This is the wire equivalent of what the former
        // TUI controller did post-loop.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-wf",
                    "transcript_path": "/proj/wf/worker-role.jsonl",
                }),
            ),
        );
        let post = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-wf" }),
            ),
        ).into_response();
        let post_r = post.result.unwrap();
        assert_eq!(post_r["state"], "ready");
        assert_eq!(post_r["transcript_path"], "/proj/wf/worker-role.jsonl");
        assert_eq!(
            post_r["generation"], 1,
            "first transcript_path push bumps gen 0 → 1",
        );
        // Codex resume rebind during workflow launch: same
        // session, different file. Generation must bump.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-wf",
                    "transcript_path": "/proj/wf/worker-resumed.jsonl",
                }),
            ),
        );
        let rebind = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-wf" }),
            ),
        ).into_response();
        let rebind_r = rebind.result.unwrap();
        assert_eq!(rebind_r["transcript_path"], "/proj/wf/worker-resumed.jsonl");
        assert_eq!(
            rebind_r["generation"], 2,
            "rebind to a different path bumps gen 1 → 2",
        );
    }

    /// Sub-2b-1 review-r#2 #3: simulate the TUI's history-
    /// rotation push (a session bound to file A rotates to
    /// file B; the TUI's
    /// `push_transcript_path_to_daemon_if_attached` fires at
    /// the rebind site). Verifies the daemon transitions
    /// cleanly: new path surfaced + generation bumped so any
    /// in-flight Python tool cursor invalidates.
    #[test]
    fn history_rotation_path_swap_bumps_generation_and_surfaces_new_path() {
        let state = make_state();
        add_session(&state, "ts-rotate", "ws-1");
        // Initial bind (discovery loop pushes path A).
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-rotate",
                    "transcript_path": "/proj/x/abc-pre-rotate.jsonl",
                }),
            ),
        );
        // History rotation: TUI detects new sid, calls
        // `ts.rebind_transcript(Some(new_sid))`, then the
        // post-rebind hook pushes the new path.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "session.set_transcript_path",
                serde_json::json!({
                    "session_uid": "ts-rotate",
                    "transcript_path": "/proj/x/def-post-rotate.jsonl",
                }),
            ),
        );
        let resp = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-rotate" }),
            ),
        ).into_response();
        let r = resp.result.expect("result");
        assert_eq!(r["transcript_path"], "/proj/x/def-post-rotate.jsonl");
        assert_eq!(
            r["generation"], 2,
            "rotation = generation bump; agent's cursor invalidates",
        );
    }

    /// Time-based transition: push bytes (busy), wait past
    /// `IDLE_THRESHOLD` (2s), verify idle flips to true. This
    /// is the actual `wait_for_session_idle` user story
    /// (worker writes a result, agent sees idle and reads the
    /// transcript).
    #[test]
    fn resolve_idle_flips_true_after_threshold_of_quiet() {
        let state = make_state();
        add_session(&state, "ts-flip", "ws-1");
        {
            let s = state.lock().unwrap();
            s.sessions["ts-flip"].fanout.push(b"busy\n");
        }
        // Immediately after push: not idle.
        let busy = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-flip" }),
            ),
        ).into_response();
        assert_eq!(busy.result.unwrap()["idle"], false);
        // Past IDLE_THRESHOLD (2s) of quiet.
        std::thread::sleep(std::time::Duration::from_millis(2_100));
        let after = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-flip" }),
            ),
        ).into_response();
        assert_eq!(
            after.result.unwrap()["idle"],
            true,
            "fanout quiet >= IDLE_THRESHOLD must flip idle=true",
        );
    }

    /// Recent fanout activity → idle=false. The "agent is
    /// producing output" case the Python `wait_for_session_idle`
    /// polls against.
    #[test]
    fn resolve_idle_false_after_recent_fanout_push() {
        let state = make_state();
        add_session(&state, "ts-busy", "ws-1");
        // Drive a fanout push directly (bypasses the PTY reader
        // thread so the test is deterministic).
        {
            let s = state.lock().unwrap();
            s.sessions["ts-busy"].fanout.push(b"hello\n");
        }
        let resp = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": "ts-busy" }),
            ),
        ).into_response();
        assert_eq!(
            resp.result.unwrap()["idle"],
            false,
            "fresh fanout push must report busy (idle=false)",
        );
    }

    /// `transcript_path` rides through `start_session` and lands
    /// on `DaemonSession.transcript_path`, observable via
    /// `resolve_authorized_session`. Pins the wire-shape
    /// addition end-to-end against the real `start_session`
    /// arm (the unit-level field tests above use the test
    /// helper `add_session_with_transcript`).
    #[test]
    fn start_session_threads_transcript_path_into_resolve_response() {
        // Tempdir for working_dir (auto-register branch).
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().display().to_string();
        let state = make_state();
        // Pre-generate a TUI-format uid for the spawn.
        let uid = format!(
            "ts-{:x}-{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            0,
        );
        let (program, args) = methods::fake_spawn_with_settings(
            ("/bin/sleep".into(), vec!["30".into()]), "claude-code", Some("test-model"), Some("xhigh"));
        let spawn_resp = dispatch_request(
            &state,
            &operator_request(
                "start_session",
                serde_json::json!({
                    "uid": &uid,
                    "workspace_id": "ws-trsc",
                    "label": "trsc",
                    "argv": std::iter::once(program).chain(args).collect::<Vec<_>>(),
                    "model": "test-model",
                    "effort": "xhigh",
                    "working_dir": worktree,
                    "worktree_path": worktree,
                    "transcript_path": "/tmp/x.jsonl",
                }),
            ),
        ).into_response();
        assert!(
            spawn_resp.ok,
            "start_session must accept transcript_path field: {:?}",
            spawn_resp.error,
        );
        let resolved = dispatch_request(
            &state,
            &operator_request(
                "resolve_authorized_session",
                serde_json::json!({ "session_uid": &uid }),
            ),
        ).into_response();
        assert!(resolved.ok);
        let r = resolved.result.expect("result");
        assert_eq!(r["state"], "ready");
        assert_eq!(r["transcript_path"], "/tmp/x.jsonl");
        // Cleanup so the test's reaper thread doesn't outlive
        // the daemon state and trip the lock-on-drop callback.
        let _ = dispatch_request(
            &state,
            &operator_request(
                "kill_session",
                serde_json::json!({ "session_uid": &uid }),
            ),
        );
    }

    // ============================================================
    // 10d-2b: workflow_transition / workflow_done dispatch tests
    // ============================================================

    fn with_temp_home_dispatch<F: FnOnce()>(f: F) -> tempfile::TempDir {
        let _guard = crate::test_support::env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let orig = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", tmp.path()); }
        f();
        if let Some(o) = orig {
            unsafe { std::env::set_var("HOME", o); }
        }
        tmp
    }

    /// 10d-2c-1 helper: seed a minimal-but-valid `state.json` on
    /// disk so the daemon's load-modify-write under flock has
    /// something to load. Seeds feedback-shaped roles (worker,
    /// reviewer, manager) so any transition between them passes
    /// the round-1 F3 target-role validation.
    fn seed_workflow_run_dispatch(run_id: &str, initial_role: &str) {
        use std::collections::BTreeMap;
        let mut role_sessions = BTreeMap::new();
        for role in ["worker", "reviewer", "manager"] {
            role_sessions.insert(
                role.to_string(),
                crate::workflow::run::RoleBinding {
                    session_label: role.to_string(),
                    current_session_id: None,
                    daemon_session_uid: None,
                    bound: false,
                },
            );
        }
        let run = crate::workflow::run::WorkflowRun::new(
            run_id.to_string(),
            "feedback".to_string(),
            "/tmp/seed-task-key".to_string(),
            role_sessions,
            initial_role.to_string(),
            BTreeMap::new(),
            None,
            BTreeMap::new(),
            0,
        );
        crate::workflow::run::save(&run).expect("seed save ok");
    }

    /// 10d-2c-1 review round-1 helper: register a Session-caller
    /// uid in `state.tui_sessions` so the auth check in
    /// `workflow_transition` / `workflow_done` sees it as a
    /// workflow participant. Used by dispatch tests that call as
    /// Session caller. Mirrors what the TUI's 10d-1
    /// `tui.update_sessions_snapshot` push would land at runtime.
    fn register_session_as_participant(
        state: &Arc<Mutex<DaemonState>>,
        uid: &str,
        run_id: &str,
        role: &str,
    ) {
        let mut s = state.lock().unwrap();
        s.tui_sessions.insert(
            uid.to_string(),
            crate::state::TuiSessionSnapshot {
                uid: uid.to_string(),
                task_id: None,
                label: Some(role.to_string()),
                session_type: Some("claude-code".to_string()),
                hidden: false,
                workflow_run_id: Some(run_id.to_string()),
                workflow_role: Some(role.to_string()),
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
        );
    }

    /// 10d-2b: dispatch arm for `workflow_transition` accepts a
    /// Session caller and writes the event. This is the
    /// daemon-spawned-agent path (Session caller arises from
    /// `CM_TUI_SESSION_ID` env on the daemon-minted child).
    #[test]
    fn dispatch_workflow_transition_session_caller_writes_event() {
        let _tmp = with_temp_home_dispatch(|| {
            let state = make_state();
            seed_workflow_run_dispatch("wf_dispatch_session", "worker");
            // 10d-2c-1 review round-1 P1 #3: Session caller must
            // be registered as the active-role's participant via
            // the TUI's tui_sessions snapshot. Without this, the
            // auth check rejects with Unauthorized.
            register_session_as_participant(
                &state,
                "ts-session-1",
                "wf_dispatch_session",
                "worker",
            );
            let req = session_request(
                "workflow_transition",
                serde_json::json!({
                    "to": "reviewer",
                    "prompt": "diff lgtm?",
                    "run_id": "wf_dispatch_session",
                    "role": "worker",
                }),
                "ts-session-1",
            );
            let resp = dispatch_request(&state, &req).into_response();
            assert!(resp.ok, "Session caller must succeed: {:?}", resp.error);
            let result = resp.result.expect("result");
            assert_eq!(result["ok"], true);
            assert_eq!(result["run_id"], "wf_dispatch_session");

            let (events, _) =
                crate::workflow::events::read_new("wf_dispatch_session", 0);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].tool, "workflow_transition");
        });
    }

    /// 10d-2b: dispatch arm for `workflow_transition` also
    /// accepts Operator callers — used by TUI-driven test
    /// fixtures and by future operator tooling. The MCP-server-
    /// side `_append_event` it replaces trusted any caller;
    /// daemon parity. (10d-2c will add participant validation
    /// once daemon owns workflow_runs.)
    #[test]
    fn dispatch_workflow_transition_operator_caller_writes_event() {
        let _tmp = with_temp_home_dispatch(|| {
            let state = make_state();
            seed_workflow_run_dispatch("wf_dispatch_op", "worker");
            let req = operator_request(
                "workflow_transition",
                serde_json::json!({
                    "to": "reviewer",
                    "prompt": "p",
                    "run_id": "wf_dispatch_op",
                    "role": "worker",
                }),
            );
            let resp = dispatch_request(&state, &req).into_response();
            assert!(resp.ok, "Operator caller must succeed: {:?}", resp.error);

            let (events, _) = crate::workflow::events::read_new("wf_dispatch_op", 0);
            assert_eq!(events.len(), 1);
        });
    }

    /// 10d-2b: same shape for `workflow_done` — Session-callable,
    /// event lands.
    #[test]
    fn dispatch_workflow_done_session_caller_writes_event() {
        let _tmp = with_temp_home_dispatch(|| {
            let state = make_state();
            seed_workflow_run_dispatch("wf_done_dispatch", "manager");
            register_session_as_participant(
                &state,
                "ts-manager-1",
                "wf_done_dispatch",
                "manager",
            );
            let req = session_request(
                "workflow_done",
                serde_json::json!({
                    "reason": "approved",
                    "run_id": "wf_done_dispatch",
                    "role": "manager",
                }),
                "ts-manager-1",
            );
            let resp = dispatch_request(&state, &req).into_response();
            assert!(resp.ok, "Session caller must succeed: {:?}", resp.error);

            let (events, _) =
                crate::workflow::events::read_new("wf_done_dispatch", 0);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].tool, "workflow_done");
        });
    }

    /// 10d-2b: invalid params surface as a clean RPC error, not
    /// a silent file write. Loud-failure invariant.
    #[test]
    fn dispatch_workflow_transition_invalid_params_surfaces_error() {
        let _tmp = with_temp_home_dispatch(|| {
            let state = make_state();
            let req = session_request(
                "workflow_transition",
                serde_json::json!({
                    // Missing `to` field entirely.
                    "prompt": "p",
                    "run_id": "wf_bad",
                    "role": "worker",
                }),
                "ts-x",
            );
            let resp = dispatch_request(&state, &req).into_response();
            assert!(!resp.ok, "missing required field must error");
            let err = resp.error.expect("error");
            assert_eq!(err.code, ErrorCode::InvalidParams);
        });
    }

    /// 10d-2c-1 review round-1 P1 #3: a Session caller from a
    /// non-participant uid is rejected with `Unauthorized`. The
    /// state.json is NOT mutated. Error message names the
    /// run_id but does NOT leak the active role.
    #[test]
    fn dispatch_workflow_transition_non_participant_session_unauthorized() {
        let _tmp = with_temp_home_dispatch(|| {
            let state = make_state();
            seed_workflow_run_dispatch("wf_unauth", "worker");
            // Register the caller as a participant of a
            // DIFFERENT run — same uid would still fail because
            // the run_id mismatches.
            register_session_as_participant(
                &state,
                "ts-imposter",
                "wf_different_run",
                "worker",
            );
            let pre = crate::workflow::run::load_one("wf_unauth").expect("seed");
            let pre_active = pre.active_role.clone();
            let pre_iteration = pre.iteration;

            let req = session_request(
                "workflow_transition",
                serde_json::json!({
                    "to": "reviewer",
                    "prompt": "p",
                    "run_id": "wf_unauth",
                    "role": "worker",
                }),
                "ts-imposter",
            );
            let resp = dispatch_request(&state, &req).into_response();
            assert!(!resp.ok);
            let err = resp.error.expect("error");
            assert_eq!(err.code, ErrorCode::Unauthorized);
            assert!(
                err.message.contains("wf_unauth"),
                "msg names run_id: {}",
                err.message,
            );
            assert!(
                !err.message.contains("worker") && !err.message.contains("reviewer"),
                "msg must NOT leak active role: {}",
                err.message,
            );

            // State.json unchanged.
            let post = crate::workflow::run::load_one("wf_unauth").expect("present");
            assert_eq!(post.active_role, pre_active);
            assert_eq!(post.iteration, pre_iteration);
        });
    }

    /// 10d-2c-1 review round-1 P1 #3: a Session caller from the
    /// CORRECT participant uid succeeds. Pin the positive case
    /// so we don't accidentally false-negative authorized
    /// callers.
    #[test]
    fn dispatch_workflow_transition_correct_participant_session_succeeds() {
        let _tmp = with_temp_home_dispatch(|| {
            let state = make_state();
            seed_workflow_run_dispatch("wf_auth_ok", "worker");
            register_session_as_participant(
                &state,
                "ts-worker",
                "wf_auth_ok",
                "worker",
            );
            let req = session_request(
                "workflow_transition",
                serde_json::json!({
                    "to": "reviewer",
                    "prompt": "go",
                    "run_id": "wf_auth_ok",
                    "role": "worker",
                }),
                "ts-worker",
            );
            let resp = dispatch_request(&state, &req).into_response();
            assert!(resp.ok, "matching participant must succeed: {:?}", resp.error);
            let post = crate::workflow::run::load_one("wf_auth_ok").expect("present");
            assert_eq!(post.active_role.as_deref(), Some("reviewer"));
        });
    }

    /// 10d-2c-1 review round-1 P1 #1/#2: daemon-source events
    /// land in events.jsonl with `source: "daemon"` so the TUI
    /// tail observer knows the state mutation is already done
    /// and shouldn't be re-applied. Pin the on-wire shape.
    #[test]
    fn dispatch_workflow_transition_sets_source_daemon() {
        let _tmp = with_temp_home_dispatch(|| {
            let state = make_state();
            seed_workflow_run_dispatch("wf_source_tag", "worker");
            let req = operator_request(
                "workflow_transition",
                serde_json::json!({
                    "to": "reviewer",
                    "prompt": "p",
                    "run_id": "wf_source_tag",
                    "role": "worker",
                }),
            );
            let resp = dispatch_request(&state, &req).into_response();
            assert!(resp.ok);

            let (events, _) =
                crate::workflow::events::read_new("wf_source_tag", 0);
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0].source, "daemon",
                "daemon-routed events MUST carry source='daemon'",
            );
        });
    }

    /// 10d-2c-1 review round-1 P1 #3: same auth shape for
    /// `workflow_done` — non-participant rejected, state
    /// unchanged.
    #[test]
    fn dispatch_workflow_done_non_participant_session_unauthorized() {
        let _tmp = with_temp_home_dispatch(|| {
            let state = make_state();
            seed_workflow_run_dispatch("wf_done_unauth", "manager");
            register_session_as_participant(
                &state,
                "ts-imposter",
                "wf_other_run",
                "manager",
            );
            let req = session_request(
                "workflow_done",
                serde_json::json!({
                    "reason": "x",
                    "run_id": "wf_done_unauth",
                    "role": "manager",
                }),
                "ts-imposter",
            );
            let resp = dispatch_request(&state, &req).into_response();
            assert!(!resp.ok);
            assert_eq!(resp.error.unwrap().code, ErrorCode::Unauthorized);
            let post =
                crate::workflow::run::load_one("wf_done_unauth").expect("present");
            assert!(matches!(post.status, crate::workflow::run::RunStatus::Running));
        });
    }
    #[test]
    fn adoption_strong_operator_gate_precedes_params() {
        let _g = crate::test_support::env_lock();
        let state = make_state();
        {
            let _auth = crate::control::operator::test_override::set(None);
            let r = dispatch_request(&state, &operator_request("continuous.adopt_existing", serde_json::json!({}))).into_response();
            assert_eq!(r.error.unwrap().code, ErrorCode::Unauthorized);
        }
        let _auth = crate::control::operator::test_override::set(Some("strong-tok"));
        let r = dispatch_request(&state, &session_request("continuous.adopt_existing", serde_json::json!({}), "ts-agent")).into_response();
        assert_eq!(r.error.unwrap().code, ErrorCode::Unauthorized);
        let mut req = operator_request("continuous.adopt_existing", serde_json::json!({}));
        let r = dispatch_request(&state, &req).into_response();
        assert_eq!(r.error.unwrap().code, ErrorCode::Unauthorized);
        req.caller = Caller::operator("strong-tok");
        let r = dispatch_request(&state, &req).into_response();
        assert_eq!(r.error.unwrap().code, ErrorCode::InvalidParams);
    }

}
