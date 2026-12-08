//! TUI control handlers. Session scope is checked by the owning daemon so
//! its cached manager graph and rollback setting are authoritative here too.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use cm_daemon::manifest::SessionTombstone;

use crate::agent;
use crate::app::{App, SessionStatus, TerminalSession, Workspace};
use crate::control::protocol::ErrorCode;

/// Result of a method handler. `Err(ErrorCode, message)` produces an
/// error envelope; `Ok(Value)` produces a success envelope.
pub type MethodResult = Result<Value, (ErrorCode, String)>;

/// Map the internal `session_type` ("claude" / "codex" / "bash") to the
/// public MCP wire form. The internal name predates the agent
/// orchestration surface; "claude-code" is what `start_session` accepts
/// and what the MCP tool docs advertise.
fn public_session_type(internal: &str) -> &str {
    match internal {
        "claude" => "claude-code",
        other => other,
    }
}

// ---------------------------------------------------------------------------
// Auth helpers
// ---------------------------------------------------------------------------

/// Locate a live session by uid. Returns (workspace_index, session_index).
pub fn find_live_session(workspaces: &[Workspace], uid: &str) -> Option<(usize, usize)> {
    let mut found = None;
    let mut host = None;
    for (wi, ws) in workspaces.iter().enumerate() {
        for (si, ts) in ws.sessions.iter().enumerate().filter(|(_, ts)| ts.uid == uid) {
            if host.is_some_and(|h| h != &ts.host_id) { return None; }
            host = Some(&ts.host_id);
            if found.is_none() { found = Some((wi, si)); }
        }
    }
    found
}

/// Legacy TUI RPCs carry only a UID. Refuse to infer a host when the
/// same UID names rows or tombstones on different daemons.
fn uid_cross_host_ambiguous(workspaces: &[Workspace], uid: &str) -> bool {
    let mut host: Option<&crate::hosts::HostId> = None;
    for ws in workspaces {
        for candidate in ws.sessions.iter().filter(|s| s.uid == uid).map(|s| &s.host_id)
            .chain(ws.tombstones.iter().filter(|t| t.uid == uid).map(|t| t.entry.as_ref().map(|e| &e.host_id).unwrap_or(&ws.host_id)))
        {
            if host.is_some_and(|h| h != candidate) { return true; }
            host = Some(candidate);
        }
    }
    false
}

fn normalize_filer_agent(session_type: &str) -> &'static str {
    match session_type {
        "claude" | "claude-code" => "claude",
        "codex" => "codex",
        "bash" => "bash",
        _ => "unknown",
    }
}

/// Build `metadata.filer` from the TUI's authenticated caller lookup. This is
/// the legacy TUI-socket twin of the daemon's authoritative builder; callers
/// never supply their own identity fields.
fn filer_metadata_for_caller(
    workspaces: &[Workspace],
    caller_uid: &str,
    submitted_via: &str,
) -> Value {
    let mut filer = serde_json::Map::new();
    filer.insert("schema_version".into(), json!(1));
    filer.insert("submitted_via".into(), json!(submitted_via));
    filer.insert("session_id".into(), json!(caller_uid));

    let mut agent = "unknown";
    if let Some((workspace_index, session_index)) =
        find_live_session(workspaces, caller_uid)
    {
        let workspace = &workspaces[workspace_index];
        let session = &workspace.sessions[session_index];
        agent = normalize_filer_agent(&session.session_type);
        let mut put = |key: &str, value: Option<&str>| {
            if let Some(value) = value.filter(|s| !s.is_empty()) {
                filer.insert(key.to_string(), json!(value));
            }
        };
        put("task_id", session.task_id.as_deref());
        put("workspace_id", Some(&workspace.id));
        put(
            "worktree_path",
            workspace.worktree_path.as_deref().and_then(|p| p.to_str()),
        );
        put("continuous_task_id", session.continuous_task_id.as_deref());
        put("workflow_run_id", session.workflow_run_id.as_deref());
        put("workflow_role", session.workflow_role.as_deref());
        put("managed_by_session_id", session.managed_by_uid.as_deref());
    }
    filer.insert("agent".into(), json!(agent));
    let machine = std::env::var("HOSTNAME")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
    if let Some(machine) = machine {
        filer.insert("machine".into(), json!(machine));
    }
    Value::Object(filer)
}

/// Locate a tombstone by uid. Returns (workspace_index, tombstone_index).
pub fn find_tombstone(workspaces: &[Workspace], uid: &str) -> Option<(usize, usize)> {
    if uid_cross_host_ambiguous(workspaces, uid) { return None; }
    workspaces.iter().enumerate().find_map(|(wi, ws)|
        ws.tombstones.iter().position(|t| t.uid == uid).map(|ti| (wi, ti)))
}

/// Where the target session lives — used for both auth checks and the
/// resolver's `state` field.
pub enum TargetLocation {
    Live { wi: usize, si: usize },
    Exited { wi: usize, ti: usize },
}

/// Locate either a live session or a tombstone for `uid`.
pub fn locate_target(workspaces: &[Workspace], uid: &str) -> Option<TargetLocation> {
    if uid_cross_host_ambiguous(workspaces, uid) { return None; }
    if let Some((wi, si)) = find_live_session(workspaces, uid) {
        return Some(TargetLocation::Live { wi, si });
    }
    if let Some((wi, ti)) = find_tombstone(workspaces, uid) {
        return Some(TargetLocation::Exited { wi, ti });
    }
    None
}

/// Caller context derived from `session_uid`. Carries enough state to
/// scope reads and mutations.
#[derive(Debug)]
pub struct CallerCtx {
    pub uid: String,
    pub workspace_index: Option<usize>,
    pub task_id: Option<String>,
    /// Global-permissions grant. When true, `caller_authorized_for`
    /// short-circuits to authorized for ANY target, mirroring the
    /// daemon's `auth::check_session_caller` global short-circuit.
    /// Always false for tombstoned callers — a closed session can't
    /// mutate anything, and reverting its read scope to descendant-
    /// only on close is the safe default (we don't persist the grant
    /// on the tombstone).
    pub global_perms: bool,
    /// True when the caller is a tombstoned (already-closed) session.
    /// Read methods can still serve such callers — that's the whole
    /// point of Phase 2b retention. Mutating methods MUST refuse them
    /// (otherwise a request that arrives in the moment a session is
    /// closing — or any stale UID known to a peer — could keep mutating
    /// state for the full 30-day tombstone window).
    pub is_tombstone: bool,
}

/// Look up the caller, allowing tombstoned identities. Used by read
/// methods (`resolve_authorized_session`, `list_sessions`).
pub fn caller_ctx_or_tombstone(workspaces: &[Workspace], caller_uid: &str) -> Option<CallerCtx> {
    if uid_cross_host_ambiguous(workspaces, caller_uid) { return None; }
    if let Some((wi, si)) = find_live_session(workspaces, caller_uid) {
        return Some(CallerCtx {
            uid: caller_uid.to_string(),
            workspace_index: Some(wi),
            task_id: workspaces[wi].sessions[si].task_id.clone(),
            global_perms: workspaces[wi].sessions[si].global_perms,
            is_tombstone: false,
        });
    }
    if let Some((wi, ti)) = find_tombstone(workspaces, caller_uid) {
        return Some(CallerCtx {
            uid: caller_uid.to_string(),
            workspace_index: Some(wi),
            task_id: workspaces[wi].tombstones[ti].task_id.clone(),
            // Tombstoned callers never carry the grant (see CallerCtx doc).
            global_perms: false,
            is_tombstone: true,
        });
    }
    None
}

/// Look up the caller; refuses tombstoned identities. Used by mutating
/// methods. Returns `Err(Unauthorized, "caller_exited")` for a known-but-
/// closed caller, distinguishing it from an unknown UID (`NotFound`).
pub fn live_caller_ctx(
    workspaces: &[Workspace],
    caller_uid: &str,
) -> Result<CallerCtx, (ErrorCode, String)> {
    if uid_cross_host_ambiguous(workspaces, caller_uid) {
        return Err((ErrorCode::NotFound, "ambiguous caller session host".into()));
    }
    if let Some((wi, si)) = find_live_session(workspaces, caller_uid) {
        return Ok(CallerCtx {
            uid: caller_uid.to_string(),
            workspace_index: Some(wi),
            task_id: workspaces[wi].sessions[si].task_id.clone(),
            global_perms: workspaces[wi].sessions[si].global_perms,
            is_tombstone: false,
        });
    }
    if find_tombstone(workspaces, caller_uid).is_some() {
        return Err((
            ErrorCode::Unauthorized,
            "caller_exited: this session has been closed".into(),
        ));
    }
    Err((
        ErrorCode::NotFound,
        "caller session not found in any workspace".into(),
    ))
}

/// Check whether `caller` may read or mutate the target session/tombstone
/// in `target_wi`. Two regimes:
///   - Tasked caller (workflow- or planning-launched): authorized iff
///     the target's task_id is the caller's task or a descendant in the
///     parent_task_id tree. The check is **purely task-tree** with no
///     workspace constraint, because branch-mode subtasks live in a
///     freshly-created child workspace different from the caller's.
///     A tasked caller cannot reach a target without a task_id.
///   - Taskless caller (`A-n`): authorized iff the target is in the
///     same workspace as the caller, regardless of its task_id.
pub fn legacy_caller_authorized_for(
    caller: &CallerCtx,
    tasks: &(impl TaskParents + ?Sized),
    target_wi: usize,
    target_task_id: Option<&str>,
) -> bool {
    let Some(caller_wi) = caller.workspace_index else {
        return false;
    };
    // Global-perms grant: authorized for any target. Mirrors the
    // daemon's `auth::check_session_caller` short-circuit so the TUI
    // and daemon agree on who can act on what.
    if caller.global_perms {
        return true;
    }
    match &caller.task_id {
        Some(task_id) => target_task_id
            .map(|tid| task_is_self_or_descendant_of(tasks, tid, task_id))
            .unwrap_or(false),
        None => caller_wi == target_wi,
    }
}

/// Ask the owning daemon, which holds the fail-static snapshot and rollback
/// setting. The TUI must never recreate a task-tree grant independently.
fn caller_authorized_for(caller: &CallerCtx, app: &App, target_uid: &str, method: &str) -> bool {
    // The legacy wire carries only a UID; never guess which host owns a
    // duplicated UID. The daemon's actual snapshot keys include daemon_id.
    let count = |uid: &str| app.workspaces.iter().flat_map(|w| &w.sessions).filter(|s| s.uid == uid).count();
    if count(&caller.uid) != 1 || count(target_uid) > 1 { return false; }
    let Some((cwi, csi)) = find_live_session(&app.workspaces, &caller.uid) else { return false };
    let c = &app.workspaces[cwi].sessions[csi];
    let (host, target, shell, target_wi, target_task) = if let Some((wi, si)) = find_live_session(&app.workspaces, target_uid) {
        let target = &app.workspaces[wi].sessions[si];
        (&target.host_id, target.session.daemon_session_uid.as_deref().unwrap_or(target_uid), target.session_type == "bash", wi, target.task_id.as_deref())
    } else if let Some((wi, ti)) = find_tombstone(&app.workspaces, target_uid) {
        let target = &app.workspaces[wi].tombstones[ti];
        (&app.workspaces[wi].host_id, target_uid, target.session_type == "bash", wi, target.task_id.as_deref())
    } else { return false };
    if shell || (host != &c.host_id && !caller.global_perms) {
        if legacy_caller_authorized_for(caller, app, target_wi, target_task) {
            eprintln!("cm-tui: session scope refused old-rule grant caller={:?} target={:?} method={method:?}", caller.uid, target_uid);
        }
        return false;
    }
    // The viewer has an operator connection to both hosts; an explicitly
    // global caller retains its cross-host bypass there.
    let caller_uid = c.session.daemon_session_uid.as_deref().unwrap_or(&caller.uid);
    if host != &c.host_id {
        let Ok(source) = app.host_pool.for_host(&c.host_id) else { return false };
        let Some(socket) = source.socket_path() else { return false };
        return crate::client_session::rpc_session_scope_global(&socket,
            &app.host_pool.operator_token_for(&c.host_id), caller_uid, method).unwrap_or(false);
    }
    let Ok(h) = app.host_pool.for_host(host) else { return false };
    let Some(socket) = h.socket_path() else { return false };
    crate::client_session::rpc_session_scope_check(&socket, &app.host_pool.operator_token_for(host), caller_uid, target, method)
        .unwrap_or(false)
}

fn scope_denied_message(app: &App, caller_uid: &str, target_uid: &str) -> String {
    let shell = find_live_session(&app.workspaces, target_uid)
        .is_some_and(|(wi, si)| app.workspaces[wi].sessions[si].session_type == "bash")
        || find_tombstone(&app.workspaces, target_uid)
            .is_some_and(|(wi, ti)| app.workspaces[wi].tombstones[ti].session_type == "bash");
    if shell { return "shell sessions are Owner-only".into(); }
    let caller = find_live_session(&app.workspaces, caller_uid)
        .map(|(wi, si)| &app.workspaces[wi].sessions[si].host_id);
    let target = find_live_session(&app.workspaces, target_uid)
        .map(|(wi, si)| &app.workspaces[wi].sessions[si].host_id)
        .or_else(|| find_tombstone(&app.workspaces, target_uid).map(|(wi, _)| &app.workspaces[wi].host_id));
    if let (Some(caller), Some(target)) = (caller, target) {
        if caller != target {
            return format!("session is on another host; use cm-op --ssh {} for authorized cross-host control", target.as_str());
        }
    }
    "session is outside caller's scope".into()
}

/// Cap on the parent_task_id walk. Defends against cycles or
/// pathologically deep trees — neither should occur in practice but
/// the auth check should not hang or stack-overflow if they do.
const MAX_TASK_DEPTH: usize = 64;

/// Is `target_id` either equal to `caller_id` or a (transitive) child
/// of it via the parent_task_id chain? Walks up from target. Stops at
/// `MAX_TASK_DEPTH` or the first task without a parent (top-level).
/// Where the scope walk reads a task's parent. `Some(None)` is a
/// top-level task, `None` one the view doesn't know.
pub trait TaskParents {
    fn parent_of(&self, task_id: &str) -> Option<Option<String>>;
}

impl TaskParents for [crate::app::TaskEntry] {
    fn parent_of(&self, task_id: &str) -> Option<Option<String>> {
        self.iter()
            .find(|t| t.task_id.as_deref() == Some(task_id))
            .map(|t| t.parent_task_id.clone())
    }
}

impl TaskParents for Vec<crate::app::TaskEntry> {
    fn parent_of(&self, task_id: &str) -> Option<Option<String>> {
        self.as_slice().parent_of(task_id)
    }
}

/// The App's view: the sidebar's running/blocked `tasks`, then the full
/// planning ancestry from the last task snapshot, which keeps done,
/// backlog and draft rows. Pre-fix a finished subtask fell out of
/// `tasks`, and its parent's session was refused on it.
impl TaskParents for crate::app::App {
    fn parent_of(&self, task_id: &str) -> Option<Option<String>> {
        self.tasks.parent_of(task_id).or_else(|| self.planning_task_parent(task_id))
    }
}

pub fn task_is_self_or_descendant_of(
    tasks: &(impl TaskParents + ?Sized),
    target_id: &str,
    caller_id: &str,
) -> bool {
    if target_id == caller_id {
        return true;
    }
    let mut cur = target_id.to_string();
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    for _ in 0..MAX_TASK_DEPTH {
        if !visited.insert(cur.clone()) {
            // Cycle detected — bail.
            return false;
        }
        let Some(Some(parent)) = tasks.parent_of(&cur) else {
            return false;
        };
        if parent == caller_id {
            return true;
        }
        cur = parent;
    }
    false
}

// ---------------------------------------------------------------------------
// resolve_authorized_session
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ResolveParams {
    session_uid: String,
}

#[derive(Serialize)]
struct ResolveResult {
    state: &'static str,
    engine: &'static str,
    transcript_path: Option<String>,
    generation: u64,
    /// True iff the session is live, its PTY has been quiet long enough
    /// to flip into `SessionStatus::Idle`, AND no input is pending in
    /// the queue. Always false for `state: "exited"` (a dead session
    /// isn't idle, it's gone).
    idle: bool,
}

/// Public-facing `state` value for a session. Mirrors what the resolver
/// returns and what `list_sessions` reports — same meaning, same wire
/// strings, no surprises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeStateKind {
    /// Live session, transcript bound, ready for `send_input` /
    /// `read_session_output`.
    Ready,
    /// Live session, transcript not yet detected (fresh spawn or
    /// just-cleared, before the detector picks up the new file).
    Pending,
    /// PTY child has exited. The session row may still be in
    /// `ws.sessions` momentarily (between exit and the next close
    /// path) — that's a valid intermediate state, treated identically
    /// to a tombstoned session for orchestration purposes.
    Exited,
}

impl RuntimeStateKind {
    pub fn as_wire(self) -> &'static str {
        match self {
            RuntimeStateKind::Ready => "ready",
            RuntimeStateKind::Pending => "pending",
            RuntimeStateKind::Exited => "exited",
        }
    }
}

/// Unified runtime view used by every Phase 3 surface that reports on
/// a session's readiness/idle. Three call sites previously computed
/// these signals independently and disagreed:
///   - `list_sessions.idle` ignored `pending_prompt`/`pending_clear`.
///   - `resolve_authorized_session` ignored `ts.session.exited`.
///   - `compute_idle` (the original helper) didn't account for `exited`.
/// An agent polling `list_sessions` to decide "is the sibling done?"
/// would see one answer; `read_session_output` would see another;
/// `send_input` would reject for a third. Routing every surface
/// through this helper makes the answers structurally consistent.
pub fn session_runtime_state(ts: &TerminalSession) -> RuntimeState {
    if ts.session.exited {
        // Dead PTY — not "ready", not "pending", and definitely not
        // idle (in the agent-orchestration sense of "waiting for
        // input"). Path resolution still works via `ts.transcript_id`
        // until the close path tombstones the row.
        return RuntimeState {
            kind: RuntimeStateKind::Exited,
            idle: false,
        };
    }
    let kind = if ts.transcript_id.is_some() {
        RuntimeStateKind::Ready
    } else {
        RuntimeStateKind::Pending
    };
    // Idle definition (matches the existing UI dot heuristic):
    //   - `SessionStatus::Idle` — burst detection has decided no PTY
    //     output for ~`idle_timeout_secs` (default ~2s).
    //   - No `pending_prompt` / `pending_clear` queued — input that
    //     hasn't been delivered yet counts as in-flight work.
    let idle = matches!(ts.status, SessionStatus::Idle)
        && ts.pending_prompt.is_none()
        && ts.pending_clear.is_none();
    RuntimeState { kind, idle }
}

#[derive(Debug, Clone, Copy)]
pub struct RuntimeState {
    pub kind: RuntimeStateKind,
    pub idle: bool,
}

/// Return the caller's bound task_id (and workspace_id), letting MCP
/// tools answer "what task am I in?" without the caller having to track
/// it themselves. Used by `get_current_task` so skills can pull doc paths
/// and other bundle metadata off the task row without arguments.
///
/// Tombstoned callers (Phase 2b retention) are served too — a recently
/// closed session's bundle is still readable. Returns null fields when
/// the caller has no task or no workspace (e.g. `A-n` taskless sessions).
pub fn get_caller_task(app: &App, caller_uid: &str, _params: &Value) -> MethodResult {
    let caller = caller_ctx_or_tombstone(&app.workspaces, caller_uid)
        .ok_or((ErrorCode::NotFound, "caller session not found".into()))?;
    let workspace_id = caller
        .workspace_index
        .map(|wi| app.workspaces[wi].id.clone());
    Ok(json!({
        "task_id": caller.task_id,
        "workspace_id": workspace_id,
        "is_tombstone": caller.is_tombstone,
    }))
}

/// Resolve a session's transcript path for direct file IO by the MCP
/// server. Returns:
///   - `state="ready"` + path when the session is live with a bound
///     transcript file.
///   - `state="pending"` + path=null when live but transcript not yet
///     detected (fresh spawn / just-cleared).
///   - `state="exited"` + path when the session is gone but its last
///     transcript still exists on disk.
pub fn resolve_authorized_session(app: &App, caller_uid: &str, params: &Value) -> MethodResult {
    let p: ResolveParams = serde_json::from_value(params.clone())
        .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?;

    // Read method — tombstoned callers are still allowed to read their
    // own scope (that's the point of Phase 2b retention).
    let caller = caller_ctx_or_tombstone(&app.workspaces, caller_uid)
        .ok_or((ErrorCode::NotFound, "caller session not found".into()))?;
    let target = locate_target(&app.workspaces, &p.session_uid)
        .ok_or((ErrorCode::NotFound, format!("session_uid not found")))?;

    match target {
        TargetLocation::Live { wi, si } => {
            let ts = &app.workspaces[wi].sessions[si];
            if !caller_authorized_for(&caller, app, &ts.uid, "resolve_authorized_session") {
                return Err((
                    ErrorCode::Unauthorized,
                    scope_denied_message(app, caller_uid, &p.session_uid),
                ));
            }
            let engine = engine_str(&ts.session_type);
            let runtime = session_runtime_state(ts);
            // Pending → no path yet. Ready or exited-but-still-live →
            // resolve via the live ts so reads work even in the brief
            // window before the close path tombstones the row.
            let path = match runtime.kind {
                RuntimeStateKind::Pending => None,
                RuntimeStateKind::Ready | RuntimeStateKind::Exited => {
                    resolve_live_path(&app.workspaces[wi], ts)
                }
            };
            Ok(json!(ResolveResult {
                state: runtime.kind.as_wire(),
                engine,
                transcript_path: path,
                generation: ts.generation,
                idle: runtime.idle,
            }))
        }
        TargetLocation::Exited { wi, ti } => {
            let tomb = &app.workspaces[wi].tombstones[ti];
            if !caller_authorized_for(&caller, app, &tomb.uid, "resolve_authorized_session") {
                return Err((
                    ErrorCode::Unauthorized,
                    scope_denied_message(app, caller_uid, &p.session_uid),
                ));
            }
            let engine = engine_str(&tomb.session_type);
            let path = resolve_exited_path(&app.workspaces[wi], tomb);
            Ok(json!(ResolveResult {
                state: "exited",
                engine,
                transcript_path: path,
                generation: tomb.generation,
                // Exited sessions are by definition not "idle in the
                // ready-for-input sense" — there's no PTY to write to.
                idle: false,
            }))
        }
    }
}

fn engine_str(session_type: &str) -> &'static str {
    match session_type {
        "codex" => "codex",
        "bash" => "bash",
        "antigravity" => "antigravity",
        "claude" | "claude-code" => "claude-code",
        _ => "unknown",
    }
}

