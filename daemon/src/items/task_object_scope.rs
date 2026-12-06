//! Item authority beside the legacy task rule. No HTTP on the request path.
use crate::{config::TaskObjectScope, control::protocol::ErrorCode, state::DaemonState};
use cm_holder_proto::session_scope::session_key;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, io::Write};

pub type AuthResult = Result<(), (ErrorCode, String)>;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Holder {
    pub pid: String,
    pub member_id: Option<String>,
    pub role: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Item {
    pub id: i64,
    pub task_id: String,
    pub board: String,
    pub n: i64,
    pub holders: Vec<Holder>,
    pub admin_pids: Vec<String>,
    pub admin_members: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Snapshot {
    pub schema: u32,
    pub items: Vec<Item>,
}

impl Snapshot {
    pub fn parse(value: &serde_json::Value) -> Option<Self> {
        let snapshot: Self = serde_json::from_value(value.clone()).ok()?;
        let mut ids = HashSet::new();
        (snapshot.schema == 1
            && snapshot.items.iter().all(|i| {
                i.id > 0
                    && i.n > 0
                    && !i.task_id.is_empty()
                    && !i.board.is_empty()
                    && ids.insert(i.id)
            }))
        .then_some(snapshot)
    }
}

/// The caller's member, independent of main/assistant role. Item authority is
/// work authority, not session control and never approval authority.
fn caller_member<'a>(state: &'a DaemonState, caller: &str) -> Option<&'a str> {
    let cache = &state.session_scope_cache;
    cache
        .graph
        .sessions
        .get(&session_key(&cache.daemon_id, caller))
        .map(|s| s.member.as_str())
}

struct Answer {
    allowed: bool,
    reason: &'static str,
    items: Vec<serde_json::Value>,
}

fn item_answer(state: &DaemonState, caller: &str, task: Option<&str>, old: bool) -> Answer {
    let cache = &state.session_scope_cache;
    let pid = session_key(&cache.daemon_id, caller);
    let member = caller_member(state, caller);
    let items: Vec<&Item> = cache
        .task_objects
        .as_ref()
        .map(|s| {
            s.items
                .iter()
                .filter(|i| Some(i.task_id.as_str()) == task)
                .collect()
        })
        .unwrap_or_default();
    let refs = items
        .iter()
        .map(|i| serde_json::json!({"id":i.id,"board":i.board,"n":i.n}))
        .collect();
    let answer = |allowed, reason| Answer {
        allowed,
        reason,
        items: refs,
    };
    if state.lookup_session_any(caller).is_none() {
        return answer(false, "caller_not_in_registry");
    }
    if task.is_none() {
        return answer(false, "no_target_task");
    }
    if state
        .lookup_session_any(caller)
        .is_some_and(|s| s.global_perms)
    {
        return answer(true, "global_perms");
    }
    if cache.task_objects.is_none() {
        return answer(false, "item_cache_unavailable");
    }
    if items.is_empty() {
        return answer(old, "no_item_fallback");
    }
    for item in items {
        if item.admin_pids.iter().any(|p| p == &pid)
            || member.is_some_and(|m| {
                item.admin_members.iter().any(|a| a == m)
                    && cache.graph.members.get(m).is_some_and(|m| m.active)
            })
        {
            return answer(true, "board_admin");
        }
        for holder in &item.holders {
            if let (Some(caller), Some(holder)) = (member, holder.member_id.as_deref()) {
                if cache.graph.member_in_scope(caller, holder) {
                    return answer(
                        true,
                        if caller == holder {
                            "holder_member"
                        } else {
                            "holder_manager"
                        },
                    );
                }
            }
        }
    }
    answer(
        false,
        if member.is_some() {
            "outside_item_scope"
        } else {
            "caller_member_unknown"
        },
    )
}

