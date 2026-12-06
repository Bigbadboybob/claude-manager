//! Session-control authorization and the separate task-object scope walk.
//!
//! Session operations default to a complete, fail-static org snapshot. Main
//! sessions control their own member and its reports; assistants and workers
//! control only their spawner descendants. `session_scope = "task_tree"`
//! restores the previous task/workspace rule. The independent
//! `task_object_scope` setting shadows item authority for task writes. Shells
//! are Owner-only.

use crate::state::DaemonState;

thread_local! { static METHOD: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) }; }
/// Binds diagnostics to the current request, including nested dispatches.
pub struct MethodGuard(Option<String>);
pub fn method_guard(method: &str) -> MethodGuard {
    MethodGuard(METHOD.with(|m| m.replace(Some(method.to_owned()))))
}
impl Drop for MethodGuard {
    fn drop(&mut self) { METHOD.with(|m| { m.replace(self.0.take()); }); }
}

fn log_old_only(state: &DaemonState, caller_uid: &str, target_uid: &str) {
    let Some(caller) = state.lookup_session_any(caller_uid) else { return };
    let (task, workspace) = if let Some(t) = state.sessions.get(target_uid) {
        (t.task_id.as_deref(), Some(t.workspace_id.as_str()))
    } else if let Some(t) = state.tui_sessions.get(target_uid) {
        (t.task_id.as_deref(), t.workspace_id.as_deref())
    } else if let Some(t) = state.exited_tombstone(target_uid) {
        (t.task_id.as_deref(), Some(t.workspace_id.as_str()))
    } else { return };
    let old_allowed = caller.global_perms || caller_uid == target_uid || workspace.is_some_and(|ws|
        caller.workspace_id.as_deref().is_some_and(|cws| caller_reaches_target(state, &caller.task_id, cws, task, ws).is_allow()));
    if old_allowed {
        METHOD.with(|method| if let Some(method) = method.borrow().as_deref() {
            eprintln!("cm-daemon: session scope refused old-rule grant caller={caller_uid:?} target={target_uid:?} method={method:?}");
        });
    }
}

/// Outcome of the Session-caller authorization check. The error
/// variants carry concrete reasons rather than a single `Unauthorized`
/// — useful for diagnostics when an agent gets surprised by a
/// `Unauthorized` response. The dispatcher maps these into wire
/// `ErrorCode::Unauthorized` / `NotFound` responses.
#[derive(Debug, PartialEq, Eq)]
pub enum AuthDecision {
    /// Authorized. The dispatch arm proceeds to call the method body.
    Allow,
    /// Caller's uid doesn't correspond to a live session in the
    /// daemon's registry. Either the agent uses a stale uid (e.g. a
    /// post-restart agent against a daemon that doesn't know it) or
    /// it forged one. Wire-level: `Unauthorized`.
    CallerNotInRegistry,
    /// Caller is live but target isn't. Distinct from "caller not
    /// found" so diagnostics name the right side. Wire-level:
    /// `NotFound`.
    TargetNotInRegistry,
    /// Both live, but target is outside caller's scope (different
    /// workspace and not self). Wire-level: `Unauthorized`.
    OutOfScope,
    /// Tasked-caller path failed because `state.task_tree` is
    /// empty AND the TUI hasn't pushed yet (`task_tree_pushed ==
    /// false`). This is the startup-window race — the daemon has
    /// no way to evaluate descendant-task auth until the first
    /// `task.update_tree` arrives. Wire-level: `Conflict` so the
    /// caller knows it's retry-after-state-change rather than a
    /// permanent denial.
    TaskTreeNotYetSynced,
}

impl AuthDecision {
    /// True iff the dispatch arm should proceed. False on any
    /// negative outcome.
    pub fn is_allow(&self) -> bool {
        matches!(self, AuthDecision::Allow)
    }
}

/// Cap on the parent_task_id walk in
/// [`task_is_self_or_descendant_of`]. Defends against cycles or
/// pathologically deep trees — neither should occur in practice
/// but the auth check should not hang or stack-overflow if they
/// do. Mirrors `tui/src/control/methods.rs::MAX_TASK_DEPTH`.
pub const MAX_TASK_DEPTH: usize = 64;

/// Is `target_id` either equal to `ancestor_id` or a (transitive)
/// descendant of it via the `parent_task_id` chain in
/// `task_tree`? Walks up from `target_id` toward roots. Mirrors
/// `tui/src/control/methods.rs::task_is_self_or_descendant_of`.
///
/// Notes on the walk:
///   - `task_tree[child] = Some(parent)` means `child`'s parent
///     is `parent`. `task_tree[root] = None` means top-level.
///   - A `task_id` missing from `task_tree` is treated as a
///     top-level task with no parent — returns `target_id ==
///     ancestor_id` (self) and otherwise `false`. Safer than
///     assuming structure we don't have.
///   - Cycle detection: if the same `task_id` appears twice in
///     the walk, return false. Cap at `MAX_TASK_DEPTH` as a
///     belt-and-suspenders bound.
pub fn task_is_self_or_descendant_of(
    task_tree: &std::collections::HashMap<String, Option<String>>,
    target_id: &str,
    ancestor_id: &str,
) -> bool {
    walk_to_ancestor(|id| task_tree.get(id).cloned(), target_id, ancestor_id)
}