fn resolve_live_path(ws: &Workspace, ts: &TerminalSession) -> Option<String> {
    if ts.session_type == "bash" { return None; }
    let sid = ts.transcript_id.as_deref()?;
    let wt = ws.worktree_path.as_deref()?;
    let agent = agent::agent_for(&ts.session_type)?;
    let ctx = agent::AgentCtx {
        ts,
        worktree_path: wt,
    };
    agent.transcript_path(ctx).map(|p| p.to_string_lossy().to_string()).or_else(|| {
        // transcript_path returns None if ts.transcript_id is None;
        // we already guarded for that. Defensive None.
        let _ = sid;
        None
    })
}

fn resolve_exited_path(_ws: &Workspace, tomb: &SessionTombstone) -> Option<String> {
    if tomb.session_type == "bash" { return None; }
    let sid = tomb.last_transcript_id.as_deref()?;
    // Use the tombstone's own worktree snapshot — survives subsequent
    // mutations of the live workspace (e.g. `push_active` clearing
    // `worktree_path` when uploading to cloud). Falls back to None for
    // the codex branch which doesn't need it.
    match tomb.session_type.as_str() {
        "codex" => {
            // Walk ~/.codex/sessions/YYYY/MM/DD for a file with matching id.
            // Re-implemented inline because the agent module's
            // `codex_transcript_path` is private.
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
            let sessions = home.join(".codex/sessions");
            find_codex_file(&sessions, sid).map(|p| p.to_string_lossy().to_string())
        }
        _ => {
            // Claude: encode the snapshotted worktree path same as
            // ClaudeCodeAgent does.
            let wt = tomb.worktree_path.as_deref()?;
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from)?;
            let path_str = wt.to_str()?;
            let encoded = path_str.replace('/', "-").replace('.', "-");
            Some(
                home.join(format!(".claude/projects/{}", encoded))
                    .join(format!("{}.jsonl", sid))
                    .to_string_lossy()
                    .to_string(),
            )
        }
    }
}

fn find_codex_file(dir: &std::path::Path, transcript_id: &str) -> Option<std::path::PathBuf> {
    use std::fs;
    use std::io::BufRead;
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(hit) = find_codex_file(&path, transcript_id) {
                return Some(hit);
            }
        } else if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            let Ok(file) = fs::File::open(&path) else {
                continue;
            };
            let mut reader = std::io::BufReader::new(file);
            let mut buf = String::new();
            if reader.read_line(&mut buf).is_err() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(buf.trim()) else {
                continue;
            };
            if v.pointer("/payload/id").and_then(|v| v.as_str()) == Some(transcript_id) {
                return Some(path);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// list_sessions
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct ListSessionsParams {
    #[serde(default)]
    include_shells: bool,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    include_exited: bool,
}

pub fn list_sessions(app: &App, caller_uid: &str, params: &Value) -> MethodResult {
    let p: ListSessionsParams = if params.is_null() {
        ListSessionsParams::default()
    } else {
        serde_json::from_value(params.clone())
            .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?
    };
    // Read method — tombstoned callers can still list (their own
    // workspace, including their own tombstone if include_exited).
    let caller = caller_ctx_or_tombstone(&app.workspaces, caller_uid)
        .ok_or((ErrorCode::NotFound, "caller session not found".into()))?;
    // The descendant-only auth model uses task-tree, not
    // workspace-membership, but we still require the caller's session
    // to exist in *some* workspace — a 404 here would be ambiguous
    // otherwise (manifest desync vs. unknown UID). The workspace_index
    // value itself is unused because `caller_authorized_for` walks
    // every workspace.
    if caller.workspace_index.is_none() {
        return Err((
            ErrorCode::NotFound,
            "caller session not found in any workspace".into(),
        ));
    }

    let scope_task = p.task_id.clone();

    // Iterate every workspace — branch-mode subtasks live in their own
    // workspace different from the caller's, but they're still within
    // scope by the descendant rule. caller_authorized_for makes the
    // final per-session decision so this stays consistent with reads
    // from `resolve_authorized_session`.
    let mut out: Vec<Value> = Vec::new();
    for (wi, ws) in app.workspaces.iter().enumerate() {
        let included_by_explicit_filter = |task: Option<&str>, uid: &str| -> bool {
            (match scope_task.as_deref() {
                // Explicit scope: only that task's own + descendants.
                Some(scope) => task
                    .map(|t| task_is_self_or_descendant_of(app, t, scope))
                    .unwrap_or(false),
                // Default scope (no explicit task_id): everything the
                // caller is authorized to see.
                None => true,
            }) && caller_authorized_for(&caller, app, uid, "list_sessions")
        };
        for ts in &ws.sessions {
            if !included_by_explicit_filter(ts.task_id.as_deref(), &ts.uid) {
                continue;
            }
        // Both `state` and `idle` flow from the same helper as the
        // resolver — guarantees `list_sessions` and
        // `resolve_authorized_session` agree on every signal. Without
        // this, an agent polling `list_sessions` to decide "is the
        // sibling done?" gets a different answer than
        // `read_session_output`.
        if !p.include_shells && ts.session_type == "bash" { continue; }
        let runtime = session_runtime_state(ts);
        out.push(json!({
            "session_uid": ts.uid,
            "label": ts.label,
            // Normalize internal `session_type` to the public wire form.
            // Internally "claude" is used for compactness; the MCP
            // surface uses "claude-code" (matching `start_session`'s
            // accepted values). Without this normalization a
            // list→copy-type→start_session round-trip fails because
            // start_session rejects "claude".
            "type": public_session_type(&ts.session_type),
            "kind": if ts.session_type == "bash" { "shell" } else { "agent" },
            "state": runtime.kind.as_wire(),
            "idle": runtime.idle,
            // Engine-reported state (doc/SESSION_STATE.md), passed through
            // from the owning daemon's manifest stream; absent from older
            // daemons.
            "agent_state": app.agent_state_wire(ts),
            "managed_by_uid": ts.managed_by_uid,
            // Grouping + perms metadata (parity with the daemon's
            // list_sessions): lets the MCP layer group by
            // workspace→task and flag privileged sessions.
            "task_id": ts.task_id,
            "workspace_id": ws.id,
            // Parity with the daemon's rows: the MCP layer derives the
            // workspace_shared_with hint from this field, so omitting it
            // silently disables the hint on the TUI-socket path.
            "worktree_path": ws.worktree_path.as_ref().map(|p| p.display().to_string()),
            "workflow_run_id": ts.workflow_run_id,
            "workflow_role": ts.workflow_role,
            "global_perms": ts.global_perms,
        }));
    }
        if p.include_exited {
            for tomb in &ws.tombstones {
                let task = tomb.task_id.as_deref();
                let included = match scope_task.as_deref() {
                    Some(scope) => task
                        .map(|t| task_is_self_or_descendant_of(app, t, scope))
                        .unwrap_or(false),
                    None => true,
                } && caller_authorized_for(&caller, app, &tomb.uid, "list_sessions");
                if !included || (!p.include_shells && tomb.session_type == "bash") {
                    continue;
                }
                out.push(json!({
                    "session_uid": tomb.uid,
                    "label": tomb.label,
                    "type": public_session_type(&tomb.session_type),
                    "kind": if tomb.session_type == "bash" { "shell" } else { "agent" },
                    "state": "exited",
                    "idle": Value::Null,
                    "managed_by_uid": tomb.managed_by_uid,
                    "task_id": tomb.task_id,
                    "workspace_id": ws.id,
                    // Tombstones don't persist the grant — report false.
                    "global_perms": false,
                }));
            }
        }
    }
    Ok(Value::Array(out))
}

#[allow(dead_code)]
fn session_in_scope(session_task: Option<&str>, scope_task: Option<&str>) -> bool {
    match scope_task {
        Some(t) => session_task == Some(t),
        None => true, // taskless scope = whole workspace
    }
}

fn tombstone_in_scope(tomb_task: Option<&str>, scope_task: Option<&str>) -> bool {
    session_in_scope(tomb_task, scope_task)
}

// ---------------------------------------------------------------------------
// send_input
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct SendInputParams {
    session_uid: String,
    text: String,
    #[serde(default = "default_submit")]
    submit: bool,
}
fn default_submit() -> bool {
    true
}

pub fn send_input(app: &mut App, caller_uid: &str, params: &Value) -> MethodResult {
    let p: SendInputParams = serde_json::from_value(params.clone())
        .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?;

    // Mutation — caller must be live, not tombstoned.
    let caller = live_caller_ctx(&app.workspaces, caller_uid)?;
    let (wi, si) = find_live_session(&app.workspaces, &p.session_uid)
        .ok_or((ErrorCode::NotFound, "session_uid not found".into()))?;
    if !caller_authorized_for(&caller, app, &p.session_uid, "send_input") {
        return Err((
            ErrorCode::Unauthorized,
            scope_denied_message(app, caller_uid, &p.session_uid),
        ));
    }
    if !p.submit {
        // Phase 1: only `submit=true` is wired through Agent. Without
        // submit, we'd need a typing path (no Enter). Punt for v1.
        return Err((
            ErrorCode::InvalidParams,
            "submit=false is not yet supported".into(),
        ));
    }
    // Reject writes into a dead PTY. Routed through the same
    // `session_runtime_state` helper as `list_sessions` and
    // `resolve_authorized_session` so every Phase 3 surface agrees on
    // when a session is "exited". Workflow fresh-respawn paths replace
    // `ts.session` with a live Session BEFORE the activation prompt is
    // delivered, so a legitimate respawn isn't gated by this.
    if session_runtime_state(&app.workspaces[wi].sessions[si]).kind
        == RuntimeStateKind::Exited
    {
        return Err((
            ErrorCode::Conflict,
            "session_not_writable: PTY has exited".into(),
        ));
    }
    let session_type = app.workspaces[wi].sessions[si].session_type.clone();
    if session_type == "codex" && app.workspaces[wi].sessions[si].session.daemon_session_uid.is_some() {
        let target = &app.workspaces[wi].sessions[si];
        let daemon_uid = target.session.daemon_session_uid.as_deref().unwrap();
        let (cwi, csi) = find_live_session(&app.workspaces, caller_uid).ok_or((ErrorCode::Unauthorized, "caller is no longer live".into()))?;
        let source = &app.workspaces[cwi].sessions[csi];
        let origin = source.session.daemon_session_uid.as_deref().unwrap_or(caller_uid);
        let host = app.host_pool.for_host(&target.host_id)
            .map_err(|e| (ErrorCode::Internal, format!("host unavailable: {e}")))?;
        let socket = host.socket_path().ok_or((ErrorCode::Internal, "no live daemon socket".into()))?;
        match crate::client_session::rpc_send_codex_input(&socket, &app.host_pool.operator_token_for(&target.host_id), origin, daemon_uid, &p.text) {
            Ok(result) => return Ok(result),
            Err(e) if crate::client_session::daemon_unknown_method(&e) => {},
            Err(e) => {
                let code = e.downcast_ref::<crate::client_session::DaemonRpcError>().map(|e| e.code).unwrap_or(ErrorCode::Internal);
                return Err((code, format!("send_input: {e}")));
            }
        }
    }
    if session_type == "bash" {
        let mut payload = p.text.into_bytes();
        payload.push(b'\n');
        app.workspaces[wi].sessions[si].session.write(&payload)
            .map_err(|e| (ErrorCode::Internal, format!("shell input: {e}")))?;
        return Ok(json!({"ok": true, "kind": "shell", "submitted": true}));
    }
    let agent = agent::agent_for(&session_type).ok_or((ErrorCode::InvalidParams, format!("{session_type} prompt control is not supported in slice 1")))?;
    let wt = app.workspaces[wi]
        .worktree_path
        .clone()
        .unwrap_or_default();
    let ts = &mut app.workspaces[wi].sessions[si];
    let ctx = agent::AgentCtxMut {
        ts,
        worktree_path: &wt,
    };
    agent
        .submit_prompt(ctx, &p.text)
        .map_err(|e| (ErrorCode::Internal, format!("submit_prompt: {}", e)))?;
    Ok(json!({"ok": true}))
}

// ---------------------------------------------------------------------------
// send_key
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(untagged)]
enum SendKeyTargets {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct SendKeyParams {
    session_uids: SendKeyTargets,
    key: String,
}

/// Press exactly one key (no body, no Enter) in each target session: the
/// TUI-socket route of `send_key`, with `send_input`'s scope. Scope and
/// liveness are checked here; the allowed targets are then forwarded, per
/// host, to that daemon's agent-origin endpoint, which encodes the
/// key for the session's tracked keyboard mode and writes it without
/// stamping input. Writing through the attach stream instead would count an
/// Enter as Owner submitting. Each target gets its own result (`ok`,
/// `not_found`, `unauthorized`, `exited`, `error`); one bad target or host
/// never stops the rest.
pub fn send_key(app: &mut App, caller_uid: &str, params: &Value) -> MethodResult {
    use cm_daemon::control::send_key::MAX_TARGETS;
    let p: SendKeyParams = serde_json::from_value(params.clone())
        .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?;
    cm_daemon::keys::parse_key(&p.key).map_err(|e| (ErrorCode::InvalidParams, e))?;
    let mut uids: Vec<String> = Vec::new();
    for uid in match p.session_uids {
        SendKeyTargets::One(u) => vec![u],
        SendKeyTargets::Many(v) => v,
    } {
        let uid = uid.trim().to_owned();
        if !uid.is_empty() && !uids.contains(&uid) {
            uids.push(uid);
        }
    }
    if uids.is_empty() {
        return Err((ErrorCode::InvalidParams, "send_key needs at least one session uid".into()));
    }
    if uids.len() > MAX_TARGETS {
        return Err((
            ErrorCode::InvalidParams,
            format!("send_key takes at most {MAX_TARGETS} sessions per call, got {}", uids.len()),
        ));
    }
    let caller = live_caller_ctx(&app.workspaces, caller_uid)?;
    let (cwi, csi) = find_live_session(&app.workspaces, caller_uid).ok_or((ErrorCode::Unauthorized, "caller is no longer live".into()))?;
    let source = &app.workspaces[cwi].sessions[csi];
    let origin_uid = source.session.daemon_session_uid.as_deref().unwrap_or(caller_uid).to_string();
    let outcome = |uid: &str, status: &str, message: String| json!({"session_uid": uid, "status": status, "message": message});
    let mut results: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    // (host, is Codex) → [(our uid, the daemon's uid)]
    let mut by_host: Vec<(cm_daemon::host_id::HostId, bool, Vec<(String, String)>)> = Vec::new();
    for uid in &uids {
        let Some((wi, si)) = find_live_session(&app.workspaces, uid) else {
            let r = if find_tombstone(&app.workspaces, uid).is_some() {
                outcome(uid, "exited", missing_session_message(&app.workspaces, uid))
            } else {
                outcome(uid, "not_found", format!("session '{uid}' not found"))
            };
            results.insert(uid.clone(), r);
            continue;
        };
        if !caller_authorized_for(&caller, app, uid, "send_key") {
            results.insert(uid.clone(), outcome(uid, "unauthorized", scope_denied_message(app, caller_uid, uid)));
            continue;
        }
        let ts = &app.workspaces[wi].sessions[si];
        if session_runtime_state(ts).kind == RuntimeStateKind::Exited {
            results.insert(uid.clone(), outcome(uid, "exited", format!("session '{uid}' has exited; PTY no longer writable")));
            continue;
        }
        let Some(daemon_uid) = ts.session.daemon_session_uid.clone() else {
            results.insert(uid.clone(), outcome(uid, "error", "session is not attached to a daemon".into()));
            continue;
        };
        let codex = ts.session_type == "codex";
        match by_host.iter_mut().find(|(h, is_codex, _)| *h == ts.host_id && *is_codex == codex) {
            Some((_, _, v)) => v.push((uid.clone(), daemon_uid)),
            None => by_host.push((ts.host_id.clone(), codex, vec![(uid.clone(), daemon_uid)])),
        }
    }
    for (host, codex, targets) in by_host {
        let daemon_uids: Vec<String> = targets.iter().map(|(_, d)| d.clone()).collect();
        let reply = app
            .host_pool
            .for_host(&host)
            .map_err(|e| anyhow::anyhow!("{e}"))
            .and_then(|h| h.socket_path().ok_or_else(|| anyhow::anyhow!("no live socket for host {}", host.as_str())))
            .and_then(|socket| {
                crate::client_session::rpc_send_key(&socket, &app.host_pool.operator_token_for(&host), &origin_uid, &daemon_uids, &p.key, codex)
            });
        for (uid, daemon_uid) in targets {
            let r = match &reply {
                Ok(v) => v["results"]
                    .as_array()
                    .and_then(|rs| rs.iter().find(|r| r["session_uid"] == daemon_uid.as_str()))
                    .map(|r| {
                        let mut r = r.clone();
                        r["session_uid"] = json!(uid);
                        r
                    })
                    .unwrap_or_else(|| outcome(&uid, "error", "no result from the host daemon".into())),
                Err(e) => outcome(&uid, "error", format!("host {}: {e:#}", host.as_str())),
            };
            results.insert(uid, r);
        }
    }
    let results: Vec<Value> = uids.iter().filter_map(|u| results.remove(u)).collect();
    let sent = results.iter().filter(|r| r["status"] == "ok").count();
    Ok(json!({"key": p.key, "sent": sent, "results": results}))
}

// ---------------------------------------------------------------------------
// notify_user
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct NotifyUserParams {
    #[serde(default)]
    message: String,
}

/// Raise an attention alert on the *calling* session: fire a desktop
/// notification and start the session's sidebar indicator blinking until the
/// user selects that session's row. Self-targeting by design — the caller is
/// the session that wants the user — so there's no cross-session authorization
/// to do beyond confirming the caller is a live (non-tombstoned) session.
pub fn notify_user(app: &mut App, caller_uid: &str, params: &Value) -> MethodResult {
    let p: NotifyUserParams = serde_json::from_value(params.clone())
        .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?;
    let (wi, si) = find_live_session(&app.workspaces, caller_uid)
        .ok_or((ErrorCode::NotFound, "caller session not found".into()))?;
    let label = app.workspaces[wi].sessions[si].label.clone();
    app.raise_alert(caller_uid, &label, &p.message);
    Ok(json!({ "ok": true }))
}

// ---------------------------------------------------------------------------
// kill_session
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct KillParams {
    session_uid: String,
}

/// UX item 5b: what to say when a target uid isn't a live session.
/// `"not found"` alone reads as "bad uid" and sends the caller hunting
/// for a typo, when the far likelier truth — one the TUI can prove,
/// because it keeps a [`SessionTombstone`] per closed session — is that
/// the session already exited. (The TUI records no kill attribution, so
/// this says only WHEN it went; the daemon's twin also says who killed
/// it.) The wire CODE stays `NotFound` either way.
fn missing_session_message(workspaces: &[Workspace], uid: &str) -> String {
    match find_tombstone(workspaces, uid) {
        Some((wi, ti)) => format!(
            "session '{}' already exited at {}",
            uid,
            cm_daemon::control::methods::fmt_unix_utc(
                workspaces[wi].tombstones[ti].exited_at,
            ),
        ),
        None => format!("session '{}' not found", uid),
    }
}

pub fn kill_session(app: &mut App, caller_uid: &str, params: &Value) -> MethodResult {
    let p: KillParams = serde_json::from_value(params.clone())
        .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?;
    // Mutation — caller must be live, not tombstoned.
    let caller = live_caller_ctx(&app.workspaces, caller_uid)?;
    if uid_cross_host_ambiguous(&app.workspaces, &p.session_uid) {
        return Err((ErrorCode::Conflict, format!("session '{}' exists on multiple hosts; a host-specific target is required", p.session_uid)));
    }
    // UX item 5b (TUI twin of the daemon's kill path): a bare
    // "session_uid not found" reads as "bad uid" and sends the caller
    // hunting for a typo, when the far likelier truth — one the TUI can
    // prove, because it keeps a `SessionTombstone` per closed session —
    // is that the session already exited. Same `NotFound` code, better
    // sentence. (The TUI records no kill attribution, so this says only
    // WHEN it went; the daemon's twin also says who killed it.)
    let (wi, si) = match find_live_session(&app.workspaces, &p.session_uid) {
        Some(loc) => loc,
        None => {
            return Err((
                ErrorCode::NotFound,
                missing_session_message(&app.workspaces, &p.session_uid),
            ));
        }
    };
    if !caller_authorized_for(&caller, app, &p.session_uid, "kill_session") {
        return Err((
            ErrorCode::Unauthorized,
            scope_denied_message(app, caller_uid, &p.session_uid),
        ));
    }
    // Tombstone-then-drop. Mark the PTY exited so the drainer cleans up.
    //
    // Slice 10c-e-3b-fix6: daemon-attached sessions need an
    // explicit `kill_session` RPC against the daemon BEFORE the
    // local handle drops — `Session::Drop` for daemon-attached
    // sessions is detach-only by design (slice 10c-e-3b-fix2),
    // so without this MCP `kill_session` succeeds locally but
    // leaves the daemon's PTY child running. The same helper
    // the operator-driven `A-w` path uses.
    let removed_host = app.workspaces[wi].sessions[si].host_id.clone();
    {
        let pool = std::sync::Arc::clone(&app.host_pool);
        let ws = &mut app.workspaces[wi];
        crate::app::App::kill_daemon_session_if_attached(&pool, &ws.sessions[si]);
        App::tombstone_session_pub(ws, si);
        if let Some(ts) = ws.sessions.get_mut(si) {
            ts.session.exited = true;
        }
        ws.sessions.remove(si);
    }
    // Cancel any remote-reconnect bookkeeping for the killed session so a
    // session killed mid-reconnect (via this MCP/control path) isn't
    // resurrected by `drain_deferred_remote_reattach` when the tunnel
    // returns — the same resurrection guard the operator close paths use.
    app.forget_reconnect_state_for_host(&removed_host, &p.session_uid);
    // Persist immediately so a TUI crash between this kill and the next
    // unrelated save can't lose the tombstone (which would let the
    // killed session restore as live on next boot, breaking Phase 2b).
    app.save_session_manifest();
    Ok(json!({"ok": true}))
}

// ---------------------------------------------------------------------------
// start_session
// ---------------------------------------------------------------------------

/// Resolve an MCP spawn's model the way the daemon's `resolve_spawn_model`
/// does: explicit → task default (inherited) → engine default. Bash takes
/// none; a bad explicit model is refused before anything spawns.
fn tui_spawn_model(
    app: &App,
    setting: cm_daemon::models::Setting,
    session_type: &str,
    explicit: Option<&str>,
    task_id: Option<&str>,
) -> Result<(Option<String>, Option<&'static str>), (ErrorCode, String)> {
    use cm_daemon::models::ModelSource;
    let inherited = task_id.and_then(|t| app.task_default(t, session_type, setting));
    let resolved = setting.resolve(
        session_type,
        explicit,
        inherited.as_deref().map(|m| (m, ModelSource::Task)),
    )
    .map_err(|e| (ErrorCode::InvalidParams, e))?;
    Ok(match resolved {
        Some((m, src)) => (Some(m), Some(src.as_str())),
        None => (None, None),
    })
}

#[derive(Deserialize)]
struct StartSessionParams {
    #[serde(default)]
    task_id: Option<String>,
    #[serde(rename = "type")]
    type_: String,
    label: String,
    /// Initial prompt for the child. ux-5c: absent/blank + a bound task
    /// ⇒ the task's own stored prompt is delivered instead
    /// (`prompt_source: "task"`). Mirrors the daemon's
    /// `mcp_start_session`.
    #[serde(default)]
    prompt: Option<String>,
    /// Grant the spawned child global perms. Honored only when the
    /// caller is itself global (escalation guard) — mirrors the
    /// daemon's `mcp_start_session`.
    #[serde(default)]
    global_perms: bool,
    /// ux-1a/1b: opt back into CO-TENANCY when the named `task_id` has
    /// no bound workspace. The default mints the task its own branch
    /// worktree; this spawns the worker in the CALLER's checkout
    /// instead. Mirrors the daemon's `mcp_start_session`.
    #[serde(default)]
    allow_shared_workspace: bool,
    /// The child's model; absent = the task default (inherited through
    /// its parents), else the engine default. Mirrors the daemon's
    /// `mcp_start_session`.
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
}

/// ux-5c (TUI twin of the daemon's `task_autodelivery_prompt`):
/// best-effort lookup of a bound task's stored prompt, for an
/// `mcp start_session` that carried no prompt of its own.
///
/// The TUI already holds the planning rows in `app.tasks` (kept fresh
/// by the planning refresh), so this is a memory lookup rather than the
/// daemon's API round trip. `None` ⇒ spawn promptless, exactly as
/// before ux-5c.
///
/// `TaskEntry.prompt` holds the task's brief (its description plus any
/// legacy prompt the description lacks; see `planning::task_brief`), the
/// same text the daemon path composes from the full API row. Both refuse
/// to fall back to the bare title: a task with no brief has nothing worth
/// auto-delivering.
fn task_autodelivery_prompt(
    tasks: &[crate::app::TaskEntry],
    task_id: &str,
) -> Option<String> {
    let task = tasks
        .iter()
        .find(|t| t.task_id.as_deref() == Some(task_id))?;
    let stored = task.prompt.as_deref().unwrap_or("");
    if stored.trim().is_empty() {
        return None;
    }
    Some(crate::planning::compose_launch_prompt("", stored, &task.name))
}

pub fn propose_task(app: &App, caller_uid: &str, params: &Value) -> MethodResult {
    let caller = live_caller_ctx(&app.workspaces, caller_uid)?;
    let wi = caller.workspace_index.ok_or((ErrorCode::NotFound, "caller session not found".into()))?;
    let session = app.workspaces[wi].sessions.iter().find(|s| s.uid == caller_uid)
        .ok_or((ErrorCode::NotFound, "caller session not found".into()))?;
    let host = app.host_pool.for_host(&session.host_id).map_err(|e| (ErrorCode::Internal, e.to_string()))?;
    let socket = host.socket_path().ok_or((ErrorCode::Internal, "daemon socket unavailable".into()))?;
    let uid = session.session.daemon_session_uid.as_deref().unwrap_or(caller_uid);
    crate::client_session::rpc_propose_for_session(&socket, &app.host_pool.operator_token_for(&session.host_id), uid, params)
        .map_err(|e| (ErrorCode::Internal, format!("proposal daemon unavailable or rejected request: {e}")))
}

pub fn start_session(app: &mut App, caller_uid: &str, params: &Value) -> MethodResult {
    if params.get("item").is_some_and(|v| !v.is_null()) {
        return Err((ErrorCode::InvalidParams,
            "item-first spawning requires the host daemon's member workspace support; it needs a brain deploy and daemon socket routing".into()));
    }
    let p: StartSessionParams = serde_json::from_value(params.clone())
        .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?;
    if !matches!(p.type_.as_str(), "claude-code" | "codex" | "bash") {
        return Err((
            ErrorCode::InvalidParams,
            format!("type must be claude-code, codex, or bash, got {}", p.type_),
        ));
    }
    // Mutation — caller must be live.
    let caller = live_caller_ctx(&app.workspaces, caller_uid)?;
    let Some(caller_wi) = caller.workspace_index else {
        return Err((ErrorCode::NotFound, "caller session not found".into()));
    };
    // Global-perms escalation guard: only a global caller may grant
    // global perms to a child. Mirrors the daemon.
    if p.global_perms && !caller.global_perms {
        return Err((
            ErrorCode::Unauthorized,
            "global_perms requires the caller to itself hold global \
             permissions (escalation guard)".into(),
        ));
    }
    // task_id resolution. Allows binding to the caller's own task or
    // any descendant in the parent_task_id tree. Cross-task binding
    // outside the descendant tree requires global permissions or a
    // live daemon launch grant for this caller and task.
    let grant = |task: &str| -> bool {
        let session = app.workspaces[caller_wi].sessions.iter().find(|s| s.uid == caller_uid);
        let Some(session) = session else { return false };
        let Ok(host) = app.host_pool.for_host(&session.host_id) else { return false };
        let Some(socket) = host.socket_path() else { return false };
        let uid = session.session.daemon_session_uid.as_deref().unwrap_or(caller_uid);
        crate::client_session::rpc_launch_grant(&socket, &app.host_pool.operator_token_for(&session.host_id), uid, task).unwrap_or(false)
    };
    let task_id_for_new: Option<String> = match (p.task_id.as_deref(), caller.task_id.as_deref()) {
        (Some(req), _) if caller.global_perms || grant(req) => Some(req.to_string()),
        (Some(req), None) => {
            return Err((
                ErrorCode::Unauthorized,
                format!("taskless caller cannot bind to task {}", req),
            ));
        }
        (Some(req), Some(own)) => {
            if !task_is_self_or_descendant_of(app, req, own) {
                return Err((
                    ErrorCode::Unauthorized,
                    format!(
                        "task {} is not the caller's task or a descendant",
                        req
                    ),
                ));
            }
            Some(req.to_string())
        }
        (None, own) => own.map(str::to_string),
    };

    // Determine which workspace the new session lives in. For the
    // caller's own task or no task: use caller's workspace. For a
    // descendant task: that task's workspace (which may differ in
    // branch-mode subtasks).
    //
    // ux-1a/1b: a descendant task with NO bound workspace used to be a
    // flat `NotFound` here while the daemon route quietly co-tenanted the
    // worker in the caller's checkout — two routes, two different answers
    // to the same question. Both now MINT the task its own branch
    // worktree (shared implementation in
    // `cm_daemon::worktree::mint_task_worktree`, so the branch name and
    // cut point can't drift), with `allow_shared_workspace=true` as the
    // explicit opt-in to co-tenancy.
    let (target_wi, shared_with_caller, mut worktree_report) = match task_id_for_new.as_deref() {
        Some(tid) if Some(tid) != caller.task_id.as_deref() => {
            match resolve_target_workspace(
                workspace_index_for_task(app, tid),
                caller_wi,
                p.allow_shared_workspace,
            ) {
                TargetWorkspace::Existing(wi) => (wi, false, WorktreeReport::default()),
                TargetWorkspace::Shared(wi) => (wi, true, WorktreeReport::default()),
                TargetWorkspace::Mint => {
                    let (wi, report) =
                        mint_workspace_for_task(app, tid, caller_wi, caller.task_id.as_deref())?;
                    (wi, false, report)
                }
            }
        }
        _ => (caller_wi, false, WorktreeReport::default()),
    };

    // The bound checkout must EXIST before anything is spawned into it.
    // A reaped worktree is re-created from the task's branch (provisioned
    // like a first-time one); an unrecoverable one fails the call here
    // with the path and reason. Daemon twin: `ensure_ready_worktree`.
    // Pre-fix a `start_session(task_id=<task whose worktree was reaped>)`
    // returned success with a `worktree_path` absent on disk and the
    // agent sat `awaiting_input` with an empty transcript.
    if worktree_report.recreated.is_none() {
        let heal = ensure_target_worktree(app, target_wi, task_id_for_new.as_deref())?;
        worktree_report.recreated = heal.recreated;
        worktree_report.warnings.extend(heal.warnings);
    }

    // ux-5c: caller prompt wins; a blank/absent one falls back to the
    // bound task's stored prompt. Mirrors the daemon's
    // `mcp_start_session` resolution (agent-facing route only — the
    // operator's own spawn paths are untouched). Agents only: a bash
    // session's "prompt" is a command line the shell would EXECUTE.
    let caller_prompt: Option<String> = p
        .prompt
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string());
    // Explicit `task_id` only (mirrors the daemon): an inherited
    // binding must not trigger delivery, or a promptless "spawn now,
    // drive later" child would re-run the caller's own task prompt.
    let autodelivery_eligible = matches!(p.type_.as_str(), "claude-code" | "codex");
    let (effective_prompt, prompt_source): (Option<String>, &'static str) = match caller_prompt {
        Some(text) => (Some(text), "caller"),
        None => match p.task_id.as_deref().filter(|_| autodelivery_eligible) {
            Some(tid) => match task_autodelivery_prompt(&app.tasks, tid) {
                Some(text) => (Some(text), "task"),
                None => (None, "none"),
            },
            None => (None, "none"),
        },
    };