/// Preserve the original error code and bytes in shadow/task_tree, including
/// taskless and reparent denials. Reparenting requires authority on both tasks.
/// `parent_old` is the old rule for the parent alone (for no-item fallback).
pub fn authorize(
    state: &DaemonState,
    caller: &str,
    method: &str,
    path: &str,
    task: Option<&str>,
    parent: Option<(&str, bool)>,
    target_old: bool,
    old: AuthResult,
) -> AuthResult {
    if state.config.task_object_scope == TaskObjectScope::TaskTree {
        return old;
    }
    let mut answer = item_answer(state, caller, task, target_old);
    let target_reason = answer.reason;
    let mut parent_reason = None;
    if let Some((parent, parent_old)) = parent {
        let parent_answer = item_answer(state, caller, Some(parent), parent_old);
        parent_reason = Some(parent_answer.reason);
        answer.items.extend(parent_answer.items);
        if answer.allowed && !parent_answer.allowed {
            answer.allowed = false;
            answer.reason = "new_parent_outside_item_scope";
        } else if parent_answer.reason == "no_item_fallback" && answer.allowed {
            answer.reason = "no_item_fallback";
        }
    }
    // No-item fallback is deliberately counted even when both rules agree;
    // step 5 needs these counts before retiring task authority altogether.
    if old.is_ok() != answer.allowed
        || target_reason == "no_item_fallback"
        || parent_reason == Some("no_item_fallback")
    {
        let row = serde_json::json!({
            "at": chrono::Utc::now().to_rfc3339(), "caller":caller,
            "caller_member":caller_member(state, caller), "method":method, "path":path,
            "task":task, "new_parent":parent.map(|p| p.0), "items":answer.items,
            "old_answer":old.is_ok(), "new_answer":answer.allowed,
            "old_error":old.as_ref().err().map(|(c, m)| serde_json::json!({"code":c,"message":m})),
            "reason":answer.reason, "target_reason":target_reason, "parent_reason":parent_reason, "mode":state.config.task_object_scope,
        });
        if let Err(e) = append_audit(&state.messaging_root.join("task-object-scope.jsonl"), &row) {
            eprintln!("cm-daemon: task-object scope audit write failed: {e}; record={row}");
        }
    }
    if state.config.task_object_scope != TaskObjectScope::Item {
        return old;
    }
    if answer.allowed {
        Ok(())
    } else {
        Err((
            ErrorCode::Unauthorized,
            format!(
                "task-object item scope: {} (task {})",
                answer.reason,
                task.unwrap_or("<none>")
            ),
        ))
    }
}

fn append_audit(path: &std::path::Path, row: &serde_json::Value) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(path)?;
    let mut bytes = serde_json::to_vec(row)?;
    bytes.push(b'\n');
    // One O_APPEND write per row. No store lock or API call; every row is
    // synced before returning so a brain restart retains the week's evidence.
    if file.write(&bytes)? != bytes.len() {
        return Err(std::io::ErrorKind::WriteZero.into());
    }
    file.sync_data()
}