/// The parent of `task_id` as the daemon knows it: the pushed
/// `task_tree` (which carries agent-minted edges too), else the headless
/// refresher's planning reading (`crate::task_parent_refresh`). Never
/// fetches. `None` = unknown; `Some(None)` = top-level.
pub fn known_parent(state: &DaemonState, task_id: &str) -> Option<Option<String>> {
    if let Some(parent) = state.task_tree.get(task_id) {
        return Some(parent.clone());
    }
    state.planning_task_parents.get(task_id).map(|e| e.parent.clone())
}

/// [`task_is_self_or_descendant_of`] over everything the daemon knows:
/// the pushed tree, then the refresher's planning parents for a host no
/// TUI has pushed to lately. The chain must still reach `ancestor_id`,
/// the caller's own task; tasks it minted reach it through their
/// `agent_task_edges` entries in `task_tree`.
pub fn task_in_scope(state: &DaemonState, target_id: &str, ancestor_id: &str) -> bool {
    walk_to_ancestor(|id| known_parent(state, id), target_id, ancestor_id)
}

fn walk_to_ancestor(
    parent_of: impl Fn(&str) -> Option<Option<String>>,
    target_id: &str,
    ancestor_id: &str,
) -> bool {
    if target_id == ancestor_id {
        return true;
    }
    let mut cur = target_id.to_string();
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    for _ in 0..MAX_TASK_DEPTH {
        if !visited.insert(cur.clone()) {
            return false;
        }
        let parent = match parent_of(&cur) {
            Some(p) => p,
            None => return false,
        };
        let parent_id = match parent {
            Some(p) => p,
            None => return false,
        };
        if parent_id == ancestor_id {
            return true;
        }
        cur = parent_id;
    }
    false
}

/// Authorize a live session caller against a live target.
pub fn check_session_caller(
    state: &DaemonState,
    caller_uid: &str,
    target_uid: &str,
) -> AuthDecision {
    let caller = match state.sessions.get(caller_uid) {
        Some(s) => s,
        None => return AuthDecision::CallerNotInRegistry,
    };

    let target = match state.sessions.get(target_uid) {
        Some(s) => s,
        None => return AuthDecision::TargetNotInRegistry,
    };
    // Shells are Owner-only, even for globally privileged agent sessions.
    if state.config.session_scope == crate::config::SessionScope::ManagerChain {
        return if manager_reaches_any(state, caller_uid, target_uid) {
            AuthDecision::Allow
        } else {
            AuthDecision::OutOfScope
        };
    }
    if matches!(target.session_type.as_str(), "bash" | "shell") { return AuthDecision::OutOfScope; }
    if caller_uid == target_uid || caller.global_perms { return AuthDecision::Allow; }
    caller_reaches_target(
        state, &caller.task_id, &caller.workspace_id,
        target.task_id.as_deref(), &target.workspace_id,
    )
}

/// Manager-chain decision for a live, viewer-owned, or exited session row.
pub fn manager_reaches_any(state: &DaemonState, caller_uid: &str, target_uid: &str) -> bool {
    let Some(caller) = state.sessions.get(caller_uid) else { return false };
    let kind = state.sessions.get(target_uid).map(|s| s.session_type.as_str())
        .or_else(|| state.tui_sessions.get(target_uid).and_then(|s| s.session_type.as_deref()))
        .or_else(|| state.exited_tombstone(target_uid).map(|t| t.session_type.as_str()));
    let Some(kind) = kind else { return false };
    let allowed = !matches!(kind, "bash" | "shell") && (caller_uid == target_uid || caller.global_perms || state.session_scope_cache.reaches_local(state, caller_uid, target_uid));
    if !allowed { log_old_only(state, caller_uid, target_uid); }
    allowed
}

/// Scope for the legacy TUI mirror, including TUI-owned rows.
pub fn check_any_session_caller(state: &DaemonState, caller_uid: &str, target_uid: &str) -> bool {
    let Some(caller) = state.lookup_session_any(caller_uid) else { return false };
    let target = state.lookup_session_any(target_uid);
    let tomb = state.exited_tombstone(target_uid);
    let (task, workspace, shell) = if let Some(target) = target {
        let kind = state.sessions.get(target_uid).map(|s| s.session_type.as_str())
            .or_else(|| state.tui_sessions.get(target_uid).and_then(|s| s.session_type.as_deref()));
        let Some(kind) = kind else { return false };
        (target.task_id, target.workspace_id, matches!(kind, "bash" | "shell"))
    } else if let Some(t) = tomb {
        (t.task_id.clone(), Some(t.workspace_id.clone()), matches!(t.session_type.as_str(), "bash" | "shell"))
    } else { return false };
    if shell {
        if state.config.session_scope == crate::config::SessionScope::ManagerChain { log_old_only(state, caller_uid, target_uid); }
        return false;
    }
    if caller_uid == target_uid || caller.global_perms { return true; }
    if state.config.session_scope == crate::config::SessionScope::ManagerChain {
        let allowed = state.session_scope_cache.reaches_local(state, caller_uid, target_uid);
        if !allowed { log_old_only(state, caller_uid, target_uid); }
        return allowed;
    }
    workspace.as_deref().is_some_and(|ws| caller.workspace_id.as_deref().is_some_and(|cws|
        caller_reaches_target(state, &caller.task_id, cws, task.as_deref(), ws).is_allow()))
}