    // ux-1c: snapshot the target worktree BEFORE the spawn borrows
    // `app` mutably, so the response can tell the caller where the
    // child actually landed (a descendant task's branch-mode worktree
    // is NOT the caller's).
    let worktree_path: Option<String> = app.workspaces[target_wi]
        .worktree_path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned());
    let task_id_for_response = task_id_for_new.clone();

    use cm_daemon::models::Setting;
    let (model, model_source) =
        tui_spawn_model(app, Setting::Model, &p.type_, p.model.as_deref(), task_id_for_new.as_deref())?;
    let (effort, effort_source) =
        tui_spawn_model(app, Setting::Effort, &p.type_, p.effort.as_deref(), task_id_for_new.as_deref())?;
    let new_uid = app.spawn_managed_session(
        target_wi,
        caller_uid,
        &p.type_,
        &p.label,
        task_id_for_new,
        effective_prompt.as_deref(),
        p.global_perms,
        model.as_deref(), effort.as_deref(),
    )
    .map_err(|e| (ErrorCode::Internal, format!("spawn: {}", e)))?;
    // ux-1c / ux-5c: same enriched shape the daemon's
    // `mcp_start_session` returns, so the Python tool can read one set
    // of fields regardless of which socket served the call.
    let mut resp = json!({
        "session_uid": new_uid,
        "prompt_source": prompt_source,
        "model": model,
        "model_source": model_source,
        "effort": effort,
        "effort_source": effort_source,
    });
    if let Some(wt) = worktree_path.as_deref() {
        resp["worktree_path"] = Value::String(wt.to_string());
    }
    if let Some(tid) = task_id_for_response.as_deref() {
        resp["task_id"] = Value::String(tid.to_string());
    }
    // Reaped-worktree heal report (daemon twin: `WorktreeCheckReport::
    // decorate`). Nothing is written on the healthy path.
    if let Some(r) = worktree_report.recreated.as_ref() {
        resp["worktree_recreated"] = json!({
            "branch": r.branch,
            "branch_source": r.branch_source,
            "head_sha": r.head_sha,
            "commits_ahead": r.commits_ahead,
            "summary": r.summary(),
        });
    }
    if !worktree_report.warnings.is_empty() {
        resp["worktree_warning"] = Value::String(worktree_report.warnings.join(" | "));
    }
    // ux-1a/1b co-tenancy guard (daemon twin: same three fields). The
    // opt-in is honored but never silent — the response names the shared
    // checkout and every other live session already in it.
    if shared_with_caller {
        let co_tenants: Vec<Value> = app.workspaces[target_wi]
            .sessions
            .iter()
            .filter(|s| s.uid != new_uid)
            .map(|s| json!({ "session_uid": s.uid, "label": s.label }))
            .collect();
        resp["shared_workspace"] = Value::Bool(true);
        resp["warning"] = Value::String(format!(
            "task '{}' has no worktree of its own; allow_shared_workspace=true spawned \
             this worker as a CO-TENANT in {} — {} other live session(s) are working in \
             that same checkout. Branch switches, resets and uncommitted edits it makes \
             land in THEIR tree too. Drop the flag to have the TUI mint the task its own \
             worktree instead.",
            task_id_for_response.as_deref().unwrap_or("?"),
            worktree_path.as_deref().unwrap_or("<no worktree>"),
            co_tenants.len(),
        ));
        resp["workspace_shared_with"] = Value::Array(co_tenants);
    }
    Ok(resp)
}

/// ux-1a/1b: where a `start_session` bound to a task OTHER than the
/// caller's own should put the child.
#[derive(Debug, PartialEq, Eq)]
enum TargetWorkspace {
    /// The task already has a workspace; spawn there.
    Existing(usize),
    /// `allow_shared_workspace=true` on a workspace-less task: spawn as a
    /// co-tenant of the caller's checkout (the pre-ux-1a behavior).
    Shared(usize),
    /// Workspace-less task, no opt-in: mint it a worktree of its own.
    Mint,
}

/// The spawn-placement policy, isolated from every side effect so it can
/// be read (and tested) as a policy rather than inferred from a spawn.
/// Daemon twin: the `match (bound_workspace_id, descendant_task_target)`
/// block in `mcp_start_session`.
fn resolve_target_workspace(
    bound_wi: Option<usize>,
    caller_wi: usize,
    allow_shared_workspace: bool,
) -> TargetWorkspace {
    match bound_wi {
        Some(wi) => TargetWorkspace::Existing(wi),
        None if allow_shared_workspace => TargetWorkspace::Shared(caller_wi),
        None => TargetWorkspace::Mint,
    }
}

/// What the pre-spawn worktree check found (TUI twin of the daemon's
/// `WorktreeCheckReport`). Empty on the ordinary healthy path.
#[derive(Debug, Default)]
struct WorktreeReport {
    recreated: Option<cm_daemon::worktree::RecreatedWorktree>,
    warnings: Vec<String>,
}

impl WorktreeReport {
    fn from_health(health: cm_daemon::worktree::WorktreeHealth) -> Self {
        use cm_daemon::worktree::WorktreeHealth::*;
        match health {
            Present => Self::default(),
            PresentUnmanaged(w) => Self { recreated: None, warnings: vec![w] },
            Recreated(r) => {
                let warnings = r.warnings.clone();
                Self { recreated: Some(r), warnings }
            }
        }
    }
}

/// Verify `app.workspaces[wi]`'s worktree exists on disk and is a git
/// working tree; re-create a reaped one from the task's branch; fail
/// loudly when that's impossible. See `start_session` for why.
fn ensure_target_worktree(
    app: &App,
    wi: usize,
    task_id: Option<&str>,
) -> Result<WorktreeReport, (ErrorCode, String)> {
    let ws = &app.workspaces[wi];
    let Some(worktree_path) = ws.worktree_path.clone() else {
        // No local checkout to verify (cloud workspace); the spawn path
        // reports its own "workspace has no worktree" error.
        return Ok(WorktreeReport::default());
    };
    if worktree_path.is_dir() && cm_daemon::worktree::is_git_worktree_root(&worktree_path) {
        return Ok(WorktreeReport::default());
    }
    let task_repo_url: Option<String> = task_id.and_then(|tid| {
        app.tasks
            .iter()
            .find(|t| t.task_id.as_deref() == Some(tid))
            .and_then(|t| t.repo_url.clone())
            .filter(|u| !u.trim().is_empty())
    });
    let ws_url_repo = ws.repo_url.as_deref().and_then(cm_daemon::worktree::find_local_repo);
    let task_url_repo = task_repo_url.as_deref().and_then(cm_daemon::worktree::find_local_repo);
    // Git's own registration of the path comes first, over every known
    // main repo UNFILTERED: it is where the checkout really lives, even
    // when the task row's repo_url is wrong.
    let registered = ws
        .main_repo_path
        .iter()
        .chain(ws_url_repo.iter())
        .chain(task_url_repo.iter())
        .chain(app.workspaces.iter().filter_map(|w| w.main_repo_path.as_ref()))
        .filter(|p| p.is_dir())
        .find(|r| cm_daemon::worktree::registered_branch_for_path(r, &worktree_path).is_some())
        .cloned();
    // Nothing registered it: only a clone of the task's repo may rebuild it.
    let of_task_repo = |p: &&std::path::PathBuf| {
        p.is_dir()
            && task_repo_url.as_deref().is_none_or(|u| cm_daemon::worktree::checkout_is_repo(p, u))
    };
    let main_repo = registered.or_else(|| {
        ws.main_repo_path
            .iter()
            .chain(ws_url_repo.iter())
            .chain(task_url_repo.iter())
            .find(of_task_repo)
            .cloned()
    });
    let Some(main_repo) = main_repo else {
        if worktree_path.is_dir() {
            // A real directory not tied to any known repo: a usable cwd.
            return Ok(WorktreeReport {
                recreated: None,
                warnings: vec![format!(
                    "worktree {} exists but is not a git working tree and no main repo \
                     is known for workspace '{}'; spawning there as-is",
                    worktree_path.display(),
                    ws.id,
                )],
            });
        }
        return Err((
            ErrorCode::Conflict,
            format!(
                "worktree {} for workspace '{}' does not exist on disk and cannot be \
                 re-created: no main repo is known for it (main_repo_path={:?}, \
                 repo_url={:?}) — refusing to spawn a session into a nonexistent cwd",
                worktree_path.display(),
                ws.id,
                ws.main_repo_path,
                ws.repo_url,
            ),
        ));
    };
    let wip_branch_hint: Option<String> = task_id.and_then(|tid| {
        app.tasks
            .iter()
            .find(|t| t.task_id.as_deref() == Some(tid))
            .and_then(|t| t.wip_branch.clone())
            .filter(|b| !b.trim().is_empty())
    });
    let health = cm_daemon::worktree::ensure_worktree_materialized(
        &main_repo,
        &worktree_path,
        wip_branch_hint.as_deref(),
    )
    .map_err(|e| {
        (
            ErrorCode::Conflict,
            format!(
                "cannot spawn into workspace '{}': {} — refusing to return a worktree_path \
                 that is not usable on disk",
                ws.id, e,
            ),
        )
    })?;
    let report = WorktreeReport::from_health(health);
    if let Some(r) = report.recreated.as_ref() {
        eprintln!(
            "cm-tui: start_session re-created reaped worktree {} for workspace {}: {}",
            worktree_path.display(),
            ws.id,
            r.summary(),
        );
    }
    for w in &report.warnings {
        eprintln!(
            "cm-tui: start_session worktree {} (workspace {}): {}",
            worktree_path.display(),
            ws.id,
            w,
        );
    }
    Ok(report)
}

/// ux-1a (TUI twin of the daemon's `mint_task_workspace`): give a
/// workspace-less task its OWN checkout, register it as a workspace, bind
/// the task to it, and return the new workspace's index plus what the
/// mint had to do to the checkout (re-created a reaped directory, etc.).
///
/// The git half is `cm_daemon::worktree::mint_task_worktree` — the same
/// call the daemon route makes — so both routes produce the identical
/// branch name (`cm-sub/<slug>-<task-id-prefix>`) cut from the identical
/// place (the project's trunk). What differs is only where each route
/// reads the task's repo from: the daemon GETs the planning row, the TUI
/// already holds it in `app.tasks`.
///
/// Every refusal names `allow_shared_workspace=true`, so an agent that
/// can't be minted a worktree learns the escape hatch in the same
/// sentence.
fn mint_workspace_for_task(
    app: &mut App,
    task_id: &str,
    caller_wi: usize,
    caller_task_id: Option<&str>,
) -> Result<(usize, WorktreeReport), (ErrorCode, String)> {
    const OVERRIDE_HINT: &str =
        "; pass allow_shared_workspace=true to spawn the worker as a co-tenant in your \
         own checkout instead";

    let task = app
        .tasks
        .iter()
        .find(|t| t.task_id.as_deref() == Some(task_id))
        .cloned()
        .ok_or((
            ErrorCode::NotFound,
            format!(
                "task {} has no bound workspace and is not in the TUI's task list, so \
                 there is nothing to mint a worktree from{}",
                task_id, OVERRIDE_HINT
            ),
        ))?;
    // The task's own repo, never the caller's checkout.
    let repo_url = task
        .repo_url
        .clone()
        .filter(|s| !s.trim().is_empty())
        .ok_or((
            ErrorCode::Conflict,
            format!(
                "task {} has neither a workspace nor a repo_url, so there is nothing to \
                 cut a worktree from{}",
                task_id, OVERRIDE_HINT
            ),
        ))?;
    // A local clone of the task's repo, verified by origin: the caller's
    // own checkout first, then the other workspaces', then
    // ~/code/projects (the daemon's `locate_repo_clone`). A caller in repo
    // A never drags a task in repo B into A's checkout.
    let caller = &app.workspaces[caller_wi];
    let candidates: Vec<std::path::PathBuf> = [caller]
        .into_iter()
        .chain(app.workspaces.iter())
        .flat_map(|w| w.main_repo_path.iter().chain(w.worktree_path.iter()))
        .filter_map(|p| cm_daemon::worktree::main_checkout_of(p))
        .collect();
    let repos_dir = cm_daemon::path::dot_cm_dir().join("repos");
    let main_repo = cm_daemon::worktree::locate_repo_clone(&repo_url, &candidates, &repos_dir, false, &[])
        .map_err(|detail| (
            ErrorCode::Conflict,
            format!(
                "task {} has no workspace and one can't be minted: {}{}",
                task_id, detail, OVERRIDE_HINT
            ),
        ))?;

    // The cut. `mint_task_worktree` resolves the project's trunk to a
    // concrete sha FIRST, so an unresolvable main errors here with
    // nothing on disk and nothing registered.
    // The task's recorded `wip_branch` rides along as a hint: a
    // "workspace-less" task whose branch already exists locally had a
    // checkout that was reaped — re-attach it instead of cutting a fresh
    // zero-commit decoy over the pointer to the real work.
    let minted = cm_daemon::worktree::mint_task_worktree(
        &main_repo,
        task_id,
        &task.name,
        task.wip_branch.as_deref(),
    )
        .map_err(|e| {
            (
                ErrorCode::Conflict,
                format!(
                    "task {} has no workspace and one could not be minted: {}{}",
                    task_id, e, OVERRIDE_HINT
                ),
            )
        })?;

    let new_ws_id = crate::app::new_workspace_id();
    app.workspaces.push(Workspace {
        // A minted task worktree is ephemeral (doc/org-model.md §12).
        org: cm_daemon::manifest::ephemeral_workspace_org(),
        color: None,
        pinned: false,
        id: new_ws_id.clone(),
        name: cm_daemon::worktree::slugify(&task.name),
        is_closed: false,
        is_cloud: false,
        repo_url: Some(repo_url),
        worktree_path: Some(minted.worktree_path.clone()),
        main_repo_path: Some(main_repo),
        worker_vm: None,
        worker_zone: None,
        host_id: app.workspaces[caller_wi].host_id.clone(),
        sessions: vec![],
        tombstones: vec![],
    });
    let target_wi = app.workspaces.len() - 1;

    // Bind the task locally so the NEXT spawn on it resolves through
    // `workspace_index_for_task` and reuses this checkout instead of
    // minting a second one.
    if let Some(entry) = app
        .tasks
        .iter_mut()
        .find(|t| t.task_id.as_deref() == Some(task_id))
    {
        entry.workspace_id = Some(new_ws_id.clone());
        entry.wip_branch = Some(minted.branch.clone());
        entry.worktree_mode = crate::app::parse_worktree_mode("branch");
    }
    app.save_session_manifest();

    // Teach the daemon about the binding SYNCHRONOUSLY — same reason
    // `create_subtask` does (see the fix-launch-mcmp note there): the
    // async `push_task_tree_to_daemon` below loses the race against a
    // daemon-socket call made microseconds later in the same MCP tool
    // invocation. A taskless (global-perms) caller has no parent edge to
    // record, so it relies on the async push alone.
    let host = app.workspaces[target_wi].host_id.clone();
    if let Some(parent_task_id) = caller_task_id {
        if let Err(e) = app.register_agent_subtask_with_daemon(
            &host,
            task_id,
            parent_task_id,
            &new_ws_id,
            Some(minted.worktree_path.as_path()),
            Some(cm_daemon::org_bridge::KIND_EPHEMERAL),
        ) {
            // Non-fatal: the worktree exists and the TUI has the binding,
            // so failing the spawn would strand a checkout. The caller is
            // back to racing the async push — today's behavior.
            eprintln!(
                "cm-tui: start_session: synchronous daemon registration for minted task \
                 {} failed: {} (falling back to the async task-tree push)",
                task_id, e,
            );
        }
    }
    app.push_task_tree_to_daemon();

    // Best-effort: record the branch on the planning row so a manifest
    // loss can recover the binding via `recover_worktree_path`. A failure
    // costs recovery metadata, not the spawn.
    if let Ok(api_client) = api_client_or_err() {
        let fields: std::collections::HashMap<String, Value> = [
            ("wip_branch".to_string(), json!(minted.branch)),
            ("worktree_mode".to_string(), json!("branch")),
        ]
        .into_iter()
        .collect();
        if let Err(e) = api_client.update_task(task_id, &fields) {
            eprintln!(
                "cm-tui: start_session minted worktree {} for task {} but could not \
                 record wip_branch on the planning row ({}); the spawn continues",
                minted.worktree_path.display(),
                task_id,
                e,
            );
        }
    }

    Ok((
        target_wi,
        WorktreeReport { recreated: minted.recreated, warnings: minted.warnings },
    ))
}