/// Legacy native checks kept intact, including the historically missing global
/// bypass on the target. Shadow must return precisely these errors.
pub fn native_authorize(
    state: &DaemonState,
    caller_uid: Option<&str>,
    method: &str,
    explicit_task: Option<&str>,
    parent: Option<&str>,
) -> Result<String, (ErrorCode, String)> {
    let uid = caller_uid.ok_or((
        ErrorCode::Unauthorized,
        format!("{method} is callable only by Session callers"),
    ))?;
    let caller = state.sessions.get(uid).ok_or((
        ErrorCode::Unauthorized,
        format!("caller session '{}' not in daemon registry", uid),
    ))?;
    let task = explicit_task.or(caller.task_id.as_deref());
    let parent_old = parent.map(|p| {
        (
            p,
            caller.global_perms
                || caller
                    .task_id
                    .as_deref()
                    .is_some_and(|own| crate::control::auth::task_in_scope(state, p, own)),
        )
    });
    let old = (|| {
        let taskless = match method {
            "update_task" => {
                "taskless caller cannot update a task; use propose_task for top-level tasks"
            }
            "set_subtask_status" => {
                "taskless caller cannot set a task status; use propose_task for top-level tasks"
            }
            _ => "taskless caller cannot mark subtasks done",
        };
        let own = caller
            .task_id
            .as_deref()
            .ok_or((ErrorCode::Unauthorized, taskless.to_owned()))?;
        let task = task.unwrap_or(own);
        if !crate::control::auth::task_in_scope(state, task, own) {
            return Err((
                ErrorCode::Unauthorized,
                format!("task {} is not the caller's task or a descendant", task),
            ));
        }
        if let Some((parent, false)) = parent_old {
            return Err((ErrorCode::Unauthorized, format!(
                "update_task: new parent {parent} is not the caller's task or a descendant; a task can only be moved within your own tree")));
        }
        Ok(())
    })();
    let target_old = caller.task_id.as_deref().is_some_and(|own| {
        task.is_some_and(|task| crate::control::auth::task_in_scope(state, task, own))
    });
    authorize(
        state, uid, method, "native", task, parent_old, target_old, old,
    )?;
    task.map(str::to_owned).ok_or((
        ErrorCode::Unauthorized,
        "task-object scope: no target task".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SessionScope;
    use cm_holder_proto::session_scope::{Member, Role, Session};
    use serde_json::json;

    fn state(task: Option<&str>) -> (tempfile::TempDir, DaemonState) {
        let root = tempfile::tempdir().unwrap();
        let mut state = DaemonState::default();
        state.messaging_root = root.path().into();
        let mut params = crate::session::SpawnParams::new("caller", "caller", "/bin/sleep");
        params.args = vec!["3".into()];
        params.task_id = task.map(str::to_owned);
        state.sessions.insert(
            "caller".into(),
            crate::session::DaemonSession::spawn(params).unwrap(),
        );
        state.task_tree.insert("child".into(), Some("own".into()));
        state.task_tree.insert("own".into(), None);
        state.task_tree_pushed = true;
        let cache = &mut state.session_scope_cache;
        cache.daemon_id = "d".into();
        for (id, manager, org) in [
            ("lead", None, "o"),
            ("holder", Some("lead"), "o"),
            ("sibling", Some("lead"), "o"),
            ("alien", Some("lead"), "other"),
        ] {
            cache.graph.members.insert(
                id.into(),
                Member {
                    org_id: org.into(),
                    manager: manager.map(str::to_owned),
                    active: true,
                },
            );
        }
        cache.graph.sessions.insert(
            session_key("d", "caller"),
            Session {
                member: "holder".into(),
                role: Role::Assistant,
                spawned_by: None,
            },
        );
        cache.task_objects = Snapshot::parse(&json!({"schema":1,"items":[{
            "id":1,"board":"board","n":7,"task_id":"foreign",
            "holders":[{"pid":"agent:old:old","member_id":"holder","role":"reviewer"}],
            "admin_pids":["agent:d:admin"],"admin_members":["sibling"]
        }]}));
        (root, state)
    }
    fn deny() -> AuthResult {
        Err((ErrorCode::Unauthorized, "old bytes".into()))
    }
    fn rows(root: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(root.join("task-object-scope.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect()
    }

    #[test]
    fn shadow_preserves_native_errors_and_grants_byte_for_byte_in_both_session_modes() {
        let (_root, mut state) = state(Some("own"));
        for session_mode in [SessionScope::TaskTree, SessionScope::ManagerChain] {
            state.config.session_scope = session_mode;
            for method in ["update_task", "set_subtask_status", "mark_subtask_done"] {
                for task in ["own", "child", "foreign"] {
                    state.config.task_object_scope = TaskObjectScope::TaskTree;
                    let old = native_authorize(&state, Some("caller"), method, Some(task), None);
                    state.config.task_object_scope = TaskObjectScope::Shadow;
                    assert_eq!(
                        native_authorize(&state, Some("caller"), method, Some(task), None),
                        old
                    );
                }
                state.sessions.get_mut("caller").unwrap().task_id = None;
                state.config.task_object_scope = TaskObjectScope::TaskTree;
                let old = native_authorize(&state, Some("caller"), method, Some("foreign"), None);
                assert!(old.is_err());
                state.config.task_object_scope = TaskObjectScope::Shadow;
                assert_eq!(
                    native_authorize(&state, Some("caller"), method, Some("foreign"), None),
                    old
                );
                state.sessions.get_mut("caller").unwrap().task_id = Some("own".into());
            }
            state.config.task_object_scope = TaskObjectScope::TaskTree;
            let old = native_authorize(
                &state,
                Some("caller"),
                "update_task",
                Some("child"),
                Some("foreign"),
            );
            assert_eq!(old.as_ref().unwrap_err().1, "update_task: new parent foreign is not the caller's task or a descendant; a task can only be moved within your own tree");
            state.config.task_object_scope = TaskObjectScope::Shadow;
            assert_eq!(
                native_authorize(
                    &state,
                    Some("caller"),
                    "update_task",
                    Some("child"),
                    Some("foreign")
                ),
                old
            );
        }
    }

    #[test]
    fn item_authority_uses_all_holder_roles_and_manager_chain_across_replacement() {
        let (_root, mut state) = state(None);
        state.config.task_object_scope = TaskObjectScope::Item;
        for role in ["owner", "contributor", "reviewer", "approver", "holder"] {
            state
                .session_scope_cache
                .task_objects
                .as_mut()
                .unwrap()
                .items[0]
                .holders[0]
                .role = Some(role.into());
            assert!(native_authorize(
                &state,
                Some("caller"),
                "mark_subtask_done",
                Some("foreign"),
                None
            )
            .is_ok());
        }
        let source = session_key("d", "caller");
        state
            .session_scope_cache
            .graph
            .sessions
            .get_mut(&source)
            .unwrap()
            .member = "lead".into();
        assert!(native_authorize(
            &state,
            Some("caller"),
            "set_subtask_status",
            Some("foreign"),
            None
        )
        .is_ok());
        state
            .session_scope_cache
            .graph
            .sessions
            .get_mut(&source)
            .unwrap()
            .member = "alien".into();
        assert!(
            native_authorize(&state, Some("caller"), "update_task", Some("foreign"), None).is_err()
        );
        state
            .session_scope_cache
            .graph
            .members
            .get_mut("holder")
            .unwrap()
            .manager = Some("holder".into());
        state
            .session_scope_cache
            .graph
            .sessions
            .get_mut(&source)
            .unwrap()
            .member = "lead".into();
        assert!(
            native_authorize(&state, Some("caller"), "update_task", Some("foreign"), None).is_err()
        );
    }

    #[test]
    fn board_admin_and_global_bypass_but_unrelated_member_and_unknown_facts_deny() {
        let (_root, mut state) = state(None);
        state.config.task_object_scope = TaskObjectScope::Item;
        let source = session_key("d", "caller");
        state
            .session_scope_cache
            .graph
            .sessions
            .get_mut(&source)
            .unwrap()
            .member = "sibling".into();
        assert!(
            native_authorize(&state, Some("caller"), "update_task", Some("foreign"), None).is_ok()
        );
        state
            .session_scope_cache
            .task_objects
            .as_mut()
            .unwrap()
            .items[0]
            .admin_members
            .clear();
        assert!(
            native_authorize(&state, Some("caller"), "update_task", Some("foreign"), None).is_err()
        );
        state
            .session_scope_cache
            .task_objects
            .as_mut()
            .unwrap()
            .items[0]
            .admin_pids
            .push(source.clone());
        assert!(
            native_authorize(&state, Some("caller"), "update_task", Some("foreign"), None).is_ok()
        );
        state.session_scope_cache.task_objects = None;
        assert!(
            native_authorize(&state, Some("caller"), "update_task", Some("foreign"), None).is_err()
        );
        state.sessions.get_mut("caller").unwrap().global_perms = true;
        assert!(
            native_authorize(&state, Some("caller"), "update_task", Some("foreign"), None).is_ok()
        );
        state.config.task_object_scope = TaskObjectScope::Shadow;
        assert!(
            native_authorize(&state, Some("caller"), "update_task", Some("foreign"), None)
                .unwrap_err()
                .1
                .starts_with("taskless caller")
        );
    }

    #[test]
    fn no_item_falls_back_to_legacy_with_distinct_counts_even_on_agreement() {
        let (root, mut state) = state(Some("own"));
        state.config.task_object_scope = TaskObjectScope::Item;
        assert!(
            native_authorize(&state, Some("caller"), "update_task", Some("child"), None).is_ok()
        );
        assert!(native_authorize(
            &state,
            Some("caller"),
            "update_task",
            Some("unplaced"),
            None
        )
        .is_err());
        let rows = rows(root.path());
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r["reason"] == "no_item_fallback"));
        assert_eq!(rows[0]["old_answer"], true);
        assert_eq!(rows[1]["old_answer"], false);
    }

    #[test]
    fn disagreements_are_durable_and_include_both_directions_and_request_context() {
        let (root, mut state) = state(Some("own"));
        assert_eq!(
            authorize(
                &state,
                "caller",
                "update_task",
                "direct",
                Some("foreign"),
                None,
                true,
                Ok(())
            ),
            Ok(())
        );
        assert!(
            rows(root.path()).is_empty(),
            "no agreement spam for placed tasks"
        );
        assert_eq!(
            authorize(
                &state,
                "caller",
                "mark_subtask_done",
                "TUI",
                Some("foreign"),
                None,
                false,
                deny()
            ),
            deny()
        );
        state
            .session_scope_cache
            .task_objects
            .as_mut()
            .unwrap()
            .items[0]
            .holders
            .clear();
        assert_eq!(
            authorize(
                &state,
                "caller",
                "update_task",
                "direct",
                Some("foreign"),
                None,
                true,
                Ok(())
            ),
            Ok(())
        );
        let rows = rows(root.path());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["caller_member"], "holder");
        assert_eq!(rows[0]["method"], "mark_subtask_done");
        assert_eq!(rows[0]["path"], "TUI");
        assert_eq!(rows[0]["items"][0]["n"], 7);
        assert_eq!(rows[0]["old_answer"], false);
        assert_eq!(rows[0]["new_answer"], true);
        assert_eq!(rows[1]["old_answer"], true);
        assert_eq!(rows[1]["new_answer"], false);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(root.path().join("task-object-scope.jsonl"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn item_reparent_needs_authority_on_both_tasks() {
        let (_root, mut state) = state(Some("own"));
        state.config.task_object_scope = TaskObjectScope::Item;
        // Target is held. Parent has no item: old subtree rule decides it.
        assert!(native_authorize(
            &state,
            Some("caller"),
            "update_task",
            Some("foreign"),
            Some("child")
        )
        .is_ok());
        assert!(native_authorize(
            &state,
            Some("caller"),
            "update_task",
            Some("foreign"),
            Some("unplaced")
        )
        .is_err());
        let mut item = state
            .session_scope_cache
            .task_objects
            .as_ref()
            .unwrap()
            .items[0]
            .clone();
        item.id = 2;
        item.task_id = "unplaced".into();
        state
            .session_scope_cache
            .task_objects
            .as_mut()
            .unwrap()
            .items
            .push(item);
        assert!(native_authorize(
            &state,
            Some("caller"),
            "update_task",
            Some("foreign"),
            Some("unplaced")
        )
        .is_ok());
    }

    #[test]
    fn snapshot_rejects_partial_or_duplicate_replies() {
        assert!(Snapshot::parse(&json!({"schema":1})).is_none());
        assert!(Snapshot::parse(&json!({"schema":2,"items":[]})).is_none());
        let (_root, state) = state(None);
        let mut value =
            serde_json::to_value(state.session_scope_cache.task_objects.unwrap()).unwrap();
        let duplicate = value["items"][0].clone();
        value["items"].as_array_mut().unwrap().push(duplicate);
        assert!(Snapshot::parse(&value).is_none());
    }
}