/// Apply the same scope to a retained exited session.
pub fn check_session_caller_for_exited(
    state: &DaemonState,
    caller_uid: &str,
    target_uid: &str,
    target_task_id: Option<&str>,
    target_workspace_id: &str,
) -> AuthDecision {
    let caller = match state.sessions.get(caller_uid) {
        Some(s) => s,
        None => return AuthDecision::CallerNotInRegistry,
    };
    if state.config.session_scope == crate::config::SessionScope::ManagerChain {
        return if manager_reaches_any(state, caller_uid, target_uid) { AuthDecision::Allow } else { AuthDecision::OutOfScope };
    }
    if state.exited_tombstone(target_uid).is_some_and(|t| matches!(t.session_type.as_str(), "bash" | "shell")) { return AuthDecision::OutOfScope; }
    if caller_uid == target_uid || caller.global_perms { return AuthDecision::Allow; }
    caller_reaches_target(state, &caller.task_id, &caller.workspace_id,
        target_task_id, target_workspace_id)
}

/// Core scope rule shared by the live ([`check_session_caller`]) and exited
/// ([`check_session_caller_for_exited`]) target paths: a tasked caller reaches
/// any same-or-descendant task (no workspace constraint — branch-mode subtasks
/// land in child workspaces); a taskless caller reaches the same workspace only.
fn caller_reaches_target(
    state: &DaemonState,
    caller_task_id: &Option<String>,
    caller_workspace_id: &str,
    target_task_id: Option<&str>,
    target_workspace_id: &str,
) -> AuthDecision {
    match caller_task_id {
        Some(caller_task) => {
            // Tasked caller — purely task-tree, no workspace
            // constraint (branch-mode subtasks land in child
            // workspaces). Target MUST have a task_id; a tasked
            // caller cannot reach a taskless target.
            match target_task_id {
                Some(target_task) => {
                    if task_in_scope(state, target_task, caller_task) {
                        AuthDecision::Allow
                    } else if state.task_tree.is_empty()
                        && !state.task_tree_pushed
                        && target_task != caller_task
                    {
                        // The walk failed and we genuinely don't
                        // know whether the target is a descendant
                        // — the TUI snapshot hasn't landed yet.
                        // Surface as retryable rather than a
                        // definitive denial. (If the tree is
                        // non-empty OR was deliberately pushed as
                        // empty, the answer is a confident "no"
                        // and OutOfScope is correct.) Self-task
                        // short-circuits in
                        // `task_is_self_or_descendant_of` so we
                        // only reach here for cross-task targets.
                        AuthDecision::TaskTreeNotYetSynced
                    } else {
                        AuthDecision::OutOfScope
                    }
                }
                None => AuthDecision::OutOfScope,
            }
        }
        None => {
            // Taskless caller (`A-n` shape) — same-workspace
            // rule. Mirrors TUI's `None => caller_wi == target_wi`.
            if caller_workspace_id == target_workspace_id {
                AuthDecision::Allow
            } else {
                AuthDecision::OutOfScope
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{DaemonSession, SpawnParams};
    use crate::state::DaemonState;

    /// Build a minimal `DaemonSession` for auth tests without
    /// spawning a real PTY. Uses SpawnParams + PendingSession +
    /// arm_reaper against /bin/sleep so the session has a real
    /// pid; we don't actually use the PTY here.
    fn make_session(uid: &str, workspace_id: &str) -> DaemonSession {
        make_session_tasked(uid, workspace_id, None)
    }

    /// Variant with explicit `task_id`. Sub-2a test helper for
    /// the descendant-task-tree branch.
    fn make_session_tasked(
        uid: &str,
        workspace_id: &str,
        task_id: Option<&str>,
    ) -> DaemonSession {
        let mut p = SpawnParams::new(uid, format!("test-{}", uid), "/bin/sleep");
        p.args = vec!["3".to_string()];
        p.workspace_id = workspace_id.to_string();
        p.task_id = task_id.map(str::to_string);
        let pending = crate::session::PendingSession::spawn(p)
            .expect("test PendingSession::spawn");
        pending
            .arm_reaper(None)
            .expect("test arm_reaper")
    }

    fn state_with(sessions: Vec<DaemonSession>) -> DaemonState {
        let mut state = DaemonState::new();
        state.config.session_scope = crate::config::SessionScope::TaskTree;
        for s in sessions {
            state.sessions.insert(s.uid.clone(), s);
        }
        state
    }

    fn manager_state() -> DaemonState {
        use cm_holder_proto::session_scope::{Member, Role, Session, session_key};
        let mut state = state_with(vec![make_session("lead", "w1"), make_session("assistant", "w1"),
            make_session("sibling", "w1"), make_session("worker", "w2"), make_session("new", "w2")]);
        state.config.session_scope = crate::config::SessionScope::ManagerChain;
        let cache = &mut state.session_scope_cache;
        cache.daemon_id = "host".into();
        cache.graph.members.insert("lead-member".into(), Member { org_id: "org".into(), manager: None, active: true });
        cache.graph.members.insert("report".into(), Member { org_id: "org".into(), manager: Some("lead-member".into()), active: true });
        for (uid, member, role, parent) in [
            ("lead", "lead-member", Role::Main, None),
            ("assistant", "lead-member", Role::Assistant, Some("lead")),
            ("sibling", "lead-member", Role::Assistant, Some("lead")),
            ("worker", "report", Role::Worker, None),
        ] {
            cache.graph.sessions.insert(session_key("host", uid), Session { member: member.into(), role,
                spawned_by: parent.map(|p| session_key("host", p)) });
        }
        state
    }

    #[test]
    fn manager_chain_scope_and_rollback() {
        let mut state = manager_state();
        assert_eq!(check_session_caller(&state, "lead", "worker"), AuthDecision::Allow);
        assert_eq!(check_session_caller(&state, "assistant", "sibling"), AuthDecision::OutOfScope);
        assert_eq!(check_session_caller(&state, "lead", "new"), AuthDecision::OutOfScope);
        state.sessions.get_mut("assistant").unwrap().global_perms = true;
        assert_eq!(check_session_caller(&state, "assistant", "worker"), AuthDecision::Allow);
        state.sessions.get_mut("assistant").unwrap().global_perms = false;
        state.config.session_scope = crate::config::SessionScope::TaskTree;
        assert_eq!(check_session_caller(&state, "assistant", "sibling"), AuthDecision::Allow);
        assert_eq!(check_session_caller(&state, "lead", "worker"), AuthDecision::OutOfScope);
        state.sessions.get_mut("worker").unwrap().session_type = "bash".into();
        state.sessions.get_mut("assistant").unwrap().global_perms = true;
        assert_eq!(check_session_caller(&state, "assistant", "worker"), AuthDecision::OutOfScope);
    }

    #[test]
    fn listings_and_transcript_resolution_use_the_same_scope() {
        let state = std::sync::Arc::new(std::sync::Mutex::new(manager_state()));
        let rows = crate::control::methods::list_sessions(&state, &serde_json::Value::Null, Some("lead")).unwrap();
        let uids = rows.as_array().unwrap().iter().filter_map(|row| row["session_uid"].as_str()).collect::<Vec<_>>();
        assert!(uids.contains(&"worker"));
        assert!(!uids.contains(&"new"));
        let rows = crate::control::methods::list_sessions(&state, &serde_json::Value::Null, Some("assistant")).unwrap();
        let uids = rows.as_array().unwrap().iter().filter_map(|row| row["session_uid"].as_str()).collect::<Vec<_>>();
        assert!(!uids.contains(&"sibling"));
        let denied = crate::control::methods::resolve_authorized_session(&state,
            &serde_json::json!({"session_uid": "sibling"}), Some("assistant"));
        assert!(denied.is_err());
    }

    #[test]
    fn failed_refresh_keeps_org_scope_and_honors_live_spawner() {
        let mut initial = manager_state();
        let report_main = make_session("report-main", "w2");
        initial.sessions.insert("report-main".into(), report_main);
        initial.session_scope_cache.graph.sessions.insert(
            cm_holder_proto::session_scope::session_key("host", "report-main"),
            cm_holder_proto::session_scope::Session { member: "report".into(),
                role: cm_holder_proto::session_scope::Role::Main, spawned_by: None });
        let state = std::sync::Arc::new(std::sync::Mutex::new(initial));
        // No messaging/API connection: refresh cannot install a new graph.
        assert!(!crate::items::session_scope::refresh(&state));
        let mut state = state.lock().unwrap();
        assert_eq!(check_session_caller(&state, "lead", "worker"), AuthDecision::Allow);
        assert_eq!(check_session_caller(&state, "lead", "new"), AuthDecision::OutOfScope);
        // The new worker is absent from the snapshot, but its local spawner
        // link is authoritative even while the API is unavailable.
        state.sessions.get_mut("new").unwrap().managed_by_uid = Some("lead".into());
        assert_eq!(check_session_caller(&state, "lead", "new"), AuthDecision::Allow);
        state.sessions.get_mut("new").unwrap().managed_by_uid = Some("assistant".into());
        assert_eq!(check_session_caller(&state, "assistant", "new"), AuthDecision::Allow);
        state.session_scope_cache.graph.sessions.remove(&cm_holder_proto::session_scope::session_key("host", "assistant"));
        assert_eq!(check_session_caller(&state, "assistant", "new"), AuthDecision::Allow,
            "an assistant spawned since the last snapshot retains its local children during an outage");
        assert_eq!(check_session_caller(&state, "sibling", "new"), AuthDecision::OutOfScope);
        state.sessions.get_mut("new").unwrap().managed_by_uid = Some("report-main".into());
        assert_eq!(check_session_caller(&state, "lead", "new"), AuthDecision::Allow);
    }

    #[test]
    fn continuous_lead_can_explicitly_close_its_spawned_worker() {
        let mut state = manager_state();
        state.sessions.get_mut("lead").unwrap().continuous_task_id = Some("continuous-team".into());
        let worker = state.sessions.get_mut("new").unwrap();
        worker.managed_by_uid = Some("lead".into());
        crate::assistants::stamp(&mut worker.org, "lead-member", crate::assistants::WORKER, "spawn:lead");
        let state = std::sync::Arc::new(std::sync::Mutex::new(state));
        crate::control::methods::kill_session(&state, &serde_json::json!({"session_uid":"new"}), Some("lead")).unwrap();
        assert!(state.lock().unwrap().sessions["new"].last_exit.operator_kill_requested());
    }

    #[test]
    fn session_launch_manager_metadata_does_not_grant_control() {
        let parent = make_session_tasked("ts-parent", "ws-parent", Some("task-parent"));
        let mut child = make_session_tasked("ts-child", "ws-child", Some("task-child"));
        child.managed_by_uid = Some("ts-parent".into());
        let mut state = state_with(vec![parent, child]);
        state.task_tree.insert("task-parent".into(), None);
        state.task_tree.insert("task-child".into(), None);
        assert_eq!(check_session_caller(&state, "ts-parent", "ts-child"), AuthDecision::OutOfScope);
        state.task_tree.insert("task-child".into(), Some("task-parent".into()));
        assert_eq!(check_session_caller(&state, "ts-parent", "ts-child"), AuthDecision::Allow);
        state.task_tree.clear();
        state.sessions.get_mut("ts-parent").unwrap().global_perms = true;
        assert_eq!(check_session_caller(&state, "ts-parent", "ts-child"), AuthDecision::Allow);
        assert_eq!(check_session_caller(&state, "absent", "ts-child"), AuthDecision::CallerNotInRegistry);
    }

    #[test]
    fn self_call_is_allowed() {
        let s = make_session("ts-self", "ws-x");
        let state = state_with(vec![s]);
        assert_eq!(
            check_session_caller(&state, "ts-self", "ts-self"),
            AuthDecision::Allow,
        );
    }

    // ============================================================
    // Sub-2a TUI-mirror tests: taskless and tasked regimes.
    //
    // Taskless caller → same-workspace rule (mirrors TUI
    //   `caller_authorized_for`'s `None` arm).
    // Tasked caller → purely task-tree, no workspace constraint
    //   (mirrors the `Some(task_id) => …unwrap_or(false)` arm).
    // Tasked caller targeting a taskless target → OutOfScope
    //   (the TUI rule's `.unwrap_or(false)` for missing
    //   target_task_id).
    // ============================================================

    /// Taskless caller, same workspace → Allow. Round-1 review
    /// caught this as widening for *task-bound* callers; sub-2a
    /// preserves the TUI's taskless-caller semantics where
    /// same-workspace IS authorized (the `A-n` shape).
    #[test]
    fn taskless_caller_same_workspace_sibling_is_allowed() {
        let a = make_session("ts-a", "ws-shared");
        let b = make_session("ts-b", "ws-shared");
        let state = state_with(vec![a, b]);
        assert_eq!(
            check_session_caller(&state, "ts-a", "ts-b"),
            AuthDecision::Allow,
            "TUI rule: taskless caller can reach any session in the same workspace",
        );
    }

    /// Taskless caller, different workspace → OutOfScope.
    #[test]
    fn taskless_caller_cross_workspace_sibling_is_out_of_scope() {
        let a = make_session("ts-a", "ws-1");
        let b = make_session("ts-b", "ws-2");
        let state = state_with(vec![a, b]);
        assert_eq!(
            check_session_caller(&state, "ts-a", "ts-b"),
            AuthDecision::OutOfScope,
        );
    }

    /// Tasked caller targeting same-task target → Allow.
    /// Task-tree branch of the TUI rule.
    #[test]
    fn tasked_caller_same_task_target_is_allowed() {
        let a = make_session_tasked("ts-a", "ws-1", Some("task-shared"));
        let b = make_session_tasked("ts-b", "ws-2", Some("task-shared"));
        let state = state_with(vec![a, b]);
        // Note: different workspaces — tasked caller doesn't care.
        assert_eq!(
            check_session_caller(&state, "ts-a", "ts-b"),
            AuthDecision::Allow,
        );
    }

    /// Tasked caller targeting a DESCENDANT task → Allow.
    /// Walks `task_tree` to verify the parent_task_id chain
    /// reaches the caller's task.
    #[test]
    fn tasked_caller_descendant_target_is_allowed() {
        let parent = make_session_tasked("ts-parent", "ws-1", Some("task-parent"));
        let child = make_session_tasked("ts-child", "ws-1", Some("task-child"));
        let mut state = state_with(vec![parent, child]);
        state.task_tree.insert("task-parent".into(), None);
        state.task_tree.insert("task-child".into(), Some("task-parent".into()));
        assert_eq!(
            check_session_caller(&state, "ts-parent", "ts-child"),
            AuthDecision::Allow,
        );
    }

    /// Reverse direction: child task cannot reach parent
    /// (descendant only, not ancestor).
    #[test]
    fn tasked_caller_cannot_reach_ancestor_target() {
        let parent = make_session_tasked("ts-parent", "ws-1", Some("task-parent"));
        let child = make_session_tasked("ts-child", "ws-1", Some("task-child"));
        let mut state = state_with(vec![parent, child]);
        state.task_tree.insert("task-parent".into(), None);
        state.task_tree.insert("task-child".into(), Some("task-parent".into()));
        assert_eq!(
            check_session_caller(&state, "ts-child", "ts-parent"),
            AuthDecision::OutOfScope,
            "descendant rule is one-directional — children can't reach parents",
        );
    }

    /// Tasked caller, sibling task (shared parent) → OutOfScope.
    /// The TUI rule walks from target UP; siblings share an
    /// ancestor but neither is the other's descendant.
    #[test]
    fn tasked_caller_sibling_task_target_is_out_of_scope() {
        let a = make_session_tasked("ts-a", "ws-1", Some("task-a"));
        let b = make_session_tasked("ts-b", "ws-1", Some("task-b"));
        let mut state = state_with(vec![a, b]);
        state.task_tree.insert("task-parent".into(), None);
        state.task_tree.insert("task-a".into(), Some("task-parent".into()));
        state.task_tree.insert("task-b".into(), Some("task-parent".into()));
        assert_eq!(
            check_session_caller(&state, "ts-a", "ts-b"),
            AuthDecision::OutOfScope,
        );
    }

    /// Tasked caller targeting a TASKLESS target → OutOfScope.
    /// Mirrors TUI rule's `.unwrap_or(false)` — a tasked caller
    /// cannot reach taskless targets.
    #[test]
    fn tasked_caller_cannot_reach_taskless_target() {
        let tasked = make_session_tasked("ts-tasked", "ws-1", Some("task-x"));
        let taskless = make_session_tasked("ts-taskless", "ws-1", None);
        let state = state_with(vec![tasked, taskless]);
        assert_eq!(
            check_session_caller(&state, "ts-tasked", "ts-taskless"),
            AuthDecision::OutOfScope,
        );
    }

    /// Same-workspace tasked siblings WITHOUT a shared task
    /// tree → OutOfScope. This is the round-1 widening that
    /// must NOT be reintroduced: tasked callers don't get
    /// workspace-scope fall-back.
    #[test]
    fn tasked_caller_same_workspace_unrelated_task_is_out_of_scope() {
        let a = make_session_tasked("ts-a", "ws-shared", Some("task-a"));
        let b = make_session_tasked("ts-b", "ws-shared", Some("task-b"));
        let mut state = state_with(vec![a, b]);
        // No parent_task_id links → tasks are independent.
        state.task_tree.insert("task-a".into(), None);
        state.task_tree.insert("task-b".into(), None);
        assert_eq!(
            check_session_caller(&state, "ts-a", "ts-b"),
            AuthDecision::OutOfScope,
            "tasked callers must NOT get workspace-scope fall-back \
             (round-1 widening lesson — TUI rule has no such fallback)",
        );
    }

    /// Build a session with `global_perms = true`. Global callers
    /// short-circuit the scope rule for any target.
    fn make_session_global(
        uid: &str,
        workspace_id: &str,
        task_id: Option<&str>,
    ) -> DaemonSession {
        let mut p = SpawnParams::new(uid, format!("test-{}", uid), "/bin/sleep");
        p.args = vec!["3".to_string()];
        p.workspace_id = workspace_id.to_string();
        p.task_id = task_id.map(str::to_string);
        p.global_perms = true;
        let pending = crate::session::PendingSession::spawn(p)
            .expect("test PendingSession::spawn");
        pending.arm_reaper(None).expect("test arm_reaper")
    }

    // ============================================================
    // Global-perms grant: a global caller reaches ANY target,
    // bypassing the task-tree / workspace scope rule. The
    // foundational gates (caller-exists, target-exists) still
    // apply. Non-global callers must be entirely unaffected.
    // ============================================================

    /// Global caller reaches a target in a different workspace
    /// (a normal taskless caller would be OutOfScope here).
    #[test]
    fn global_caller_reaches_cross_workspace_target() {
        let g = make_session_global("ts-g", "ws-1", None);
        let b = make_session("ts-b", "ws-2");
        let state = state_with(vec![g, b]);
        assert_eq!(
            check_session_caller(&state, "ts-g", "ts-b"),
            AuthDecision::Allow,
        );
    }

    /// Global caller reaches an unrelated task's session (a normal
    /// tasked caller would be OutOfScope — no descendant link).
    #[test]
    fn global_caller_reaches_unrelated_task_target() {
        let g = make_session_global("ts-g", "ws-1", Some("task-g"));
        let b = make_session_tasked("ts-b", "ws-2", Some("task-unrelated"));
        let mut state = state_with(vec![g, b]);
        state.task_tree.insert("task-g".into(), None);
        state.task_tree.insert("task-unrelated".into(), None);
        state.task_tree_pushed = true;
        assert_eq!(
            check_session_caller(&state, "ts-g", "ts-b"),
            AuthDecision::Allow,
        );
    }

    /// Global caller acting on a missing live target still gets a
    /// clean `TargetNotInRegistry` — the grant skips scope, not the
    /// existence gate.
    #[test]
    fn global_caller_still_gets_target_not_in_registry_for_missing_target() {
        let g = make_session_global("ts-g", "ws-1", None);
        let state = state_with(vec![g]);
        assert_eq!(
            check_session_caller(&state, "ts-g", "ts-missing"),
            AuthDecision::TargetNotInRegistry,
        );
    }

    /// Global caller can read any EXITED session's final output,
    /// regardless of task/workspace.
    #[test]
    fn global_caller_reaches_arbitrary_exited_target() {
        let g = make_session_global("ts-g", "ws-1", Some("task-g"));
        let state = state_with(vec![g]);
        assert_eq!(
            check_session_caller_for_exited(
                &state,
                "ts-g",
                "ts-dead",
                Some("task-unrelated"),
                "ws-other",
            ),
            AuthDecision::Allow,
        );
    }

    /// Regression guard: the grant must NOT widen non-global
    /// callers — a normal taskless caller is still OutOfScope for a
    /// cross-workspace target.
    #[test]
    fn non_global_caller_cross_workspace_still_denied() {
        let a = make_session("ts-a", "ws-1");
        let b = make_session("ts-b", "ws-2");
        let state = state_with(vec![a, b]);
        assert_eq!(
            check_session_caller(&state, "ts-a", "ts-b"),
            AuthDecision::OutOfScope,
        );
    }

    /// Empty task_tree + tasked caller: same-task target is
    /// always Allow (self-or-self short-circuit), cross-task target
    /// depends on whether the TUI has pushed yet.
    ///
    /// Startup-window race (`!task_tree_pushed`): cross-task →
    /// `TaskTreeNotYetSynced` so the agent retries instead of
    /// seeing a permanent denial for what would normally be a
    /// valid descendant call.
    ///
    /// Steady-state empty tree (`task_tree_pushed = true`, e.g.
    /// TUI pushed `tasks: []`): cross-task → `OutOfScope`. The
    /// TUI is saying "no tasks exist" and the daemon should treat
    /// that as a confident denial.
    #[test]
    fn tasked_caller_empty_task_tree_only_allows_same_task() {
        let a = make_session_tasked("ts-a", "ws-1", Some("task-shared"));
        let b = make_session_tasked("ts-b", "ws-1", Some("task-shared"));
        let state = state_with(vec![a, b]);
        // task_tree is empty — no parent_task_id info available.
        assert_eq!(
            check_session_caller(&state, "ts-a", "ts-b"),
            AuthDecision::Allow,
            "same task_id is the only descendant relationship the empty tree can prove",
        );
        // Different tasks, empty tree, NOT pushed (startup window)
        // → TaskTreeNotYetSynced, the retryable error.
        let c = make_session_tasked("ts-c", "ws-1", Some("task-different"));
        let mut state2 = state_with(vec![
            make_session_tasked("ts-a", "ws-1", Some("task-shared")),
            c,
        ]);
        assert!(!state2.task_tree_pushed);
        assert_eq!(
            check_session_caller(&state2, "ts-a", "ts-c"),
            AuthDecision::TaskTreeNotYetSynced,
            "before the TUI's first task.update_tree push, cross-task auth \
             can't be evaluated yet — return a retryable Conflict-class error",
        );
        // Different tasks, empty tree, pushed (TUI says no tasks)
        // → OutOfScope, a confident denial.
        state2.task_tree_pushed = true;
        assert_eq!(
            check_session_caller(&state2, "ts-a", "ts-c"),
            AuthDecision::OutOfScope,
            "after the TUI's push of an empty tree, cross-task auth is a \
             definitive denial (the TUI is saying no tasks exist)",
        );
        // Empty tree — no parent_task_id info.
        assert_eq!(state2.task_tree.len(), 0);
        assert_eq!(
            check_session_caller(&state2, "ts-a", "ts-c"),
            AuthDecision::OutOfScope,
        );
        let _ = state2.task_tree.insert("placeholder".into(), None);
    }

    #[test]
    fn missing_caller_surfaces_not_in_registry() {
        let b = make_session("ts-b", "ws-x");
        let state = state_with(vec![b]);
        assert_eq!(
            check_session_caller(&state, "ts-missing", "ts-b"),
            AuthDecision::CallerNotInRegistry,
        );
    }

    #[test]
    fn missing_target_with_live_caller_surfaces_target_not_in_registry() {
        let a = make_session("ts-a", "ws-x");
        let state = state_with(vec![a]);
        assert_eq!(
            check_session_caller(&state, "ts-a", "ts-target-missing"),
            AuthDecision::TargetNotInRegistry,
        );
    }

    /// Self-acts on a missing caller must NOT short-circuit — the
    /// caller-existence check is foundational and surfaces first.
    /// Pre-fix this would return Allow for a stale uid that's the
    /// same on both sides; the post-fix version reports
    /// CallerNotInRegistry which the dispatcher maps to
    /// `Unauthorized`.
    #[test]
    fn self_call_with_missing_caller_does_not_short_circuit() {
        let state = state_with(vec![]);
        assert_eq!(
            check_session_caller(&state, "ts-ghost", "ts-ghost"),
            AuthDecision::CallerNotInRegistry,
        );
    }

    // ============================================================
    // task_is_self_or_descendant_of — pure walk tests.
    // ============================================================

    fn make_tree(pairs: &[(&str, Option<&str>)]) -> std::collections::HashMap<String, Option<String>> {
        pairs
            .iter()
            .map(|(t, p)| (t.to_string(), p.map(str::to_string)))
            .collect()
    }

    #[test]
    fn task_walk_self_is_descendant_of_self() {
        let tree = make_tree(&[]);
        assert!(task_is_self_or_descendant_of(&tree, "task-a", "task-a"));
    }

    #[test]
    fn task_walk_direct_child_reaches_parent() {
        let tree = make_tree(&[("task-parent", None), ("task-child", Some("task-parent"))]);
        assert!(task_is_self_or_descendant_of(&tree, "task-child", "task-parent"));
    }

    #[test]
    fn task_walk_grandchild_reaches_grandparent() {
        let tree = make_tree(&[
            ("a", None),
            ("b", Some("a")),
            ("c", Some("b")),
        ]);
        assert!(task_is_self_or_descendant_of(&tree, "c", "a"));
    }

    #[test]
    fn task_walk_parent_is_not_descendant_of_child() {
        let tree = make_tree(&[("task-parent", None), ("task-child", Some("task-parent"))]);
        assert!(!task_is_self_or_descendant_of(&tree, "task-parent", "task-child"));
    }

    #[test]
    fn task_walk_siblings_not_descendants_of_each_other() {
        let tree = make_tree(&[
            ("p", None),
            ("a", Some("p")),
            ("b", Some("p")),
        ]);
        assert!(!task_is_self_or_descendant_of(&tree, "a", "b"));
        assert!(!task_is_self_or_descendant_of(&tree, "b", "a"));
    }

    #[test]
    fn task_walk_missing_target_returns_false() {
        let tree = make_tree(&[("ancestor", None)]);
        // Target not in tree, target != ancestor → false.
        assert!(!task_is_self_or_descendant_of(&tree, "unknown", "ancestor"));
        // Target == ancestor short-circuits to true regardless.
        assert!(task_is_self_or_descendant_of(&tree, "unknown", "unknown"));
    }

    #[test]
    fn task_walk_cycle_does_not_hang() {
        // Pathological tree with a cycle. The walk should
        // terminate (via visited-set OR MAX_TASK_DEPTH cap) and
        // return false rather than spin forever.
        let tree = make_tree(&[
            ("a", Some("b")),
            ("b", Some("a")),
        ]);
        let res = task_is_self_or_descendant_of(&tree, "a", "c");
        assert!(!res, "cycle must not produce a phantom positive");
    }

    #[test]
    fn task_walk_max_depth_terminates() {
        // Build a chain longer than MAX_TASK_DEPTH. The walk
        // should bail at the cap.
        let mut pairs: Vec<(String, Option<String>)> = Vec::new();
        pairs.push(("t-0".into(), None));
        for i in 1..(MAX_TASK_DEPTH + 10) {
            pairs.push((format!("t-{}", i), Some(format!("t-{}", i - 1))));
        }
        let tree: std::collections::HashMap<String, Option<String>> =
            pairs.into_iter().collect();
        // The deepest task is well past the cap; the walk
        // should bail and return false despite there being a
        // valid chain (the cap exists to prevent unbounded
        // work on adversarial trees).
        let deepest = format!("t-{}", MAX_TASK_DEPTH + 9);
        assert!(
            !task_is_self_or_descendant_of(&tree, &deepest, "t-0"),
            "MAX_TASK_DEPTH cap must defend against unbounded walks",
        );
    }

    /// Pin `AuthDecision::is_allow()` against EVERY variant.
    /// For the `Allow` branch the test drives through the
    /// self-call code path (the only Allow source under sub-1's
    /// self-only rule) so this stays load-bearing under future
    /// refactors of `check_session_caller`.
    #[test]
    fn is_allow_helper_matches_variant() {
        // Allow: derived from the self-call path — sub-1's only
        // Allow source. If a future refactor reintroduces
        // same-workspace=Allow without a descendant check, the
        // `same_workspace_sibling_is_out_of_scope_pending_task_plumbing`
        // test catches it; this one just pins that the
        // is_allow() helper agrees with the Allow variant.
        let s = make_session("ts-self-helper", "ws-x");
        let state = state_with(vec![s]);
        let allow_decision = check_session_caller(&state, "ts-self-helper", "ts-self-helper");
        assert_eq!(allow_decision, AuthDecision::Allow);
        assert!(allow_decision.is_allow());

        // Negative variants — pure variant-shape pins.
        assert!(!AuthDecision::CallerNotInRegistry.is_allow());
        assert!(!AuthDecision::TargetNotInRegistry.is_allow());
        assert!(!AuthDecision::OutOfScope.is_allow());
    }
}