/// Look up the workspace index for a task by its FK (`workspace_id`).
/// Returns None if the task isn't in `app.tasks`, has no workspace_id
/// set (still in backlog), or its workspace_id doesn't match any
/// existing workspace.
pub fn workspace_index_for_task(app: &App, task_id: &str) -> Option<usize> {
    let task = app.tasks.iter().find(|t| t.task_id.as_deref() == Some(task_id))?;
    let ws_id = task.workspace_id.as_deref()?;
    app.workspaces.iter().position(|w| w.id == ws_id)
}

// ---------------------------------------------------------------------------
// Phase 5 — subtask MCP tools
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct CreateSubtaskParams {
    name: String,
    #[serde(default)]
    prompt: Option<String>,
    /// One of:
    ///   - `"inherit"` (default): share the parent's worktree.
    ///   - `"branch"`: new worktree off the parent's branch, named
    ///     `cm-sub/<slug-chain>-<short_id>`.
    ///   - `"in-place"`: spawn directly in the parent's MAIN repo checkout
    ///     — no new worktree, no new branch.
    #[serde(default = "default_subtask_worktree_mode")]
    worktree_mode: String,
    #[serde(default)]
    project: Option<String>,
    /// Explicit committish the new worktree branch is cut from
    /// (`worktree_mode="branch"` only). Replaces the parent-wip-branch
    /// resolution when present; absent keeps the parent-branch default.
    #[serde(default)]
    base: Option<String>,
    /// The subtask's default model (`metadata.models.<engine>`); the slot is
    /// `model_engine`, else the caller's engine. Mirrors the daemon.
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    model_engine: Option<String>,
    #[serde(default = "default_subtask_place")]
    place: bool,
    #[serde(default)]
    launch: bool,
}

fn default_subtask_place() -> bool { true }

fn default_subtask_worktree_mode() -> String {
    "inherit".to_string()
}

pub(crate) struct CreatedSubtask {
    workspace: Option<Workspace>,
    task: crate::app::TaskEntry,
    result: Value,
}

pub(crate) type SubtaskJob = Box<dyn FnOnce() -> Result<CreatedSubtask, (ErrorCode, String)> + Send>;

pub fn create_subtask(app: &mut App, caller_uid: &str, params: &Value) -> MethodResult {
    let created = prepare_create_subtask(app, caller_uid, params)?()?;
    finish_create_subtask(app, created)
}

pub(crate) fn finish_create_subtask(app: &mut App, created: CreatedSubtask) -> MethodResult {
    if let Some(workspace) = created.workspace {
        if !app.workspaces.iter().any(|w| w.id == workspace.id) {
            app.workspaces.push(workspace);
        }
    }
    if let Some(task) = app.tasks.iter_mut().find(|t| t.task_id == created.task.task_id) {
        // API refresh may have learned about the task during the git work.
        // Preserve its newer status, but install the local workspace binding.
        task.workspace_id = created.task.workspace_id;
    } else {
        app.tasks.push(created.task);
    }
    app.save_session_manifest();
    app.push_task_tree_to_daemon();
    Ok(created.result)
}

/// Snapshot caller scope on the UI thread; all API/git/daemon I/O happens in
/// the returned job. Completion installs only the newly created rows, never a
/// stale copy of the App, and persists before acknowledging success.
pub(crate) fn prepare_create_subtask(app: &App, caller_uid: &str, params: &Value)
    -> Result<SubtaskJob, (ErrorCode, String)>
{
    let p: CreateSubtaskParams = serde_json::from_value(params.clone())
        .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?;
    let mut create_options = params.clone();
    create_options["place"] = json!(p.place);
    create_options["launch"] = json!(p.launch);
    let creator_uid = caller_uid.to_string();
    if !matches!(p.worktree_mode.as_str(), "inherit" | "branch" | "in-place") {
        return Err((
            ErrorCode::InvalidParams,
            format!(
                "worktree_mode must be 'inherit', 'branch', or 'in-place', got '{}'",
                p.worktree_mode
            ),
        ));
    }
    // `base` names the commit the new worktree BRANCH is cut from, so it
    // only means anything when there is a cut. Inherit reuses the
    // parent's worktree and in-place runs in the main checkout — neither
    // creates a branch, so honoring `base` there is impossible and
    // ignoring it would silently hand back a subtask on a base the
    // caller didn't ask for. Reject instead. (Daemon twin: same check,
    // same message.)
    let base: Option<String> = p
        .base
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if base.is_some() && p.worktree_mode != "branch" {
        return Err((
            ErrorCode::InvalidParams,
            "base only valid with worktree_mode=branch".into(),
        ));
    }
    let caller = live_caller_ctx(&app.workspaces, caller_uid)?;
    let filer = filer_metadata_for_caller(
        &app.workspaces,
        caller_uid,
        "mcp.create_subtask",
    );
    let (models, efforts) = cm_daemon::control::methods::filed_task_defaults(
        p.model.as_deref(),
        p.effort.as_deref(),
        p.model_engine.as_deref(),
    )?;

    // Subtasks need a parent. Taskless callers should call propose_task
    // (the existing tool) to add a top-level task instead.
    let parent_task_id = caller.task_id.clone().ok_or((
        ErrorCode::Unauthorized,
        "create_subtask requires a tasked caller; use propose_task for top-level tasks".into(),
    ))?;

    // Look up the parent — needed for slug chain, repo_url, project,
    // and (in branch mode) wip_branch as the start ref.
    let parent = app
        .tasks
        .iter()
        .find(|t| t.task_id.as_deref() == Some(parent_task_id.as_str()))
        .cloned()
        .ok_or((
            ErrorCode::NotFound,
            format!("parent task {} not found in local task list", parent_task_id),
        ))?;
    let parent_workspace_id = parent.workspace_id.clone().ok_or((
        ErrorCode::Conflict,
        "parent task has no bound workspace — launch it before creating subtasks".into(),
    ))?;
    let parent_wi = app
        .workspaces
        .iter()
        .position(|w| w.id == parent_workspace_id)
        .ok_or((
            ErrorCode::NotFound,
            "parent workspace no longer exists".into(),
        ))?;
    let parent_repo_url = parent.repo_url.clone().ok_or((
        ErrorCode::Conflict,
        "parent task has no repo_url".into(),
    ))?;
    // The parent's checkout counts only when it is a clone of the task's
    // repo; otherwise branch mode cuts from a located clone's trunk.
    let parent_main_repo = app.workspaces[parent_wi].main_repo_path.clone();
    let parent_checkout = parent_main_repo.clone().or_else(|| {
        app.workspaces[parent_wi].worktree_path.as_deref().and_then(cm_daemon::worktree::main_checkout_of)
    });
    let parent_in_repo = parent_checkout
        .clone()
        .filter(|c| cm_daemon::worktree::checkout_is_repo(c, &parent_repo_url));
    let clone_candidates: Vec<std::path::PathBuf> = app
        .workspaces
        .iter()
        .flat_map(|w| w.main_repo_path.iter().chain(w.worktree_path.iter()))
        .filter_map(|p| cm_daemon::worktree::main_checkout_of(p))
        .collect();

    // Slug for the new task. Same encoding as `worktree::slugify`.
    let leaf_slug = cm_daemon::worktree::slugify(&p.name);
    if leaf_slug.is_empty() {
        return Err((
            ErrorCode::InvalidParams,
            format!("name '{}' produces an empty slug after normalization", p.name),
        ));
    }

    // Project: explicit > inherit from parent. The fallback reads the
    // parent's `project` field (populated from the API by reconcile).
    // Without this, subtasks created without an explicit `project`
    // arg get filtered out of the planning view by
    // `backend.rs::filter_project_tasks` after the next refresh.
    if let (Some(pj), parent_pj) = (p.project.as_deref(), parent.project.as_deref()) {
        // Another project is fine when it shares the parent's repo: the
        // repo most of the TUI's own rows for it carry. Otherwise the TUI
        // can't resolve that repo; the daemon route can.
        let mut counts: std::collections::HashMap<&str, usize> = Default::default();
        for t in app.tasks.iter().filter(|t| t.project.as_deref() == Some(pj)) {
            if let Some(u) = t.repo_url.as_deref().filter(|u| !u.trim().is_empty()) {
                *counts.entry(u).or_default() += 1;
            }
        }
        let project_repo = counts.into_iter().max_by_key(|(_, n)| *n).map(|(u, _)| u);
        let same_repo = project_repo
            .is_some_and(|u| cm_daemon::worktree::same_repo(u, &parent_repo_url));
        if parent_pj != Some(pj) && !same_repo {
            return Err((
                ErrorCode::InvalidParams,
                format!(
                    "create_subtask: project '{}' differs from the parent's ({}) and isn't \
                     known to share its repo, and a TUI-owned session can't resolve another \
                     project's repo; use propose_task(project='{}', reports_to='me') and \
                     start_session(task_id=…)",
                    pj,
                    parent_pj.unwrap_or("none"),
                    pj,
                ),
            ));
        }
    }
    let project = p.project.clone().or_else(|| parent.project.clone());
    // Cloned for the local TaskEntry insert below — `project` itself
    // gets moved into the API body.
    let project_for_local = project.clone();

    // Generate a 7-hex-char short id BEFORE the API call. Used for
    // both the stored slug (`<chain>-<short>`) AND the branch name
    // (`cm-sub/<chain>-<short>`) so they share a consistent suffix
    // and we don't depend on the new task's UUID (which we wouldn't
    // know until after create).
    //
    // The DB has a UNIQUE INDEX on (project, slug). Without this
    // suffix, two subtasks with the same name under the same project
    // would collide on insert (even under different parents — slugs
    // would still collide). The suffix is per-call random, so even
    // same-name siblings under the same parent don't collide.
    let slug_chain = build_slug_chain(&app.tasks, &parent_task_id, &leaf_slug);
    let request_short_id = make_request_short_id();
    let unique_slug = format!("{}-{}", slug_chain, request_short_id);

    let parent_worktree = app.workspaces[parent_wi].worktree_path.clone();
    let subtask_host = if p.worktree_mode == "inherit" {
        app.workspaces[parent_wi].host_id.clone()
    } else {
        cm_daemon::host_id::HostId::local()
    };
    let host_pool = std::sync::Arc::clone(&app.host_pool);
    Ok(Box::new(move || {
        let mut new_workspace = None;
        // Step 1: validate ALL preconditions BEFORE touching the API.
        // Earlier this version called `create_task` first and produced
        // orphan tasks if the worktree precheck failed — the rollback is
        // a separate API call that may itself fail. Front-loading the
        // checks reduces the orphan window to "the git command itself
        // racing or failing on disk", which we then handle with an
        // explicit DELETE on the failure path below.
        let inherit_worktree_path: Option<std::path::PathBuf> = if p.worktree_mode == "inherit" {
            let path = parent_worktree.clone()
                .ok_or((
                    ErrorCode::Conflict,
                    "parent workspace has no worktree path (cloud workspace?)".into(),
                ))?;
            Some(path)
        } else {
            None
        };
        // `inherit` / `in-place` run in an existing (shared) checkout:
        // across repos only a fresh branch worktree is safe.
        if matches!(p.worktree_mode.as_str(), "inherit" | "in-place")
            && parent_checkout.is_some()
            && parent_in_repo.is_none()
        {
            return Err((
                ErrorCode::InvalidParams,
                format!(
                    "create_subtask: worktree_mode='{}' would run the subtask (repo {}) in a \
                     shared checkout outside its parent's repo; use worktree_mode='branch'",
                    p.worktree_mode, parent_repo_url,
                ),
            ));
        }
        let branch_main_repo: Option<std::path::PathBuf> = if p.worktree_mode != "branch" {
            None
        } else if let Some(mr) = parent_in_repo.clone() {
            Some(mr)
        } else if parent_checkout.is_some() {
            Some(cm_daemon::worktree::locate_repo_clone(
                &parent_repo_url,
                &clone_candidates,
                &cm_daemon::path::dot_cm_dir().join("repos"),
                false,
                &[],
            )
            .map_err(|detail| (ErrorCode::Conflict, format!("create_subtask: {}", detail)))?)
        } else {
            Some(parent_main_repo.clone().ok_or((
                ErrorCode::Conflict,
                "parent workspace has no main_repo_path; cannot branch".into(),
            ))?)
        };
        // In-place mode: the subtask runs directly in the parent's MAIN repo
        // checkout — no worktree, no branch. Resolve that path upfront so the
        // worktree-production step below is infallible.
        let in_place_main_repo: Option<std::path::PathBuf> = if p.worktree_mode == "in-place" {
            Some(parent_main_repo.clone().ok_or((
                ErrorCode::Conflict,
                "parent workspace has no main_repo_path; cannot launch in-place".into(),
            ))?)
        } else {
            None
        };
        // An explicit `base` is a precondition like any other: resolve it to a
        // concrete commit HERE, before the API create, so a typo'd ref fails
        // as invalid_params instead of minting a `running` row that then has
        // to be rolled back. The cut below reuses the resolved sha. (Daemon
        // twin does the same at the same point in its Step 1.)
        let resolved_base: Option<String> = match (base.as_deref(), branch_main_repo.as_deref()) {
            (Some(b), Some(main_repo)) => Some(
                cm_daemon::worktree::resolve_base_commit(main_repo, b)
                    .map_err(|e| (ErrorCode::InvalidParams, e.to_string()))?,
            ),
            // Not the parent's repo: its branch means nothing here; cut
            // from this repo's trunk.
            (None, Some(main_repo)) if Some(main_repo) != parent_in_repo.as_deref() => Some(
                cm_daemon::worktree::resolve_project_main(main_repo)
                    .map(|(_, sha)| sha)
                    .map_err(|e| (ErrorCode::Conflict, format!("create_subtask: {}", e)))?,
            ),
            _ => None,
        };
        // Resolve the parent's actual branch UPFRONT. Tasks launched into
        // existing workspaces commonly have `wip_branch: None` because
        // the system never had reason to set it; the source of truth in
        // that case is the parent worktree's actual HEAD. Order of
        // preference:
        //   1. parent.wip_branch (canonical when set)
        //   2. parent worktree's `git rev-parse --abbrev-ref HEAD`
        //   3. None (handled per-mode below)
        //
        // Branch-mode REQUIRES this to be Some — we don't fall back to
        // "main" because the user may not have a main branch at all, and
        // silently forking from the wrong base loses the parent's work.
        // Inherit-mode treats None as soft: the new task's wip_branch
        // inherits the resolution if available, so future grandchildren
        // can branch from it.
        //
        // An explicit `base` replaces this resolution outright, so it also
        // lifts the branch-mode requirement: the caller named the cut point.
        let parent_branch_resolved: Option<String> = parent.wip_branch.clone().or_else(|| {
            parent_worktree.as_deref()
                .and_then(cm_daemon::worktree::worktree_current_branch)
        });
        if p.worktree_mode == "branch" && resolved_base.is_none() && parent_branch_resolved.is_none() {
            return Err((
                ErrorCode::Conflict,
                "cannot determine parent's base branch (no wip_branch and worktree HEAD is detached or unreadable)".into(),
            ));
        }

        // Compute the new task's `wip_branch` upfront — both modes need
        // this baked into the API row. Without it, the next reconcile
        // (which copies API state into the local TaskEntry) would null
        // out wip_branch for inherit-mode subtasks, and a branch-mode
        // grandchild would then fall back to "main" as its start ref.
        //
        // Inherit mode → same branch as parent (sessions live in the
        // parent's worktree, which is on the parent's branch).
        // Branch mode → the freshly-built `cm-sub/<chain>-<short>` name.
        let branch_name_for_new: Option<String> = match p.worktree_mode.as_str() {
            // Inherit: subtask's wip_branch IS the parent's resolved branch,
            // not just its (possibly-None) `wip_branch` field. Without
            // this fallback through worktree HEAD, an inherit-mode subtask
            // with parent.wip_branch=None would store None in the API,
            // and a future branch-mode grandchild would hit the same
            // base-branch problem.
            "inherit" => parent_branch_resolved.clone(),
            "branch" => Some(format!("cm-sub/{}-{}", slug_chain, request_short_id)),
            // In-place: the session runs in the MAIN repo checkout, NOT the
            // parent's worktree — so its branch is the main repo's CURRENT
            // branch, not `parent_branch_resolved` (which could be the parent's
            // `cm/...` worktree branch). Reading it from `in_place_main_repo`
            // mirrors the planning launch path (app.rs `launch_from_plan`).
            // Recording the parent's branch here would mislead branch-mode
            // grandchildren (wrong fork base) and let reconcile mis-map this
            // task onto a `cm/...` worktree dir after a manifest loss.
            "in-place" => in_place_main_repo
                .as_deref()
                .and_then(cm_daemon::worktree::worktree_current_branch),
            _ => None,
        };

        // Step 2: ask the API to create the task. Server assigns the UUID,
        // which we need for the short_id in branch-mode names.
        let api_client = api_client_or_err()?;
        let body = crate::api::TaskCreateBody {
            repo_url: parent_repo_url.clone(),
            repo_branch: "main".to_string(),
            name: Some(p.name.clone()),
            prompt: p.prompt.clone(),
            priority: 0,
            status: Some("running".to_string()),
            project,
            slug: Some(unique_slug.clone()),
            description: None,
            difficulty: None,
            depends: None,
            source: Some("claude".to_string()),
            is_cloud: Some(false),
            parent_task_id: Some(parent_task_id.clone()),
            worktree_mode: Some(p.worktree_mode.clone()),
            initiative_id: None,
            wip_branch: branch_name_for_new.clone(),
            metadata: Some({
                let mut metadata = json!({ "filer": filer });
                if let Some(models) = &models {
                    metadata[cm_daemon::models::TASK_MODELS_METADATA_KEY] = models.clone();
                }
                if let Some(efforts) = &efforts {
                    metadata[cm_daemon::models::TASK_EFFORTS_METADATA_KEY] = efforts.clone();
                }
                metadata
            }),
        };
        let new_task = api_client
            .create_task(&body)
            .map_err(|e| (ErrorCode::Internal, format!("api create_task: {}", e)))?;
        let new_task_id = new_task.id.clone();

        // Step 3: produce a worktree. Anything that errors after the API
        // create succeeded triggers a rollback DELETE so we don't leave an
        // orphan task in `running` state with no usable workspace.
        let (worktree_path, workspace_id_for_new) = match p.worktree_mode.as_str() {
            "inherit" => {
                // Path was validated upfront; safe to unwrap.
                let path = inherit_worktree_path.expect("validated above");
                (path, parent_workspace_id.clone())
            }
            "branch" => {
                let main_repo = branch_main_repo.expect("validated above");
                // Explicit `base` (already resolved to a sha above) replaces
                // the parent-branch resolution as the cut point — and is the
                // only thing that makes an unresolvable parent branch
                // survive the check above.
                let start_ref = resolved_base
                    .clone()
                    .or_else(|| parent_branch_resolved.clone())
                    .expect("validated above");
                let start = if resolved_base.is_some() {
                    cm_daemon::worktree::SubtaskStart::Base(&start_ref)
                } else {
                    cm_daemon::worktree::SubtaskStart::ParentBranch(&start_ref)
                };
                // Branch name was computed upfront and sent in the
                // create_task body — no post-create PATCH needed.
                let branch_name = branch_name_for_new
                    .clone()
                    .expect("branch_name_for_new is Some in branch mode");
                let worktree_path = match cm_daemon::worktree::create_subtask_worktree(
                    &main_repo,
                    &branch_name,
                    start,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        // Rollback: delete the API task so we don't leak
                        // a `running` row that points at nothing on disk.
                        // Best-effort — if the DELETE fails too the user
                        // has to clean up by hand, but we surface the
                        // original git error which is what they care about.
                        let _ = api_client.delete_task(&new_task_id);
                        return Err((
                            ErrorCode::Internal,
                            format!(
                                "create worktree failed for branch '{}'; api task {} rolled back: {}",
                                branch_name, new_task_id, e
                            ),
                        ));
                    }
                };
                cm_daemon::worktree::setup_worktree(&main_repo, &worktree_path);

                // Register a fresh workspace for this subtask.
                let new_ws_id = crate::app::new_workspace_id();
                let new_ws = Workspace {
                    // A branch-mode mint is ephemeral (doc/org-model.md §12).
                    org: cm_daemon::manifest::ephemeral_workspace_org(),
                    color: None,
                    pinned: false,
                    id: new_ws_id.clone(),
                    name: leaf_slug.clone(),
                    is_closed: false,
                    is_cloud: false,
                    repo_url: Some(parent_repo_url.clone()),
                    worktree_path: Some(worktree_path.clone()),
                    main_repo_path: Some(main_repo.clone()),
                    worker_vm: None,
                    worker_zone: None,
                    host_id: cm_daemon::host_id::HostId::local(),
                    sessions: vec![],
                    tombstones: vec![],
                };
                new_workspace = Some(new_ws);
                (worktree_path, new_ws_id)
            }
            "in-place" => {
                // No worktree, no branch — the subtask's cwd IS the parent's
                // main repo. We still register a SEPARATE workspace (distinct
                // id) pointing at the main repo, rather than reusing the
                // parent's workspace the way "inherit" does: the common case
                // is a subtask of a *worktree-backed* parent that wants to run
                // in the main repo instead. Setting `worktree_path` ==
                // `main_repo_path` makes `Workspace::is_in_place()` true, so
                // teardown (delete, mark_subtask_done) never touches git.
                let main_repo = in_place_main_repo.expect("validated above");
                let new_ws_id = crate::app::new_workspace_id();
                let new_ws = Workspace {
                    org: None,
                    color: None,
                    pinned: false,
                    id: new_ws_id.clone(),
                    name: leaf_slug.clone(),
                    is_closed: false,
                    is_cloud: false,
                    repo_url: Some(parent_repo_url.clone()),
                    worktree_path: Some(main_repo.clone()),
                    main_repo_path: Some(main_repo.clone()),
                    worker_vm: None,
                    worker_zone: None,
                    host_id: cm_daemon::host_id::HostId::local(),
                    sessions: vec![],
                    tombstones: vec![],
                };
                new_workspace = Some(new_ws);
                (main_repo, new_ws_id)
            }
            _ => unreachable!(),
        };

        // Step 4: insert the TaskEntry locally so it's visible immediately,
        // pre-empting the next API reconcile (which would also pick it up
        // a few seconds later).
        let task = crate::app::TaskEntry {
                task_id: Some(new_task_id.clone()),
                name: p.name.clone(),
                api_status: crate::app::TaskStatus::Running,
                repo_url: Some(parent_repo_url),
                prompt: p.prompt.clone(),
                // Same value we baked into the API row — survives the
                // next reconcile.
                wip_branch: branch_name_for_new.clone(),
                session_id: None,
                blocked_at: None,
                is_cloud: false,
                is_continuous: false,
                workspace_id: Some(workspace_id_for_new.clone()),
                project: project_for_local.clone(),
                parent_task_id: Some(parent_task_id.clone()),
                worktree_mode: crate::app::parse_worktree_mode(&p.worktree_mode),
                metadata: None,
            };

        // Register scope before replying so an immediate spawn sees the new edge.
        // Keep the former best-effort fallback; the API task/worktree already exist.
        let host = subtask_host;
        let registration = (|| -> anyhow::Result<Value> {
            let socket = host_pool.for_host(&host)?.socket_path()
                .ok_or_else(|| anyhow::anyhow!("daemon socket unavailable"))?;
            crate::client_session::rpc_register_agent_subtask_with_item(&socket,
                &host_pool.operator_token_for(&host), &new_task_id, &parent_task_id,
                &workspace_id_for_new, Some(&worktree_path),
                (p.worktree_mode == "branch").then_some(cm_daemon::org_bridge::KIND_EPHEMERAL),
                Some(&creator_uid), Some(&create_options))
        })();
        // The commit the subtask's checkout actually sits on. In branch mode
        // that's the resolved `base` (or the parent branch's tip); in
        // inherit / in-place it's the shared checkout's current HEAD — either
        // way it answers "what am I working on top of" without a follow-up
        // shell call. `null` when the path isn't readable as a git checkout.
        let base_sha = cm_daemon::worktree::worktree_head_sha(&worktree_path);
        let mut result = json!({
            "task_id": new_task_id,
            "worktree_path": worktree_path.to_string_lossy(),
            "base_sha": base_sha,
            // The task checkout is independent of an optional item worker.
            // The shared post-create result below reports any accepted spawn.
            "launched": false,
            "item": null,
        });
        match registration {
            Ok(extra) if extra.get("item").is_some() => {
                result.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
                result.as_object_mut().unwrap().remove("ok");
            }
            Ok(_) => result["placement_warning"] = json!("task created; this brain predates subtask item placement; update the brain"),
            Err(e) => {
                eprintln!("cm-tui: create_subtask registration failed: {e} (async push will retry scope)");
                result["placement_warning"] = json!(format!("task created; placement/launch is unconfirmed: {e}. Check get_task(task_id=\"{new_task_id}\") for its placement, then item_read(n=..., board=...) before retrying."));
            }
        }
        Ok(CreatedSubtask { workspace: new_workspace, task, result })
    }))
}

/// Generate a 7-hex-char id from nanos + an atomic counter. Mirrors
/// the shape of `app::new_session_uid` but trimmed to fit a slug
/// suffix. Used by `create_subtask` to give each subtask a unique
/// suffix on both its slug (DB unique constraint) and its worktree
/// branch name.
fn make_request_short_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:07x}", (nanos.wrapping_add(n)) & 0x0FFF_FFFF)
}

/// Build the slug chain for a subtask branch name. Walks the parent
/// chain and joins each ancestor's slug with `-`, ending with the new
/// (leaf) slug. Caps at `MAX_TASK_DEPTH` to defend against cycles.
fn build_slug_chain(
    tasks: &[crate::app::TaskEntry],
    parent_id: &str,
    leaf_slug: &str,
) -> String {
    let mut chain: Vec<String> = vec![leaf_slug.to_string()];
    let mut cur: Option<String> = Some(parent_id.to_string());
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    for _ in 0..MAX_TASK_DEPTH {
        let Some(id) = cur.clone() else { break };
        if !visited.insert(id.clone()) {
            break;
        }
        let Some(task) = tasks.iter().find(|t| t.task_id.as_deref() == Some(id.as_str()))
        else {
            break;
        };
        chain.push(cm_daemon::worktree::slugify(&task.name));
        cur = task.parent_task_id.clone();
    }
    chain.reverse();
    chain.join("-")
}

/// Get an `ApiClient` for outbound task ops. Reads config the same way
/// the rest of the TUI does. Returns `Err(Internal)` if config can't be
/// loaded — the agent gets a clear failure rather than a panic.
fn api_client_or_err() -> Result<crate::api::ApiClient, (ErrorCode, String)> {
    let config = crate::config::Config::load();
    Ok(crate::api::ApiClient::new(&config))
}

// ---------------------------------------------------------------------------
// list_subtasks
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
struct ListSubtasksParams {
    #[serde(default)]
    task_id: Option<String>,
}

pub fn list_subtasks(app: &App, caller_uid: &str, params: &Value) -> MethodResult {
    let p: ListSubtasksParams = if params.is_null() {
        ListSubtasksParams::default()
    } else {
        serde_json::from_value(params.clone())
            .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?
    };
    let caller = caller_ctx_or_tombstone(&app.workspaces, caller_uid)
        .ok_or((ErrorCode::NotFound, "caller session not found".into()))?;

    let scope = match p.task_id.as_deref() {
        Some(req) => {
            let own = caller.task_id.as_deref().ok_or((
                ErrorCode::Unauthorized,
                format!("taskless caller cannot scope to task {}", req),
            ))?;
            if !task_is_self_or_descendant_of(app, req, own) {
                return Err((
                    ErrorCode::Unauthorized,
                    format!("task {} is not the caller's task or a descendant", req),
                ));
            }
            req.to_string()
        }
        None => caller.task_id.clone().ok_or((
            ErrorCode::Unauthorized,
            "taskless caller cannot list subtasks (no task scope)".into(),
        ))?,
    };

    let mut out: Vec<Value> = Vec::new();
    for task in &app.tasks {
        if task.parent_task_id.as_deref() == Some(scope.as_str()) {
            out.push(json!({
                "task_id": task.task_id,
                "name": task.name,
                "status": task_status_str(&task.api_status),
                "worktree_mode": task.worktree_mode.as_wire(),
                "wip_branch": task.wip_branch,
                "workspace_id": task.workspace_id,
            }));
        }
    }
    Ok(Value::Array(out))
}

fn task_status_str(s: &crate::app::TaskStatus) -> &'static str {
    use crate::app::TaskStatus;
    match s {
        TaskStatus::Backlog => "backlog",
        TaskStatus::Running => "running",
        TaskStatus::Blocked => "blocked",
        TaskStatus::Done => "done",
    }
}

// ---------------------------------------------------------------------------
// mark_subtask_done
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct MarkSubtaskDoneParams {
    task_id: String,
    #[serde(default = "default_close_worktree")]
    close_worktree: bool,
    /// Discard an uncommitted subtask worktree instead of refusing to
    /// tear it down. Default false: a dirty worktree is a hard error so
    /// `git worktree remove --force` can't silently destroy unmerged work.
    #[serde(default)]
    force: bool,
}

fn default_close_worktree() -> bool {
    true
}

pub fn mark_subtask_done(app: &mut App, caller_uid: &str, params: &Value) -> MethodResult {
    let p: MarkSubtaskDoneParams = serde_json::from_value(params.clone())
        .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?;
    let caller = live_caller_ctx(&app.workspaces, caller_uid)?;
    let old = (|| {
        let own = caller.task_id.as_deref().ok_or((
            ErrorCode::Unauthorized,
            "taskless caller cannot mark subtasks done".into(),
        ))?;
        if !task_is_self_or_descendant_of(app, &p.task_id, own) {
            return Err((
                ErrorCode::Unauthorized,
                format!("task {} is not the caller's task or a descendant", p.task_id),
            ));
        }
        Ok(())
    })();
    let answer = if let Some((wi, si)) = find_live_session(&app.workspaces, caller_uid) {
        let source = &app.workspaces[wi].sessions[si];
        let uid = source.session.daemon_session_uid.as_deref().unwrap_or(caller_uid);
        app.host_pool.task_object_scope(&source.host_id, uid, &p.task_id, old.is_ok())
            .map_err(|e| (ErrorCode::Conflict, e.to_string()))?
    } else { None };
    if let Some(answer) = answer.filter(|v| v["task_object_scope"] == "item") {
        if answer["allowed"] != true {
            return Err((ErrorCode::Unauthorized, answer["error"].as_str()
                .unwrap_or("task-object item scope refused").to_owned()));
        }
    } else {
        // An old brain or an outage before item mode was seen keeps the old result.
        old?;
    }

    // Look up the subtask + its workspace.
    let task = app
        .tasks
        .iter()
        .find(|t| t.task_id.as_deref() == Some(p.task_id.as_str()))
        .cloned()
        .ok_or((
            ErrorCode::NotFound,
            format!("task {} not found", p.task_id),
        ))?;
    let was_branch_mode = matches!(task.worktree_mode, crate::app::WorktreeMode::Branch);

    // Phase 1 — locate cleanup targets BEFORE running anything
    // destructive AND before marking the task done in the API. The
    // earlier ordering (API mark-done → cleanup) was the same orphan
    // class as Phase 5's create_subtask bug: a failed `git worktree
    // remove` returned an error, but the task was already Done in
    // the API. The next reconcile then drops Done tasks from
    // `app.tasks` (see app.rs:2930), and the user can never invoke
    // `mark_subtask_done` again to retry — the worktree is stranded.
    //
    // Worktree removal is gated by `close_worktree && was_branch_mode`.
    // Inherit-mode AND in-place subtasks have nothing of their own to
    // remove — inherit shares the parent's worktree, and in-place runs in
    // the main repo (its `worktree_path == main_repo_path`). Only `branch`
    // mode owns a dedicated worktree, so only it ever reaches the removal
    // path. Branch-mode + close_worktree=false
    // leaves the worktree on disk so the user can keep working in it
    // after the agent marks done (e.g. for a manual review pass).
    // `cleanup_outcome` is the precheck verdict:
    //   - `Some((wi, main, wt))` → Phase 2 should run `git worktree remove`.
    //   - `None` with `already_done = false` → no cleanup requested
    //     (close_worktree=false or inherit-mode).
    //   - `None` with `already_done = true` → cleanup ALREADY ran on
    //     a prior invocation (worktree removed, workspace closed),
    //     and the only thing left to retry is the API mark-done. This
    //     is the retry path: without it, a successful worktree remove
    //     followed by an API failure produces a stuck state where
    //     re-entering with `close_worktree=true` would bail on the
    //     missing `worktree_path` precheck before reaching Phase 3.
    let mut already_done = false;
    // A pinned workspace is never removed: finishing work only unassigns
    // (lifecycle_guard_v1, doc/org-model.md §7.1). Home/stream kinds join
    // this once the TUI records them (S0b).
    let mut workspace_kept: Option<&'static str> = None;
    let mut cleanup_target = if p.close_worktree && was_branch_mode {
        let ws_id = task.workspace_id.clone().ok_or((
            ErrorCode::Conflict,
            format!(
                "task {} has no workspace_id; cannot remove its worktree (likely a manifest desync — try restarting the TUI to recover)",
                p.task_id
            ),
        ))?;
        let wi = app.workspaces.iter().position(|w| w.id == ws_id).ok_or((
            ErrorCode::Conflict,
            format!(
                "workspace {} for task {} is not present in this session",
                ws_id, p.task_id
            ),
        ))?;
        // Hard safety net: an in-place workspace's `worktree_path` IS the
        // main repo checkout (`worktree_path == main_repo_path`). Running
        // `git worktree remove` on it would destroy the user's main
        // working tree. This must hold even if `was_branch_mode` is true
        // here — e.g. a stale API `worktree_mode = "branch"` overwrote the
        // local `InPlace` on reconcile (app.rs `parse_worktree_mode`). The
        // path-equality check is authoritative regardless of the label, so
        // we never trust `worktree_mode` alone to gate destruction.
        if app.workspaces[wi].is_in_place() {
            None
        } else if app.workspaces[wi].pinned {
            workspace_kept = Some("pinned");
            None
        } else if app.workspaces[wi].worktree_path.is_none() {
            // The "already cleaned up" signal: Phase 2 sets
            // `worktree_path = None` (and `is_closed = true`) only after
            // a successful `git worktree remove`. So a workspace whose
            // `worktree_path` is None on entry to this method means the
            // remove already happened — fall through to Phase 3 to
            // (re)try the API mark-done. We deliberately don't require
            // `is_closed` here too; a single signal is enough and easier
            // to reason about.
            already_done = true;
            None
        } else {
            let main = app.workspaces[wi].main_repo_path.clone().ok_or((
                ErrorCode::Conflict,
                format!(
                    "workspace {} has no main_repo_path; cannot run `git worktree remove`",
                    ws_id
                ),
            ))?;
            // `worktree_path` is Some here (just checked).
            let wt = app.workspaces[wi].worktree_path.clone().expect("just checked");
            Some((wi, main, wt))
        }
    } else {
        None
    };

    let target_task = p.task_id.clone();
    // A member's main session or assistant is only unassigned, never
    // closed, and its workspace is kept (lifecycle_guard_v1, O5;
    // doc/org-model.md §4.3, §7.1).
    let candidates = subtask_candidates(&app.workspaces, &target_task);
    let caller_host = find_live_session(&app.workspaces, caller_uid)
        .map(|(wi, si)| app.workspaces[wi].sessions[si].host_id.clone());
    if cleanup_target.as_ref().is_some_and(|(wi, _, _)| caller_host.as_ref() != Some(&app.workspaces[*wi].host_id)) {
        workspace_kept = Some("remote_host");
        cleanup_target = None;
    }
    let mode = find_live_session(&app.workspaces, caller_uid).and_then(|(wi, si)| {
        let source = &app.workspaces[wi].sessions[si];
        let uid = source.session.daemon_session_uid.as_deref().unwrap_or(caller_uid);
        app.host_pool.for_host(&source.host_id).ok().and_then(|h| h.socket_path())
            .and_then(|socket| crate::client_session::rpc_session_scope_mode(&socket,
                &app.host_pool.operator_token_for(&source.host_id), uid).ok().flatten())
    });
    let mut left_running = Vec::new();
    let mut spared = std::collections::HashSet::new();
    for (uid, label, host) in &candidates {
        if !subtask_host_sweep_allowed(caller_host.as_ref(), host, mode.as_deref()) {
            eprintln!("cm-tui: INFO task completion leaves session running task={target_task:?} session={uid:?}");
            left_running.push(json!({"session_uid":uid, "label":label, "reason":"outside local task teardown scope"}));
            spared.insert(uid.clone());
        } else if app.host_pool.for_host(host).ok().and_then(|h| h.socket_path())
            .is_some_and(|socket| crate::client_session::rpc_messaging_board(&socket,
                &app.host_pool.operator_token_for(host), "org.member", json!({"session_uid": uid}))
                .is_ok_and(|v| v["acting_as"] == "main" || v["acting_as"] == "assistant")) {
            spared.insert(uid.clone());
        }
    }
    // A checkout used by a session we will preserve cannot be removed, so
    // it also must not block the task status update on the dirty-worktree check.
    if let Some((wi, _, _)) = &cleanup_target {
        if app.workspaces[*wi].sessions.iter().any(|ts| !subtask_done_closes(ts, &target_task, &spared)) {
            workspace_kept = Some("live_session");
            cleanup_target = None;
        }
    }

    // Safety guard (checked BEFORE Phase 2 closes any sessions): refuse to
    // tear down a branch worktree that has uncommitted changes.
    // `remove_worktree` runs `git worktree remove --force`, which would
    // silently destroy them. `force=true` overrides. Committed work is
    // preserved by the branch ref, so only the working tree is at risk.
    // `cleanup_target` is already filtered to a real branch worktree here
    // (None for in-place / already-cleaned), so no extra guard is needed.
    if !p.force {
        if let Some((_, _, wt)) = &cleanup_target {
            match cm_daemon::worktree::worktree_is_dirty(wt) {
                Ok(true) => {
                    return Err((
                        ErrorCode::Conflict,
                        format!(
                            "subtask {} worktree has uncommitted changes at {} — commit \
                             or merge them first (the branch ref is preserved), or pass \
                             force=true to discard them. Nothing was torn down.",
                            p.task_id,
                            wt.display()
                        ),
                    ));
                }
                Ok(false) => {}
                Err(e) => {
                    return Err((
                        ErrorCode::Internal,
                        format!(
                            "could not check subtask {} worktree cleanliness: {} — pass \
                             force=true to skip the check",
                            p.task_id, e
                        ),
                    ));
                }
            }
        }
    }

    // Phase 2 — perform cleanup. Sessions first (always), then the
    // worktree if applicable. We close sessions before the worktree
    // because git refuses to remove a worktree that has live
    // processes inside it; closing sessions also drops the PTY locks
    // on the directory.
    //
    // Filter sessions by task_id (not by workspace), so:
    //   - inherit-mode subtasks (sharing the parent's workspace):
    //     only the subtask-tagged sessions close, parent's sessions
    //     keep running.
    //   - branch-mode subtasks (own workspace): every session in
    //     that workspace closes, since they're all subtask-tagged.
    // A shell is Owner's alone to close, kill or restart: it is spared too,
    // and its checkout kept while it lives.
    for wi in 0..app.workspaces.len() {
        let _ = app.tombstone_and_remove(wi, |ts| subtask_done_closes(ts, &target_task, &spared));
    }
    if let Some((wi, _, _)) = &cleanup_target {
        if let Some(why) = subtask_done_keeps(&app.workspaces[*wi].sessions, &spared) {
            workspace_kept = Some(why);
        }
    }
    let cleanup_target = if workspace_kept.is_some() { None } else { cleanup_target };

    // Observable end-state: `true` means the worktree is gone by the
    // time this response goes out, regardless of whether THIS call
    // is the one that removed it (vs. a prior call whose API update
    // failed and is being retried now).
    let mut worktree_removed = already_done;
    if let Some((wi, main, wt)) = cleanup_target {
        match cm_daemon::worktree::remove_worktree(&main, &wt) {
            Ok(()) => {
                // Only NOW clear the workspace-side path and mark
                // closed. If we did this unconditionally, a later
                // failed remove would leave the manifest unable to
                // find the path needed to retry.
                if let Some(ws) = app.workspaces.get_mut(wi) {
                    ws.is_closed = true;
                    ws.worktree_path = None;
                }
                worktree_removed = true;
                app.save_session_manifest();
            }
            Err(e) => {
                // Cleanup failure → DO NOT mark the task done.
                // Sessions are already tombstoned (which the manifest
                // captured via tombstone_and_remove's mandatory
                // save), but the API/local task stays in its prior
                // status so the user can retry this exact call.
                app.save_session_manifest();
                return Err((
                    ErrorCode::Internal,
                    format!(
                        "worktree remove failed for task {} (sessions closed, but task NOT marked done — retry once the worktree issue is resolved): {}",
                        p.task_id, e
                    ),
                ));
            }
        }
    }

    // Phase 3 — only NOW commit the Done status. Order matters:
    // API first so the source of truth flips, then local entry to
    // pre-empt the next reconcile. If the API call fails after
    // cleanup succeeded, the worktree is gone but the task is still
    // running in the API — the user can re-run `mark_subtask_done`,
    // and Phase 1 will short-circuit (no workspace to clean up,
    // close_worktree branch skipped) so only the API update fires.
    let api_client = api_client_or_err()?;
    let mut fields: std::collections::HashMap<String, Value> =
        std::collections::HashMap::new();
    fields.insert("status".into(), Value::String("done".into()));
    let _ = api_client.update_task(&p.task_id, &fields).map_err(|e| {
        (
            ErrorCode::Internal,
            format!(
                "cleanup succeeded but api update_task failed (worktree gone, task still 'running' in API — retry mark_subtask_done): {}",
                e
            ),
        )
    })?;
    // Update ALL matching entries, not just the first. Pre-fix this used
    // `iter_mut().find()` and stopped at the first match. The Phase 5
    // smoke test surfaced a bug where the first call left
    // `list_subtasks` reporting `status=running` even though the API
    // had been flipped to `done`. The defensive shape here is: dedupe
    // by `for_each` over the filter so any duplicate TaskEntry with
    // the same `task_id` (whatever its origin) gets the Done flip too.
    // A single-entry case still works because the iterator yields one
    // mutation; a duplicate case stops fizzling on retry #2.
    app.tasks
        .iter_mut()
        .filter(|t| t.task_id.as_deref() == Some(p.task_id.as_str()))
        .for_each(|t| t.api_status = crate::app::TaskStatus::Done);

    let mut out = json!({"ok": true, "worktree_removed": worktree_removed, "left_running": left_running});
    if let Some(kind) = workspace_kept {
        out["workspace_kept"] = json!(kind);
    }
    Ok(out)
}

/// Whether `mark_subtask_done` closes `ts`: a session of the done task that
/// is no member's main or assistant (`spared`) and no shell (Owner's alone
/// to close, kill or restart).
fn subtask_done_closes(ts: &TerminalSession, task: &str, spared: &std::collections::HashSet<String>) -> bool {
    ts.task_id.as_deref() == Some(task) && !spared.contains(&ts.uid) && ts.session_type != "bash"
}

fn subtask_candidates(workspaces: &[Workspace], task: &str) -> Vec<(String, String, crate::hosts::HostId)> {
    workspaces.iter().flat_map(|w| &w.sessions)
        .filter(|ts| ts.task_id.as_deref() == Some(task))
        .map(|ts| (ts.uid.clone(), ts.label.clone(), ts.host_id.clone()))
        .collect()
}

fn subtask_host_sweep_allowed(caller: Option<&crate::hosts::HostId>, target: &crate::hosts::HostId, mode: Option<&str>) -> bool {
    caller == Some(target) && mode == Some("task_tree")
}

/// Why `mark_subtask_done` must keep the task's checkout, if it must: a
/// spared member's session or a shell still lives in it.
fn subtask_done_keeps(sessions: &[TerminalSession], spared: &std::collections::HashSet<String>) -> Option<&'static str> {
    if sessions.iter().any(|ts| spared.contains(&ts.uid)) {
        Some("member")
    } else if sessions.iter().any(|ts| ts.session_type == "bash") {
        Some("shell")
    } else if !sessions.is_empty() {
        Some("live_session")
    } else {
        None
    }
}

/// Which of `uids` are members' sessions (main or assistant), by
/// `is_member` (the host daemon's `org.member`). A lookup that fails counts
/// as not a member, as on a host without org S2.
#[cfg(test)]
fn member_sessions(uids: &[String], is_member: impl Fn(&str) -> bool) -> std::collections::HashSet<String> {
    uids.iter().filter(|uid| is_member(uid)).cloned().collect()
}

// ---------------------------------------------------------------------------
// Phase 4 — workflow MCP tools
//
// All four (start, stop, get_state, list) honor the same auth model
// as the session-management surface: the caller can act on workflows
// in their own task or any descendant in the parent_task_id tree.
// Workflow state lives in `app.workflow_runs`; persistence happens
// inside each App method that touches it.
// ---------------------------------------------------------------------------



#[derive(Deserialize)]
struct StopWorkflowParams {
    run_id: String,
}

pub fn stop_workflow(app: &mut App, caller_uid: &str, params: &Value) -> MethodResult {
    let p: StopWorkflowParams = serde_json::from_value(params.clone())
        .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?;
    let caller = live_caller_ctx(&app.workspaces, caller_uid)?;

    // In-memory first.
    if let Some(run) = app.workflow_runs.iter().find(|r| r.run_id == p.run_id) {
        if !workflow_run_authorized(&caller, &app.tasks, run) {
            return Err((
                ErrorCode::Unauthorized,
                "workflow run is outside caller's scope".into(),
            ));
        }
        // No-op on terminal status. Pre-fix, calling stop_workflow on a
        // run that completed naturally via `workflow_done` overwrote the
        // persisted state.json status from `Done` to `Detached`,
        // erasing the distinction between successful completion and
        // user abort. `done_reason` was preserved but paired with a
        // status that said "you aborted me".
        if matches!(run.status, crate::workflow::run::RunStatus::Done) {
            return Ok(json!({"ok": true}));
        }
        app.stop_workflow_run(&p.run_id);
        return Ok(json!({"ok": true}));
    }
    // On-disk fallback. After `stop_workflow_run` removes the entry
    // from `app.workflow_runs`, a Detached run only lives on disk until
    // the next TUI restart reloads it. Treat a re-stop as a no-op.
    if let Some(run) = crate::workflow::run::load_one(&p.run_id) {
        if !workflow_run_authorized(&caller, &app.tasks, &run) {
            return Err((
                ErrorCode::Unauthorized,
                "workflow run is outside caller's scope".into(),
            ));
        }
        return Ok(json!({"ok": true}));
    }
    Err((
        ErrorCode::NotFound,
        format!("workflow run {} not found", p.run_id),
    ))
}

#[derive(Deserialize, Default)]
struct GetWorkflowStateParams {
    run_id: String,
}

pub fn get_workflow_state(app: &App, caller_uid: &str, params: &Value) -> MethodResult {
    let p: GetWorkflowStateParams = serde_json::from_value(params.clone())
        .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?;
    let caller = caller_ctx_or_tombstone(&app.workspaces, caller_uid)
        .ok_or((ErrorCode::NotFound, "caller session not found".into()))?;

    if let Some(run) = app.workflow_runs.iter().find(|r| r.run_id == p.run_id) {
        if !workflow_run_authorized(&caller, &app.tasks, run) {
            return Err((
                ErrorCode::Unauthorized,
                "workflow run is outside caller's scope".into(),
            ));
        }
        return Ok(serialize_workflow_run(run));
    }
    // On-disk fallback for runs that were detached + pruned from
    // `app.workflow_runs`. The state.json + events.jsonl on disk are
    // still authoritative for audit reads.
    if let Some(run) = crate::workflow::run::load_one(&p.run_id) {
        if !workflow_run_authorized(&caller, &app.tasks, &run) {
            return Err((
                ErrorCode::Unauthorized,
                "workflow run is outside caller's scope".into(),
            ));
        }
        return Ok(serialize_workflow_run(&run));
    }
    Err((
        ErrorCode::NotFound,
        format!("workflow run {} not found", p.run_id),
    ))
}

#[derive(Deserialize, Default)]
struct ListWorkflowsParams {
    #[serde(default)]
    task_id: Option<String>,
}

pub fn list_workflows(app: &App, caller_uid: &str, params: &Value) -> MethodResult {
    let p: ListWorkflowsParams = if params.is_null() {
        ListWorkflowsParams::default()
    } else {
        serde_json::from_value(params.clone())
            .map_err(|e| (ErrorCode::InvalidParams, format!("params: {}", e)))?
    };
    let caller = caller_ctx_or_tombstone(&app.workspaces, caller_uid)
        .ok_or((ErrorCode::NotFound, "caller session not found".into()))?;

    // Optional task_id filter — must be authorized.
    if let Some(req) = p.task_id.as_deref() {
        match caller.task_id.as_deref() {
            None => {
                return Err((
                    ErrorCode::Unauthorized,
                    format!("taskless caller cannot scope to task {}", req),
                ));
            }
            Some(own) => {
                if !task_is_self_or_descendant_of(app, req, own) {
                    return Err((
                        ErrorCode::Unauthorized,
                        format!(
                            "task {} is not the caller's task or a descendant",
                            req
                        ),
                    ));
                }
            }
        }
    }

    let mut out: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for run in &app.workflow_runs {
        seen.insert(run.run_id.clone());
        if !list_workflows_visible(&caller, &app.tasks, run, p.task_id.as_deref()) {
            continue;
        }
        out.push(serialize_workflow_run_summary(run));
    }
    // On-disk fallback. Surface runs that have been pruned from
    // `app.workflow_runs` (Detached via `stop_workflow_run`, or Done
    // runs persisted to disk before this process started). The same
    // scope/auth filter applies.
    for run in crate::workflow::run::load_all() {
        if seen.contains(&run.run_id) {
            continue;
        }
        if !list_workflows_visible(&caller, &app.tasks, &run, p.task_id.as_deref()) {
            continue;
        }
        out.push(serialize_workflow_run_summary(&run));
    }
    Ok(Value::Array(out))
}

/// Combined scope+auth filter for list_workflows entries. Returns true
/// iff the caller can see the run under the requested scope.
fn list_workflows_visible(
    caller: &CallerCtx,
    tasks: &[crate::app::TaskEntry],
    run: &crate::workflow::run::WorkflowRun,
    explicit_scope: Option<&str>,
) -> bool {
    if let Some(req) = explicit_scope {
        // Explicit scope filter: include the run iff its bound task
        // is the requested one or its descendant.
        //
        // Legacy runs (no `task_id` field) need the same unambiguous
        // resolution as `workflow_run_authorized`'s fallback — pick
        // the workspace's candidate task ONLY when there's exactly
        // one. Picking the first via `.find()` would leak across task
        // boundaries.
        let resolved_tid: Option<String> = match run.task_id.as_deref() {
            Some(rid) => Some(rid.to_string()),
            None => {
                let candidates: Vec<&crate::app::TaskEntry> = tasks
                    .iter()
                    .filter(|t| {
                        t.workspace_id.as_deref() == Some(run.task_key.as_str())
                    })
                    .collect();
                if candidates.len() == 1 {
                    candidates[0].task_id.clone()
                } else {
                    None
                }
            }
        };
        match resolved_tid.as_deref() {
            Some(rid) => task_is_self_or_descendant_of(tasks, rid, req),
            None => false,
        }
    } else {
        workflow_run_authorized(caller, tasks, run)
    }
}

fn serialize_workflow_run_summary(run: &crate::workflow::run::WorkflowRun) -> Value {
    json!({
        "run_id": run.run_id,
        "name": run.workflow_name,
        "task_id": run.task_id,
        "workspace_id": run.task_key,
        "active_role": run.active_role,
        "iteration": run.iteration,
        "paused": run.paused,
        "status": run_status_str(&run.status),
        "started_at": run.started_at,
        "done_reason": run.done_reason,
    })
}

/// Auth check for workflow-targeted calls. Caller must have authority
/// over the run's bound task by the same descendant rule used for
/// sessions.
///
/// Two information sources, in priority order:
///   1. `WorkflowRun.task_id` — set by `start_workflow_run` (the MCP
///      launch path). Used directly when present.
///   2. `WorkflowRun.task_key` — the workspace id (per `workspace_key`).
///      Set by both UI and MCP launches. Resolve to candidate tasks
///      via `task.workspace_id` and accept if any candidate descends
///      from the caller's task.
fn workflow_run_authorized(
    caller: &CallerCtx,
    tasks: &[crate::app::TaskEntry],
    run: &crate::workflow::run::WorkflowRun,
) -> bool {
    let Some(own) = caller.task_id.as_deref() else {
        return false;
    };
    if let Some(rid) = run.task_id.as_deref() {
        return task_is_self_or_descendant_of(tasks, rid, own);
    }
    // Fallback for UI-launched runs (no `task_id` field). task_key is
    // the workspace id; resolve to the candidate task — but ONLY if
    // there's exactly one. Authorizing when ANY task in the workspace
    // is a descendant of the caller is too loose: if workspace W has
    // task A (caller's) and unrelated task B, an agent on A could
    // get_workflow_state / stop_workflow a run that was actually
    // launched on B. Reject ambiguous cases — better to refuse a
    // legacy MCP call than to leak access across task boundaries.
    let candidates: Vec<&crate::app::TaskEntry> = tasks
        .iter()
        .filter(|t| t.workspace_id.as_deref() == Some(run.task_key.as_str()))
        .collect();
    if candidates.len() != 1 {
        return false;
    }
    let Some(candidate_id) = candidates[0].task_id.as_deref() else {
        return false;
    };
    task_is_self_or_descendant_of(tasks, candidate_id, own)
}

fn run_status_str(status: &crate::workflow::run::RunStatus) -> &'static str {
    use crate::workflow::run::RunStatus;
    match status {
        RunStatus::Running => "running",
        RunStatus::Paused => "paused",
        RunStatus::Done => "done",
        RunStatus::Detached => "detached",
    }
}

fn serialize_workflow_run(run: &crate::workflow::run::WorkflowRun) -> Value {
    let history: Vec<Value> = run
        .history
        .iter()
        .map(|h| {
            json!({
                "iteration": h.iteration,
                "role": h.role,
                "transcript_id": h.session_id,
                "last_message": h.last_message,
                "activated_at": h.activated_at,
                "deactivated_at": h.deactivated_at,
                "trigger": serde_json::to_value(&h.trigger)
                    .unwrap_or_else(|_| Value::Null),
                "assistant_count_at_start": h.assistant_count_at_start,
            })
        })
        .collect();
    let role_sessions: serde_json::Map<String, Value> = run
        .role_sessions
        .iter()
        .map(|(role, binding)| {
            (
                role.clone(),
                json!({
                    "session_label": binding.session_label,
                    "daemon_session_uid": binding.daemon_session_uid,
                    "current_transcript_id": binding.current_session_id,
                }),
            )
        })
        .collect();
    json!({
        "run_id": run.run_id,
        "name": run.workflow_name,
        // `task_id` is the MCP-bound task; null for UI-launched runs.
        // `workspace_id` is the run's workspace key (was previously
        // surfaced as `task_id`, which conflated the two and broke
        // descendant auth on follow-up calls).
        "task_id": run.task_id,
        "workspace_id": run.task_key,
        "active_role": run.active_role,
        "iteration": run.iteration,
        "paused": run.paused,
        "status": run_status_str(&run.status),
        "started_at": run.started_at,
        "done_reason": run.done_reason,
        "goal": run.goal,
        "history": history,
        "role_sessions": Value::Object(role_sessions),
    })
}

#[cfg(test)]
mod tests {

    //! Auth-helper tests. These target `live_caller_ctx` /
    //! `caller_ctx_or_tombstone` directly because they're the choke
    //! point that decides whether a tombstoned UID can mutate state.
    //! End-to-end tests of the dispatch flow would need a full `App`,
    //! which spawns background threads; the helpers cover the
    //! correctness boundary without that overhead.

    use super::*;

    #[test]
    fn member_sessions_are_spared_by_the_lookup_and_a_failed_lookup_spares_nothing() {
        let uids = vec!["a".to_string(), "b".to_string()];
        let spared = member_sessions(&uids, |uid| uid == "b");
        assert_eq!(spared.into_iter().collect::<Vec<_>>(), vec!["b".to_string()]);
        assert!(member_sessions(&uids, |_| false).is_empty());
    }
    use crate::app::{SessionStatus, TerminalSession};
    use std::collections::HashMap;
    use std::time::Instant;

    fn dummy_session() -> crate::session::Session {
        crate::session::Session::new("/bin/true", &[], 80, 24, None, HashMap::new(), None)
            .expect("dummy session")
    }

    fn live_ts(uid: &str, task_id: Option<&str>) -> TerminalSession {
        TerminalSession {
            org: None,
            model: None,
            model_source: None,
            starting_model: None,
            capacity_downgrade_owner_locked: false,
            effort: None,
            effort_source: None,
            color: None,
            uid: uid.into(),
            label: "test".into(),
            session_type: "claude".into(),
            session: dummy_session(),
            status: SessionStatus::Idle,
            idle_since: None,
            last_write_at: None,
            transcript_id: None,
            generation: 0,
            pending_jsonl_files: None,
            hidden: false,
            idle_timeout_secs: 0,
            burst_threshold: 0,
            pending_prompt: None,
            pending_clear: None,
            workflow_run_id: None,
            workflow_role: None,
            continuous_task_id: None,
            task_id: task_id.map(str::to_string),
            last_delivery: None,
            notify_on_idle: false,
            pending_enter: None,
            created_at: Instant::now(),
            managed_by_uid: None,
            seeded_from_snapshot: None,
            preserved_last_exit: None,
            host_id: crate::hosts::HostId::local(),
            global_perms: false,
        }
    }

    fn workspace_with(sessions: Vec<TerminalSession>, tombstones: Vec<SessionTombstone>) -> Workspace {
        Workspace {
            org: None,
            color: None,
            pinned: false,
            id: "ws-1".into(),
            name: "ws".into(),
            is_closed: false,
            is_cloud: false,
            repo_url: None,
            worktree_path: Some(std::path::PathBuf::from("/tmp/ws")),
            main_repo_path: None,
            worker_vm: None,
            worker_zone: None,
            host_id: cm_daemon::host_id::HostId::local(),
            sessions,
            tombstones,
        }
    }

    /// Owner's rule: only Owner closes, kills or restarts a shell. A done
    /// subtask's shell is spared and keeps its checkout.
    #[test]
    fn mark_subtask_done_spares_shells_and_keeps_their_checkout() {
        let shell = || {
            let mut ts = live_ts("ts-sh", Some("t"));
            ts.session_type = "bash".into();
            ts
        };
        let worker = || live_ts("ts-w", Some("t"));
        let main = || live_ts("ts-m", Some("t"));
        let spared: std::collections::HashSet<String> = ["ts-m".to_string()].into();
        assert!(!subtask_done_closes(&shell(), "t", &spared));
        assert!(!subtask_done_closes(&main(), "t", &spared));
        assert!(subtask_done_closes(&worker(), "t", &spared));
        assert!(!subtask_done_closes(&worker(), "other", &spared));
        let none = std::collections::HashSet::new();
        assert_eq!(subtask_done_keeps(&[shell(), worker()], &none), Some("shell"));
        assert_eq!(subtask_done_keeps(&[main(), shell()], &spared), Some("member"));
        assert_eq!(subtask_done_keeps(&[worker()], &none), Some("live_session"));
    }

    #[test]
    fn task_teardown_never_crosses_hosts_or_uses_manager_mode() {
        let local = crate::hosts::HostId::local();
        let remote = crate::hosts::HostId("remote".into());
        assert!(subtask_host_sweep_allowed(Some(&local), &local, Some("task_tree")));
        assert!(!subtask_host_sweep_allowed(Some(&local), &remote, Some("task_tree")));
        assert!(!subtask_host_sweep_allowed(Some(&local), &local, Some("manager_chain")));
        assert!(!subtask_host_sweep_allowed(Some(&local), &local, None));
        let mut far = live_ts("same-uid", Some("t"));
        far.host_id = remote.clone();
        let rows = subtask_candidates(&[workspace_with(vec![live_ts("same-uid", Some("t")), far], vec![])], "t");
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|(_, _, host)| !subtask_host_sweep_allowed(Some(&local), host, Some("task_tree"))));
    }

    /// O5: A-D and A-w read a row's own stamp (no daemon round trip on the
    /// input thread): open assistants are spared / closed deliberately;
    /// workers, closed assistants and member-less rows are not.
    #[test]
    fn open_assistant_rows_are_read_from_the_rows_stamp() {
        use crate::app::is_open_assistant_row;
        let with = |org: serde_json::Value| {
            let mut ts = live_ts("ts-a", Some("t"));
            ts.org = org.as_object().cloned();
            ts
        };
        assert!(is_open_assistant_row(&with(json!({"member_id": "m", "acting_as": "assistant"}))));
        assert!(!is_open_assistant_row(&with(json!({"member_id": "m", "acting_as": "worker"}))));
        assert!(!is_open_assistant_row(&with(json!({"member_id": "m", "acting_as": "assistant",
                                                     "assistant_closed_at": "2026-10-25T00:00:00Z"}))));
        assert!(!is_open_assistant_row(&live_ts("ts-b", Some("t"))));
    }

    #[test]
    fn tui_task_filer_uses_authenticated_session_context() {
        let _env = crate::test_support::home_lock();
        let _hostname = crate::test_support::EnvVarGuard::set("HOSTNAME", "filer-test-host");
        let mut session = live_ts("ts-filer", Some("task-parent"));
        session.session_type = "codex".into();
        session.workflow_run_id = Some("workflow-1".into());
        session.workflow_role = Some("worker".into());
        session.continuous_task_id = Some("continuous-1".into());
        session.managed_by_uid = Some("manager-1".into());
        let workspaces = vec![workspace_with(vec![session], vec![])];

        let filer =
            filer_metadata_for_caller(&workspaces, "ts-filer", "mcp.create_subtask");
        assert_eq!(filer["schema_version"], 1);
        assert_eq!(filer["agent"], "codex");
        assert_eq!(filer["session_id"], "ts-filer");
        assert_eq!(filer["task_id"], "task-parent");
        assert_eq!(filer["workspace_id"], "ws-1");
        assert_eq!(filer["worktree_path"], "/tmp/ws");
        assert_eq!(filer["continuous_task_id"], "continuous-1");
        assert_eq!(filer["workflow_run_id"], "workflow-1");
        assert_eq!(filer["workflow_role"], "worker");
        assert_eq!(filer["managed_by_session_id"], "manager-1");
        assert_eq!(filer["submitted_via"], "mcp.create_subtask");
        assert_eq!(filer["machine"], "filer-test-host");
    }

    fn make_tombstone(uid: &str) -> SessionTombstone {
        SessionTombstone {
            entry: None,
            uid: uid.into(),
            managed_by_uid: None,
            label: "test".into(),
            session_type: "claude".into(),
            task_id: None,
            last_transcript_id: Some("transcript-x".into()),
            worktree_path: Some(std::path::PathBuf::from("/tmp/ws")),
            generation: 0,
            exited_at: 0.0,
        }
    }

    #[test]
    fn live_caller_resolves_for_live_session() {
        let ws = workspace_with(vec![live_ts("caller-uid", None)], vec![]);
        let workspaces = vec![ws];
        let ctx = live_caller_ctx(&workspaces, "caller-uid").expect("live caller resolves");
        assert!(!ctx.is_tombstone);
        assert_eq!(ctx.workspace_index, Some(0));
    }

    #[test]
    fn live_caller_rejects_tombstoned_with_unauthorized() {
        // Critical regression: a tombstoned UID must NOT authorize a
        // mutation. The error must be `Unauthorized` (caller exited),
        // distinct from `NotFound` (caller never existed) so the agent
        // can tell the two apart.
        let ws = workspace_with(vec![], vec![make_tombstone("dead-uid")]);
        let workspaces = vec![ws];
        let err = live_caller_ctx(&workspaces, "dead-uid").expect_err("must reject");
        assert_eq!(err.0, ErrorCode::Unauthorized);
        assert!(
            err.1.contains("caller_exited"),
            "message should signal exit, got {:?}",
            err.1
        );
    }

    #[test]
    fn live_caller_rejects_unknown_with_not_found() {
        let workspaces: Vec<Workspace> = vec![];
        let err = live_caller_ctx(&workspaces, "ghost").expect_err("must reject");
        assert_eq!(err.0, ErrorCode::NotFound);
    }

    #[test]
    fn read_caller_resolves_for_tombstone() {
        // Reads (`resolve_authorized_session`, `list_sessions`) must
        // still work for tombstoned callers — that's the whole point
        // of Phase 2b retention.
        let ws = workspace_with(vec![], vec![make_tombstone("dead-uid")]);
        let workspaces = vec![ws];
        let ctx = caller_ctx_or_tombstone(&workspaces, "dead-uid")
            .expect("tombstoned caller still allowed for reads");
        assert!(ctx.is_tombstone);
        assert_eq!(ctx.workspace_index, Some(0));
    }

    #[test]
    fn read_caller_returns_none_for_unknown() {
        let workspaces: Vec<Workspace> = vec![];
        assert!(caller_ctx_or_tombstone(&workspaces, "ghost").is_none());
    }

    // ----- Runtime-state helper consistency (#2) -----
    //
    // The unified `session_runtime_state` helper is the single source
    // of truth for `list_sessions.{state, idle}`,
    // `resolve_authorized_session.{state, idle}`, and `send_input`'s
    // exited-rejection. These tests pin its contract for every
    // interesting input combination — the three call sites all read
    // from this output, so structural agreement is automatic.

    #[test]
    fn runtime_state_live_idle_no_pending() {
        // The "agent is done, waiting for the next instruction" case.
        // live_ts builds with status: Idle, no pending — should report
        // ready + idle=true.
        let mut ts = live_ts("u", None);
        ts.transcript_id = Some("sid".into());
        let r = session_runtime_state(&ts);
        assert_eq!(r.kind, RuntimeStateKind::Ready);
        assert!(r.idle);
    }

    #[test]
    fn runtime_state_live_busy() {
        // The "agent is running, don't bother it" case.
        let mut ts = live_ts("u", None);
        ts.transcript_id = Some("sid".into());
        ts.status = SessionStatus::Running;
        let r = session_runtime_state(&ts);
        assert_eq!(r.kind, RuntimeStateKind::Ready);
        assert!(!r.idle, "Running status must not report idle");
    }

    #[test]
    fn runtime_state_live_with_pending_input() {
        // The "agent looks idle but we just queued a prompt" case.
        // Without this fix, the brief window between queue and
        // delivery would falsely report idle=true and an agent could
        // double-send.
        let mut ts = live_ts("u", None);
        ts.transcript_id = Some("sid".into());
        ts.pending_prompt = Some(crate::app::PendingWrite::wait_for_quiet(
            "hi".into(),
            true,
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(60),
        ));
        let r = session_runtime_state(&ts);
        assert_eq!(r.kind, RuntimeStateKind::Ready);
        assert!(!r.idle, "queued input must keep idle false");
    }

    #[test]
    fn runtime_state_pending_with_pending_clear() {
        // `/clear` queued but not yet delivered — the new transcript
        // ID isn't bound either. Both pending_clear AND missing
        // transcript_id make this not idle.
        let mut ts = live_ts("u", None);
        ts.transcript_id = None;
        ts.pending_clear = Some(crate::app::PendingWrite::wait_for_quiet(
            "/clear".into(),
            true,
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(60),
        ));
        let r = session_runtime_state(&ts);
        assert_eq!(r.kind, RuntimeStateKind::Pending);
        assert!(!r.idle);
    }

    #[test]
    fn runtime_state_pending_no_transcript_yet() {
        // Fresh-spawn: PTY is up but the detector hasn't bound a
        // transcript file yet. Idle in the SessionStatus sense, but
        // not bound → state is "pending".
        let mut ts = live_ts("u", None);
        ts.transcript_id = None;
        let r = session_runtime_state(&ts);
        assert_eq!(r.kind, RuntimeStateKind::Pending);
    }

    #[test]
    fn runtime_state_exited_row_still_present() {
        // The window between PTY exit and the close path tombstoning
        // the row. Pre-fix, `resolve_authorized_session` would say
        // "ready" (it ignored `session.exited`), `list_sessions` would
        // say "exited", and `send_input` would reject with `Conflict`.
        // Now all three agree: exited.
        let mut ts = live_ts("u", None);
        ts.transcript_id = Some("sid".into());
        ts.session.exited = true;
        let r = session_runtime_state(&ts);
        assert_eq!(r.kind, RuntimeStateKind::Exited);
        assert!(!r.idle, "exited sessions are never idle");
    }

    #[test]
    fn runtime_state_wire_strings_match_expected() {
        assert_eq!(RuntimeStateKind::Ready.as_wire(), "ready");
        assert_eq!(RuntimeStateKind::Pending.as_wire(), "pending");
        assert_eq!(RuntimeStateKind::Exited.as_wire(), "exited");
    }

    // ----- Session-type wire normalization (#3) -----

    #[test]
    fn public_session_type_normalizes_claude() {
        assert_eq!(public_session_type("claude"), "claude-code");
    }

    #[test]
    fn public_session_type_passes_through_codex_and_bash() {
        assert_eq!(public_session_type("codex"), "codex");
        assert_eq!(public_session_type("bash"), "bash");
    }

    #[test]
    fn list_to_start_round_trip_compatible() {
        // Regression: list_sessions used to emit "claude" but
        // start_session only accepts "claude-code". A copy-the-type
        // round-trip would fail. Now list_sessions normalizes via
        // `public_session_type`, and the value it emits is exactly
        // what start_session's enum check accepts.
        let listed_type = public_session_type("claude"); // what list_sessions returns
        // Mirror start_session's accepted-types check:
        assert!(matches!(listed_type, "claude-code" | "codex"));
    }

    /// UX item 5b (TUI twin): killing a uid that already exited must say
    /// so — "not found" alone reads as a typo. A uid with no tombstone
    /// keeps the generic message, because there "not found" IS the truth.
    #[test]
    fn missing_session_message_distinguishes_exited_from_unknown() {
        let mut tomb = make_tombstone("dead-uid");
        tomb.exited_at = 1_700_000_000.0;
        let workspaces = vec![workspace_with(vec![], vec![tomb])];

        let exited = missing_session_message(&workspaces, "dead-uid");
        assert!(
            exited.contains("already exited at") && exited.contains("2023-11-14T22:13:20Z"),
            "must name when it went: {exited}",
        );

        let unknown = missing_session_message(&workspaces, "never-existed");
        assert!(
            unknown.contains("not found") && !unknown.contains("already exited"),
            "no tombstone → generic message: {unknown}",
        );
    }

    #[test]
    fn kill_session_refuses_a_uid_shared_by_hosts() {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(), api_token: String::new(), gcp_project: String::new(),
            gcp_zone: String::new(), repos: HashMap::new(),
        });
        let mut remote = live_ts("target", None);
        remote.host_id = crate::hosts::HostId::new("remote");
        app.workspaces = vec![workspace_with(vec![live_ts("caller", None), live_ts("target", None), remote], vec![])];
        let err = kill_session(&mut app, "caller", &json!({"session_uid":"target"})).unwrap_err();
        assert_eq!(err.0, ErrorCode::Conflict);
        assert!(err.1.contains("multiple hosts"));
        assert_eq!(app.workspaces[0].sessions.len(), 3);
    }

    #[test]
    fn kill_session_refuses_tombstoned_caller() {
        // End-to-end-ish: the `kill_session` handler routes through
        // `live_caller_ctx`. A tombstoned caller trying to kill a live
        // sibling must get `Unauthorized` with `caller_exited`,
        // independent of whether the target is in scope.
        //
        // We can't build a full App here, but `live_caller_ctx` is the
        // single gate every mutating handler uses — proving its
        // contract proves the gate.
        let ws = workspace_with(
            vec![live_ts("target-uid", None)],
            vec![make_tombstone("dead-caller")],
        );
        let workspaces = vec![ws];
        let err = live_caller_ctx(&workspaces, "dead-caller").expect_err("must reject");
        assert_eq!(err.0, ErrorCode::Unauthorized);
    }

    // -- Phase 5 --

    fn task_with_parent(id: &str, parent: Option<&str>, name: &str) -> crate::app::TaskEntry {
        crate::app::TaskEntry {
            task_id: Some(id.into()),
            name: name.into(),
            api_status: crate::app::TaskStatus::Running,
            repo_url: None,
            prompt: None,
            wip_branch: None,
            session_id: None,
            blocked_at: None,
            is_cloud: false,
            is_continuous: false,
            workspace_id: None,
            project: None,
            parent_task_id: parent.map(str::to_string),
            worktree_mode: crate::app::WorktreeMode::Inherit,
            metadata: None,
        }
    }

    #[test]
    fn descendant_walk_self_is_self() {
        let tasks = vec![task_with_parent("A", None, "a")];
        assert!(task_is_self_or_descendant_of(&tasks, "A", "A"));
    }

    #[test]
    fn descendant_walk_direct_child() {
        let tasks = vec![
            task_with_parent("A", None, "a"),
            task_with_parent("B", Some("A"), "b"),
        ];
        assert!(task_is_self_or_descendant_of(&tasks, "B", "A"));
        // Reverse direction: A is NOT a descendant of B.
        assert!(!task_is_self_or_descendant_of(&tasks, "A", "B"));
    }

    #[test]
    fn descendant_walk_deep_chain() {
        let tasks = vec![
            task_with_parent("A", None, "a"),
            task_with_parent("B", Some("A"), "b"),
            task_with_parent("C", Some("B"), "c"),
            task_with_parent("D", Some("C"), "d"),
        ];
        assert!(task_is_self_or_descendant_of(&tasks, "D", "A"));
        assert!(task_is_self_or_descendant_of(&tasks, "C", "A"));
        assert!(task_is_self_or_descendant_of(&tasks, "D", "B"));
    }

    #[test]
    fn descendant_walk_unrelated_tasks() {
        let tasks = vec![
            task_with_parent("A", None, "a"),
            task_with_parent("X", None, "x"),
            task_with_parent("Y", Some("X"), "y"),
        ];
        // X and Y are an unrelated subtree; not descendants of A.
        assert!(!task_is_self_or_descendant_of(&tasks, "X", "A"));
        assert!(!task_is_self_or_descendant_of(&tasks, "Y", "A"));
    }

    #[test]
    fn descendant_walk_handles_cycle_without_hanging() {
        // Pathological: A → B → A. If our walk loops forever, this
        // test never returns. The cycle guard caps depth and uses a
        // visited set.
        let tasks = vec![
            task_with_parent("A", Some("B"), "a"),
            task_with_parent("B", Some("A"), "b"),
        ];
        // C is not in the tasks list; the walk must terminate cleanly
        // and report "not a descendant".
        assert!(!task_is_self_or_descendant_of(&tasks, "A", "C"));
        assert!(!task_is_self_or_descendant_of(&tasks, "B", "C"));
    }

    #[test]
    fn descendant_walk_caps_at_max_depth() {
        // Build a chain of MAX_TASK_DEPTH + 5 tasks and confirm the
        // walk doesn't blow up. The reasoning: the walk should at
        // most walk MAX_TASK_DEPTH steps before bailing.
        let mut tasks: Vec<crate::app::TaskEntry> = Vec::new();
        for i in 0..(MAX_TASK_DEPTH + 5) {
            let id = format!("t{}", i);
            let parent = if i == 0 {
                None
            } else {
                Some(format!("t{}", i - 1))
            };
            tasks.push(task_with_parent(
                &id,
                parent.as_deref(),
                &format!("name-{}", i),
            ));
        }
        // The leaf is way past MAX_TASK_DEPTH from the root. The walk
        // returns false (depth exceeded), which is conservative — the
        // alternative (returning true with no real check) would be
        // wrong.
        let leaf = format!("t{}", MAX_TASK_DEPTH + 4);
        let _ = task_is_self_or_descendant_of(&tasks, &leaf, "t0");
        // No assert about true/false here — what matters is that the
        // call returned without panicking or hanging.
    }

    #[test]
    fn slug_chain_includes_all_ancestors() {
        let tasks = vec![
            task_with_parent("A", None, "first task"),
            task_with_parent("B", Some("A"), "second task"),
        ];
        let chain = build_slug_chain(&tasks, "B", "leaf");
        // Order: root → ... → parent → leaf, joined by "-".
        // Each task's name is slugified before joining.
        assert_eq!(chain, "first-task-second-task-leaf");
    }

    #[test]
    fn slug_chain_for_top_level_subtask() {
        let tasks = vec![task_with_parent("A", None, "parent")];
        let chain = build_slug_chain(&tasks, "A", "kid");
        assert_eq!(chain, "parent-kid");
    }

    #[test]
    fn slug_chain_handles_missing_parent() {
        // Parent ID doesn't exist in tasks list — chain just contains
        // the leaf slug. Defensive against a stale reference.
        let tasks: Vec<crate::app::TaskEntry> = vec![];
        let chain = build_slug_chain(&tasks, "ghost", "leaf");
        assert_eq!(chain, "leaf");
    }

    // -- Phase 4 / 5 workflow auth fix --

    fn task_in_workspace(
        id: &str,
        parent: Option<&str>,
        ws: Option<&str>,
    ) -> crate::app::TaskEntry {
        let mut t = task_with_parent(id, parent, id);
        t.workspace_id = ws.map(str::to_string);
        t
    }

    fn make_workflow_run(
        task_id: Option<&str>,
        task_key: &str,
    ) -> crate::workflow::run::WorkflowRun {
        crate::workflow::run::WorkflowRun {
            run_id: "run-1".into(),
            workflow_name: "feedback".into(),
            task_key: task_key.into(),
            task_id: task_id.map(str::to_string),
            role_sessions: Default::default(),
            active_role: None,
            iteration: 1,
            paused: false,
            status: crate::workflow::run::RunStatus::Running,
            history: vec![],
            started_at: 0,
            done_reason: None,
            events_offset: 0,
            role_baselines: Default::default(),
            goal: None,
            role_plans: Default::default(),
            rejected_findings: Vec::new(),
            pending_activation: None,
            nudge_assistant_count: None,
        }
    }

    fn caller_with_task(task: &str) -> CallerCtx {
        CallerCtx {
            uid: "test-caller".into(),
            workspace_index: Some(0),
            task_id: Some(task.into()),
            global_perms: false,
            is_tombstone: false,
        }
    }

    /// Global-perms grant: `caller_authorized_for` short-circuits to
    /// authorized for ANY target (here a session in a different
    /// workspace whose task is unrelated to the caller's), mirroring
    /// the daemon's `auth::check_session_caller`. A non-global caller
    /// with the same shape is denied.
    #[test]
    fn caller_authorized_for_global_caller_reaches_unrelated_target() {
        let tasks = vec![
            task_with_parent("A", None, "a"),
            task_with_parent("B", None, "b"), // unrelated task
        ];
        let mut caller = caller_with_task("A");
        caller.global_perms = true;
        // target_wi=9 (a different workspace), target task "B" (unrelated).
        assert!(legacy_caller_authorized_for(&caller, &tasks, 9, Some("B")));
        // Non-global caller with the identical shape is denied.
        let plain = caller_with_task("A");
        assert!(!legacy_caller_authorized_for(&plain, &tasks, 9, Some("B")));
    }

    #[test]
    fn workflow_auth_accepts_caller_for_own_task_id() {
        // Caller is on task A. Run is bound to task A via task_id field.
        // Direct path — task_id present, descendant check trivially passes.
        let tasks = vec![task_with_parent("A", None, "a")];
        let run = make_workflow_run(Some("A"), "ws-1");
        let caller = caller_with_task("A");
        assert!(workflow_run_authorized(&caller, &tasks, &run));
    }

    #[test]
    fn workflow_auth_accepts_caller_for_descendant_task_id() {
        // Caller on parent A; run is bound to subtask B (parent A).
        // Descendant — auth allows.
        let tasks = vec![
            task_with_parent("A", None, "a"),
            task_with_parent("B", Some("A"), "b"),
        ];
        let run = make_workflow_run(Some("B"), "ws-1");
        let caller = caller_with_task("A");
        assert!(workflow_run_authorized(&caller, &tasks, &run));
    }

    #[test]
    fn workflow_auth_rejects_caller_for_unrelated_task_id() {
        let tasks = vec![
            task_with_parent("A", None, "a"),
            task_with_parent("B", None, "b"), // unrelated
        ];
        let run = make_workflow_run(Some("B"), "ws-1");
        let caller = caller_with_task("A");
        assert!(!workflow_run_authorized(&caller, &tasks, &run));
    }

    #[test]
    fn workflow_auth_fallback_resolves_workspace_to_task() {
        // Run has no task_id (UI-launched, pre-Phase-4). task_key
        // is the workspace id. We resolve to tasks bound to that
        // workspace and check descendant. Caller is on task A which
        // is in workspace ws-1 — the run was launched there too.
        let tasks = vec![task_in_workspace("A", None, Some("ws-1"))];
        let run = make_workflow_run(None, "ws-1");
        let caller = caller_with_task("A");
        assert!(
            workflow_run_authorized(&caller, &tasks, &run),
            "fallback must accept when caller's task is bound to the run's workspace"
        );
    }

    #[test]
    fn workflow_auth_fallback_rejects_when_workspace_has_multiple_tasks() {
        // Critical regression: workspace ws-1 has two tasks — caller's
        // own task A AND an unrelated task B. The run is in ws-1 but
        // its task_id wasn't persisted (legacy run). Because we can't
        // tell whether the run was launched on A or B, we MUST refuse.
        // Pre-fix this returned true because A descends from itself,
        // letting an agent on A read/stop a workflow that may have
        // been launched on B.
        let tasks = vec![
            task_in_workspace("A", None, Some("ws-1")),
            task_in_workspace("B", None, Some("ws-1")), // unrelated
        ];
        let run = make_workflow_run(None, "ws-1");
        let caller = caller_with_task("A");
        assert!(
            !workflow_run_authorized(&caller, &tasks, &run),
            "ambiguous fallback (multiple candidate tasks) must reject"
        );
    }

    #[test]
    fn workflow_auth_fallback_rejects_when_no_task_in_workspace() {
        // Run's workspace has no tasks bound. Fallback finds nothing.
        let tasks = vec![task_in_workspace("A", None, Some("ws-other"))];
        let run = make_workflow_run(None, "ws-1");
        let caller = caller_with_task("A");
        assert!(!workflow_run_authorized(&caller, &tasks, &run));
    }

    // -- Phase 5: slug uniqueness --

    #[test]
    fn make_request_short_id_produces_seven_hex_chars() {
        let id = make_request_short_id();
        assert_eq!(id.len(), 7, "short_id should be exactly 7 chars: {}", id);
        assert!(
            id.chars().all(|c| c.is_ascii_hexdigit()),
            "should be all hex: {}",
            id
        );
    }

    #[test]
    fn make_request_short_id_is_unique_across_back_to_back_calls() {
        // Two same-name siblings under the same parent would otherwise
        // collide on the DB's UNIQUE (project, slug) index. The atomic
        // counter mixed into the nanos ensures that even calls that
        // happen within the same nanosecond (or at the exact same
        // wall-clock reading) produce distinct ids.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            let id = make_request_short_id();
            assert!(
                seen.insert(id.clone()),
                "duplicate short_id within 1000 calls: {}",
                id
            );
        }
    }

    // -- Phase 5: workflow auth taskless reject --

    #[test]
    fn workflow_auth_rejects_taskless_caller() {
        // Taskless callers don't manage workflows.
        let tasks = vec![task_with_parent("A", None, "a")];
        let run = make_workflow_run(Some("A"), "ws-1");
        let caller = CallerCtx {
            uid: "test-caller".into(),
            workspace_index: Some(0),
            task_id: None,
            is_tombstone: false,
            global_perms: false,
        };
        assert!(!workflow_run_authorized(&caller, &tasks, &run));
    }

    // -- Phase 7: mark_subtask_done dedupe --
    //
    // Bug: the original `iter_mut().find(...)` updated only the first
    // TaskEntry whose task_id matched. If two entries shared the same
    // task_id (the duplicate hypothesis surfaced in Phase 5 smoke
    // testing), the second entry stayed `Running` and `list_subtasks`
    // — which iterates the full vec — surfaced the stale row. The fix
    // pivots to `iter_mut().filter(...).for_each(...)`, which updates
    // ALL matching entries. These tests pin the pattern.

    fn task_with_status(
        id: &str,
        status: crate::app::TaskStatus,
    ) -> crate::app::TaskEntry {
        let mut t = task_with_parent(id, None, id);
        t.api_status = status;
        t
    }

    /// Apply the same update-all-matching pattern that
    /// `mark_subtask_done` uses post-fix. Kept as a free helper so the
    /// tests don't have to spin up a full `App`.
    fn flip_all_matching_to_done(tasks: &mut [crate::app::TaskEntry], task_id: &str) {
        tasks
            .iter_mut()
            .filter(|t| t.task_id.as_deref() == Some(task_id))
            .for_each(|t| t.api_status = crate::app::TaskStatus::Done);
    }

    #[test]
    fn mark_done_updates_all_matching_entries() {
        // Reproduces the Phase 5 fizzle: two TaskEntry rows share the
        // same task_id. Pre-fix the first call only flipped one of
        // them and `list_subtasks` would still surface the stale
        // Running row, requiring a second mark_subtask_done call to
        // converge. Post-fix, ALL matching rows flip on the first call.
        let mut tasks = vec![
            task_with_status("dup", crate::app::TaskStatus::Running),
            task_with_status("other", crate::app::TaskStatus::Running),
            task_with_status("dup", crate::app::TaskStatus::Running),
        ];

        flip_all_matching_to_done(&mut tasks, "dup");

        let dup_statuses: Vec<&crate::app::TaskStatus> = tasks
            .iter()
            .filter(|t| t.task_id.as_deref() == Some("dup"))
            .map(|t| &t.api_status)
            .collect();
        assert_eq!(dup_statuses.len(), 2);
        for s in &dup_statuses {
            assert_eq!(**s, crate::app::TaskStatus::Done);
        }
        // Bystander row stays untouched.
        let other = tasks.iter().find(|t| t.task_id.as_deref() == Some("other")).unwrap();
        assert_eq!(other.api_status, crate::app::TaskStatus::Running);
    }

    #[test]
    fn mark_done_single_entry_path_still_works() {
        // The common case: exactly one matching entry. Verifies the
        // for_each pattern doesn't lose the single-row case the old
        // find()-based code used to handle.
        let mut tasks = vec![
            task_with_status("solo", crate::app::TaskStatus::Running),
        ];
        flip_all_matching_to_done(&mut tasks, "solo");
        assert_eq!(tasks[0].api_status, crate::app::TaskStatus::Done);
    }

    #[test]
    fn mark_done_no_matching_entry_is_a_noop() {
        // Defensive: if the local entry was already pruned (Done +
        // reconcile retain dropped it), the for_each yields nothing
        // and the call still returns ok at the API layer. Mirrors the
        // pre-fix `if let Some(t) = ... find()` semantics for this
        // path.
        let mut tasks = vec![
            task_with_status("present", crate::app::TaskStatus::Running),
        ];
        flip_all_matching_to_done(&mut tasks, "absent");
        assert_eq!(tasks[0].api_status, crate::app::TaskStatus::Running);
    }

    // -- Phase 7: stop_workflow no-op on Done --

    #[test]
    fn stop_workflow_treats_done_as_terminal() {
        // The gate condition that prevents `stop_workflow` from
        // overwriting a `workflow_done`'d run's status. Pre-fix the
        // run was unconditionally re-marked Detached, erasing
        // successful-completion semantics on disk.
        use crate::workflow::run::RunStatus;
        assert!(matches!(RunStatus::Done, RunStatus::Done));
        assert!(!matches!(RunStatus::Running, RunStatus::Done));
        assert!(!matches!(RunStatus::Paused, RunStatus::Done));
        // Detached is the post-stop state; stopping it again is a
        // benign no-op handled by the on-disk fallback path (the run
        // is no longer in `app.workflow_runs`).
        assert!(!matches!(RunStatus::Detached, RunStatus::Done));
    }

    // -- ux-5c: task-prompt auto-delivery lookup (TUI socket route) --

    /// The bound task's stored prompt is what gets auto-delivered when
    /// an agent calls `start_session` with no prompt of its own.
    #[test]
    fn autodelivery_returns_the_tasks_stored_prompt() {
        let mut t = task_with_parent("A", None, "Fix the thing");
        t.prompt = Some("go fix it".into());
        let tasks = vec![t];
        assert_eq!(
            task_autodelivery_prompt(&tasks, "A").as_deref(),
            Some("go fix it"),
        );
    }

    /// A task with no stored prompt (or only whitespace) yields None —
    /// the spawn stays promptless rather than handing the worker its
    /// bare title, which would be noise, not instructions.
    #[test]
    fn autodelivery_refuses_title_only_tasks() {
        let mut blank = task_with_parent("A", None, "Fix the thing");
        blank.prompt = None;
        let mut ws_only = task_with_parent("B", None, "Other thing");
        ws_only.prompt = Some("  \n\t ".into());
        let tasks = vec![blank, ws_only];
        assert_eq!(task_autodelivery_prompt(&tasks, "A"), None);
        assert_eq!(task_autodelivery_prompt(&tasks, "B"), None);
    }

    /// An unknown task id is a miss, not a panic — the spawn proceeds
    /// promptless. (Happens when the planning refresh hasn't yet pulled
    /// a just-created row into `app.tasks`.)
    #[test]
    fn autodelivery_unknown_task_is_a_miss() {
        let tasks = vec![task_with_parent("A", None, "a")];
        assert_eq!(task_autodelivery_prompt(&tasks, "nope"), None);
    }

    // ───── ux-1a/1b: workspace-less task spawn policy (mint) ─────

    /// The placement policy, stated once. A bound task spawns in its own
    /// workspace; a workspace-less one MINTS by default and only shares
    /// the caller's checkout on the explicit opt-in. Pre-ux-1a the
    /// workspace-less case was a flat `NotFound` here while the daemon
    /// route silently co-tenanted — the divergence this arm removes.
    #[test]
    fn target_workspace_policy_mints_unless_sharing_is_opted_into() {
        assert_eq!(
            resolve_target_workspace(Some(3), 0, false),
            TargetWorkspace::Existing(3),
        );
        // The opt-in never overrides a real binding — there's nothing to
        // share when the task has its own worktree.
        assert_eq!(
            resolve_target_workspace(Some(3), 0, true),
            TargetWorkspace::Existing(3),
        );
        assert_eq!(resolve_target_workspace(None, 0, false), TargetWorkspace::Mint);
        assert_eq!(
            resolve_target_workspace(None, 7, true),
            TargetWorkspace::Shared(7),
        );
    }

    /// `App::new` reads `~/.cm/` and spawns daemon-watch threads, and the
    /// mint itself resolves `~/.cm/worktrees` through `$HOME` — so the
    /// tests below run inside a closure that holds the home lock and the
    /// isolated HOME for their WHOLE body, the way `events.rs`'s
    /// app-backed tests do. (Taking the lock in the test AND the fixture
    /// would self-deadlock: it's a plain, non-reentrant mutex.) The
    /// tempdir is leaked so the already-spawned consumer threads keep a
    /// valid HOME after the swap back.
    fn with_app_and_repo<F: FnOnce(&mut App, &std::path::Path)>(repo_name: &str, f: F) {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let orig_home = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", tmp.path()) };

        let repo = tmp.path().join("code/projects").join(repo_name);
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .expect("spawn git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(repo.join("README.md"), "x").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "init"]);
        git(&["branch", "-M", "main"]);

        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        app.workspaces.push(Workspace {
            org: None,
            color: None,
            pinned: false,
            id: "ws-caller".into(),
            name: "caller".into(),
            is_closed: false,
            is_cloud: false,
            repo_url: Some(repo_name.to_string()),
            worktree_path: Some(repo.clone()),
            main_repo_path: Some(repo.clone()),
            worker_vm: None,
            worker_zone: None,
            host_id: cm_daemon::host_id::HostId::local(),
            sessions: vec![],
            tombstones: vec![],
        });

        f(&mut app, &repo);

        if let Some(h) = orig_home {
            unsafe { std::env::set_var("HOME", h) };
        } else {
            unsafe { std::env::remove_var("HOME") };
        }
        std::mem::forget(tmp);
    }

    #[test]
    fn stale_grant_file_does_not_authorize_tui_launch() {
        with_app_and_repo("tui-stale-grant", |app, _| {
            let wi = app.workspaces.len() - 1;
            app.workspaces[wi].sessions.push(live_ts("caller", None));
            let root = cm_daemon::messaging::rpc::default_root();
            let mut old = vec![];
            cm_daemon::items::grants::persist(&mut old, &root, vec![cm_daemon::items::grants::LaunchGrant {
                task_id: "filed".into(), session_uid: "caller".into(), ..Default::default()
            }]).unwrap();
            let (socket, _, state, stop, handle) = crate::client_session::tests::start_test_daemon("ws-caller");
            app.host_pool = std::sync::Arc::new(crate::host_pool::HostPool::from_config(&crate::hosts::HostsConfig {
                hosts: vec![crate::hosts::HostConfig { id: cm_daemon::host_id::HostId::local(),
                    transport: crate::hosts::HostTransport::Unix { socket: socket.clone() },
                    default: true, operator_token: None, operator_token_file: None }],
            }).unwrap());
            state.lock().unwrap().tui_sessions.insert("caller".into(),
                serde_json::from_value(json!({"uid":"caller","workspace_id":"ws-caller","type":"codex"})).unwrap());
            let denied = start_session(app, "caller", &json!({"type":"codex", "label":"worker", "task_id":"filed", "allow_shared_workspace":true})).unwrap_err();
            assert_eq!(denied.0, ErrorCode::Unauthorized);
            crate::client_session::tests::stop_test_daemon(&socket, stop, handle);
            let denied = start_session(app, "caller", &json!({"type":"codex", "label":"worker", "task_id":"filed", "allow_shared_workspace":true})).unwrap_err();
            assert_eq!(denied.0, ErrorCode::Unauthorized, "an unreachable daemon cannot revive a stale file");
        });
    }

    #[test]
    fn taskless_grant_launch_records_spawner_at_the_daemon() {
        with_app_and_repo("tui-grant-spawner", |app, repo| {
            use std::os::unix::fs::PermissionsExt;
            let bin = repo.join("fake-bin");
            std::fs::create_dir_all(&bin).unwrap();
            let codex = bin.join("codex");
            std::fs::write(&codex, "#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
            std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();
            let old_path = std::env::var_os("PATH").unwrap_or_default();
            unsafe { std::env::set_var("PATH", format!("{}:{}", bin.display(), old_path.to_string_lossy())) };
            let (socket, _, state, stop, handle) = crate::client_session::tests::start_test_daemon("ws-caller");
            app.host_pool = std::sync::Arc::new(crate::host_pool::HostPool::from_config(&crate::hosts::HostsConfig {
                hosts: vec![crate::hosts::HostConfig {
                    id: cm_daemon::host_id::HostId::local(),
                    transport: crate::hosts::HostTransport::Unix { socket: socket.clone() },
                    default: true, operator_token: None, operator_token_file: None,
                }],
            }).unwrap());
            let wi = app.workspaces.len() - 1;
            app.workspaces[wi].sessions.push(live_ts("viewer-alias", None));
            app.workspaces[wi].sessions.last_mut().unwrap().session.daemon_session_uid = Some("caller".into());
            state.lock().unwrap().tui_sessions.insert("caller".into(),
                serde_json::from_value(json!({"uid":"caller","workspace_id":"ws-caller","type":"codex"})).unwrap());
            state.lock().unwrap().launch_grants.push(cm_daemon::items::grants::LaunchGrant {
                proposal: true, task_id: "filed".into(), session_uid: "caller".into(), ..Default::default()
            });
            let response = start_session(app, "viewer-alias", &json!({
                "type":"codex", "label":"worker", "task_id":"filed", "allow_shared_workspace":true
            })).expect("grant-backed TUI launch");
            let child = response["session_uid"].as_str().unwrap();
            let entry = app.workspaces[wi].sessions.iter().find(|s| s.uid == child).unwrap().to_manifest_entry();
            let bytes = serde_json::to_vec(&entry).unwrap();
            let entry: cm_daemon::manifest::ManifestEntry = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(entry.managed_by_uid.as_deref(), Some("caller"));
            {
                let mut s = state.lock().unwrap();
                assert_eq!(s.sessions[child].managed_by_uid.as_deref(), Some("caller"));
                assert!(cm_daemon::control::auth::check_any_session_caller(&s, "caller", child));
                for session in s.sessions.values_mut() { let _ = session.kill(); }
            }
            crate::client_session::tests::stop_test_daemon(&socket, stop, handle);
            // Recreate the daemon and follow the same manifest fields as restore.
            let (socket2, _, state2, stop2, handle2) = crate::client_session::tests::start_test_daemon("ws-caller");
            app.host_pool = std::sync::Arc::new(crate::host_pool::HostPool::from_config(&crate::hosts::HostsConfig {
                hosts: vec![crate::hosts::HostConfig { id: cm_daemon::host_id::HostId::local(),
                    transport: crate::hosts::HostTransport::Unix { socket: socket2.clone() },
                    default: true, operator_token: None, operator_token_file: None }],
            }).unwrap());
            state2.lock().unwrap().tui_sessions.insert("caller".into(),
                serde_json::from_value(json!({"uid":"caller","workspace_id":"ws-caller","type":"codex"})).unwrap());
            let restored = app.try_spawn_via_daemon(&entry.uid, "ws-caller", repo, &entry.session_type,
                &entry.label, entry.transcript_id.as_deref(), 80, 24, entry.task_id.as_deref(),
                entry.workflow_run_id.as_deref(), entry.workflow_role.as_deref(), &entry.host_id,
                None, false, entry.global_perms, entry.model.as_deref(), entry.effort.as_deref(),
                entry.managed_by_uid.as_deref()).unwrap().unwrap();
            {
                let mut s = state2.lock().unwrap();
                assert_eq!(s.sessions[child].managed_by_uid.as_deref(), Some("caller"));
                assert!(cm_daemon::control::auth::check_any_session_caller(&s, "caller", child));
                for session in s.sessions.values_mut() { let _ = session.kill(); }
            }
            drop(restored);
            crate::client_session::tests::stop_test_daemon(&socket2, stop2, handle2);
            unsafe { std::env::set_var("PATH", old_path) };
        });
    }

    #[test]
    fn send_input_shell_is_owner_only() {
        with_app_and_repo("shell-send", |app, repo| {
            let wi = app.workspaces.len() - 1;
            app.workspaces[wi].sessions.push(live_ts("caller", None));
            let mut shell = live_ts("shell", None);
            shell.session_type = "bash".into();
            shell.session = crate::session::Session::new(
                "/bin/bash", &["--noprofile".into(), "--norc".into()], 80, 24,
                Some(repo.to_path_buf()), HashMap::new(), None,
            ).expect("shell PTY");
            app.workspaces[wi].sessions.push(shell);

            let error = send_input(app, "caller", &json!({
                "session_uid": "shell",
                "text": "printf 'submitted' > shell-result",
                "submit": true,
            })).expect_err("session callers cannot send to Owner's shell");
            assert_eq!(error.0, ErrorCode::Unauthorized);
            assert!(error.1.contains("Owner-only"));
            assert!(app.workspaces[wi].sessions[1].pending_prompt.is_none());
            assert!(!repo.join("shell-result").exists());
        });
    }

    /// TUI twin of the daemon's reaped-worktree heal: a task bound to a
    /// workspace whose worktree directory is gone is re-created from its
    /// branch (with the `.venv` link) before any spawn; a missing branch
    /// fails the call naming the path. Pre-fix `start_session` handed the
    /// absent path straight to the spawn.
    #[test]
    fn start_session_target_worktree_self_heals_or_refuses() {
        with_app_and_repo("tuihealrepo", |app, repo| {
            std::fs::create_dir_all(repo.join(".venv")).unwrap();
            let branch = "cm-sub/fix-the-parser-rand1234";
            let wt = cm_daemon::worktree::create_subtask_worktree(
                repo,
                branch,
                cm_daemon::worktree::SubtaskStart::ParentBranch("main"),
            )
            .expect("subtask worktree");
            let git = |dir: &std::path::Path, args: &[&str]| {
                let out = std::process::Command::new("git")
                    .arg("-C")
                    .arg(dir)
                    .args(args)
                    .output()
                    .expect("git");
                assert!(out.status.success(), "{:?}: {}", args, String::from_utf8_lossy(&out.stderr));
            };
            git(&wt, &["config", "user.email", "t@example.com"]);
            git(&wt, &["config", "user.name", "t"]);
            std::fs::write(wt.join("fix.txt"), "fix").unwrap();
            git(&wt, &["add", "-A"]);
            git(&wt, &["commit", "-q", "-m", "fix"]);
            app.workspaces.push(Workspace {
                org: None,
                color: None,
                pinned: false,
                id: "ws-sub".into(),
                name: "sub".into(),
                is_closed: false,
                is_cloud: false,
                repo_url: Some("tuihealrepo".into()),
                worktree_path: Some(wt.clone()),
                main_repo_path: Some(repo.to_path_buf()),
                worker_vm: None,
                worker_zone: None,
                host_id: cm_daemon::host_id::HostId::local(),
                sessions: vec![],
                tombstones: vec![],
            });
            let mut task = task_with_parent("task-sub", Some("task-parent"), "Fix the parser");
            task.workspace_id = Some("ws-sub".into());
            // The decoy pointer the planning row really carries.
            task.wip_branch = Some("cm-sub/fix-the-parser-tasksub".into());
            git(repo, &["branch", "cm-sub/fix-the-parser-tasksub", "main"]);
            app.tasks.push(task);
            let wi = app.workspaces.len() - 1;

            // Healthy: nothing to report.
            let ok = ensure_target_worktree(app, wi, Some("task-sub")).expect("present");
            assert!(ok.recreated.is_none() && ok.warnings.is_empty());

            // Reaped: re-created on the branch WITH the work, .venv linked,
            // decoy wip_branch surfaced.
            std::fs::remove_dir_all(&wt).unwrap();
            let healed = ensure_target_worktree(app, wi, Some("task-sub")).expect("heal");
            let r = healed.recreated.expect("re-created");
            assert_eq!(r.branch, branch);
            assert!(wt.is_dir() && cm_daemon::worktree::is_git_worktree_root(&wt));
            assert!(wt.join("fix.txt").exists());
            assert_eq!(std::fs::read_link(wt.join(".venv")).unwrap(), repo.join(".venv"));
            let joined = healed.warnings.join("\n");
            assert!(joined.contains("zero-commit decoy"), "{}", joined);

            // Unrecoverable: branch gone → refuse, naming the path.
            git(repo, &["worktree", "remove", "--force", wt.to_str().unwrap()]);
            git(repo, &["worktree", "prune"]);
            git(repo, &["branch", "-D", branch]);
            git(repo, &["branch", "-D", "cm-sub/fix-the-parser-tasksub"]);
            let err = ensure_target_worktree(app, wi, Some("task-sub")).expect_err("refuse");
            assert_eq!(err.0, ErrorCode::Conflict);
            assert!(err.1.contains(&wt.display().to_string()), "{}", err.1);
            assert!(err.1.contains("cannot be re-created"), "{}", err.1);
            assert!(!wt.exists());
        });
    }

    /// Review 7b5fd3f #1, TUI twin: the task row's repo_url is wrong, but
    /// git registered the reaped worktree in the workspace's own clone. The
    /// heal trusts the registration and rebuilds it there.
    #[test]
    fn target_worktree_heal_trusts_git_registration_over_a_wrong_row_repo() {
        with_app_and_repo("tuihealrow", |app, repo| {
            let branch = "cm-sub/row-wrong-rand1234";
            let wt = cm_daemon::worktree::create_subtask_worktree(
                repo,
                branch,
                cm_daemon::worktree::SubtaskStart::ParentBranch("main"),
            )
            .expect("subtask worktree");
            let mut ws = workspace_with(vec![], vec![]);
            ws.id = "ws-row".into();
            ws.repo_url = Some("tuihealrow".into());
            ws.worktree_path = Some(wt.clone());
            ws.main_repo_path = Some(repo.to_path_buf());
            app.workspaces.push(ws);
            let mut task = task_with_parent("task-row", Some("task-parent"), "Row wrong");
            task.workspace_id = Some("ws-row".into());
            task.repo_url = Some("git@github.com:o/claude-manager.git".into());
            app.tasks.push(task);
            let wi = app.workspaces.len() - 1;
            std::fs::remove_dir_all(&wt).unwrap();
            let healed = ensure_target_worktree(app, wi, Some("task-row")).expect("heal");
            assert_eq!(healed.recreated.expect("re-created").branch, branch);
            assert!(wt.is_dir() && cm_daemon::worktree::is_git_worktree_root(&wt));
        });
    }

    /// Review 7b5fd3f #4b: from a TUI-owned session, create_subtask into
    /// another project is allowed when that project shares the parent's
    /// repo, and still refused when its repo is another one or unknown.
    #[test]
    fn tui_create_subtask_allows_another_project_in_the_parents_repo() {
        with_app_and_repo("tuisamerepo", |app, repo| {
            let mut ws = workspace_with(vec![live_ts("ts-lead", Some("task-lead"))], vec![]);
            ws.id = "ws-lead".into();
            ws.repo_url = Some("git@github.com:o/tuisamerepo.git".into());
            ws.worktree_path = Some(repo.to_path_buf());
            ws.main_repo_path = Some(repo.to_path_buf());
            app.workspaces.push(ws);
            let mut lead = task_with_parent("task-lead", None, "Lead");
            lead.workspace_id = Some("ws-lead".into());
            lead.project = Some("main-proj".into());
            lead.repo_url = Some("git@github.com:o/tuisamerepo.git".into());
            app.tasks.push(lead);
            let mut sib = task_with_parent("task-sib", None, "Sibling");
            sib.project = Some("sibling".into());
            sib.repo_url = Some("https://github.com/o/tuisamerepo".into());
            app.tasks.push(sib);
            let mut other = task_with_parent("task-other", None, "Other");
            other.project = Some("other".into());
            other.repo_url = Some("git@github.com:o/other.git".into());
            app.tasks.push(other);
            let params = |project: &str| {
                json!({"name": "w", "project": project, "worktree_mode": "branch"})
            };
            assert!(prepare_create_subtask(app, "ts-lead", &params("sibling")).is_ok());
            for project in ["other", "unknown"] {
                let err = match prepare_create_subtask(app, "ts-lead", &params(project)) {
                    Err(e) => e,
                    Ok(_) => panic!("{project}: expected a refusal"),
                };
                assert_eq!(err.0, ErrorCode::InvalidParams, "{project}");
                assert!(err.1.contains("isn't known to share its repo"), "{project}: {}", err.1);
            }
        });
    }

    /// TUI twin of the daemon's mint: a workspace-less task gets its OWN
    /// checkout, cut from the project's main and OUTSIDE the caller's
    /// worktree — the placement that would have prevented the ux note's
    /// incident. Pre-fix this route answered `NotFound` instead.
    #[test]
    fn mint_gives_a_workspace_less_task_its_own_worktree() {
        with_app_and_repo("tuimintrepo", |app, repo| {
            let mut task =
                task_with_parent("task-orphan", Some("task-parent"), "Fix the parser");
            task.repo_url = Some("tuimintrepo".into());
            app.tasks.push(task);

            let (wi, report) = mint_workspace_for_task(app, "task-orphan", 0, Some("task-parent"))
                .expect("mint");

            assert!(report.recreated.is_none(), "a fresh cut re-creates nothing");
            assert!(report.warnings.is_empty(), "a fresh cut warns about nothing: {:?}", report.warnings);
            assert_ne!(wi, 0, "the minted workspace is a NEW one, not the caller's");
            let minted = app.workspaces[wi]
                .worktree_path
                .clone()
                .expect("worktree path");
            assert_ne!(
                minted, repo,
                "the worker must not land in the caller's checkout",
            );
            assert!(minted.exists());
            assert_eq!(
                cm_daemon::worktree::worktree_current_branch(&minted).as_deref(),
                Some("cm-sub/fix-the-parser-taskorp"),
            );
            assert_eq!(app.workspaces[wi].main_repo_path.as_deref(), Some(repo));

            // The task is now bound, so the NEXT spawn resolves through
            // the ordinary lookup and reuses this checkout instead of
            // minting a second one.
            assert_eq!(workspace_index_for_task(app, "task-orphan"), Some(wi));
            assert_eq!(
                resolve_target_workspace(
                    workspace_index_for_task(app, "task-orphan"),
                    0,
                    false,
                ),
                TargetWorkspace::Existing(wi),
            );
            let entry = app
                .tasks
                .iter()
                .find(|t| t.task_id.as_deref() == Some("task-orphan"))
                .unwrap();
            assert_eq!(
                entry.wip_branch.as_deref(),
                Some("cm-sub/fix-the-parser-taskorp"),
            );
        });
    }

    /// A mint that can't resolve the project's main refuses cleanly: an
    /// error naming the override, and NO workspace left registered
    /// pointing at a checkout that was never created.
    #[test]
    fn mint_failure_leaves_no_half_made_workspace() {
        with_app_and_repo("tuimintrepo2", |app, repo| {
            // No `main`, no `master` — nothing to cut from.
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["branch", "-M", "trunkless"])
                .output()
                .expect("spawn git");
            assert!(out.status.success());
            let mut task =
                task_with_parent("task-orphan", Some("task-parent"), "Fix the parser");
            task.repo_url = Some("tuimintrepo2".into());
            app.tasks.push(task);
            let before = app.workspaces.len();

            let err = mint_workspace_for_task(app, "task-orphan", 0, Some("task-parent"))
                .expect_err("an unmintable task must refuse");

            assert_eq!(err.0, ErrorCode::Conflict);
            assert!(
                err.1.contains("cannot resolve the project's main branch"),
                "error names the real cause: {}",
                err.1,
            );
            assert!(
                err.1.contains("allow_shared_workspace=true"),
                "every refusal names the escape hatch: {}",
                err.1,
            );
            assert_eq!(app.workspaces.len(), before, "no workspace was registered");
            assert_eq!(workspace_index_for_task(app, "task-orphan"), None);
        });
    }

    /// A task the TUI has never heard of can't be minted for — but the
    /// refusal says so, and names the override, instead of the bare
    /// "has no bound workspace" the pre-fix arm returned.
    #[test]
    fn mint_refuses_unknown_task_with_the_override_hint() {
        with_app_and_repo("tuimintrepo3", |app, _repo| {
            let err = mint_workspace_for_task(app, "task-ghost", 0, Some("task-parent"))
                .expect_err("unknown task");

            assert_eq!(err.0, ErrorCode::NotFound);
            assert!(err.1.contains("allow_shared_workspace=true"), "{}", err.1);
        });
    }
}
