//! "Finishing work never kills an employee" (doc/org-model.md §7.1, S3).
//!
//! Two protections, advertised to the planning API as `lifecycle_guard_v1`:
//!
//! * A **board-originated close** (the status mirror writes `done` with
//!   `metadata.terminal_via = "item"`) never arms the terminal sweep against
//!   non-ephemeral sessions, whatever their workspace kind. S0b records kinds
//!   in the workspace's `org.workspace_kind`: new isolated/branch-mode mints
//!   are `ephemeral`, everything older is *unclassified*, so such a close
//!   only unassigns the sessions of an unclassified workspace.
//! * **Every teardown path protects members**: the periodic sweep and
//!   `mark_subtask_done` skip a member's main session and never remove a
//!   `home`, `stream` or pinned workspace. Ephemeral and unclassified
//!   workspaces keep today's teardown.
//!
//! Members' assistants (O5) get the same protection as main sessions; see
//! [`crate::assistants`] (`assistant_guard_v1`).
//!
//! The API turns central status mirroring on for a task only when every
//! daemon holding its sessions advertises the capability, so a host without
//! this guard never sees a mirrored `done` for a task it holds sessions of.

use crate::manifest::ManifestWorkspace;
use crate::session::DaemonSession;
use crate::state::DaemonState;
use cm_holder_proto::session_scope::{session_key, Role};

pub(crate) const OWNER_CLOSE_REASON: &str =
    "Owner permission required to close this protected session or direct worker. Leave it open for Owner.";
pub(crate) const WORKER_CLOSE_REASON: &str =
    "Leave this worker open. It must be done or idle for two hours, then allow ten minutes for lead objections before closing.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseScope {
    OwnerOnly,
    DeeperWorker,
    Ordinary,
}

fn from_root(depth: usize) -> CloseScope {
    if depth <= 1 { CloseScope::OwnerOnly } else { CloseScope::DeeperWorker }
}

/// Automatic cleanup cannot send the lead a notice or handle an objection.
/// Keep the whole protected tree here. Only a deliberate close may retire a
/// deeper worker, and it still needs the caller's normal session authority.
pub(crate) fn owner_protected(state: &DaemonState, uid: &str) -> bool {
    close_scope(state, uid) != CloseScope::Ordinary
}

// This is a session designation, never a change to member, placement or
// spawner. Use the resolved UID so copied metadata cannot designate a fork.
const OWNER_REVIVED_UID: &str = "owner_revived_uid";

pub(crate) fn mark_owner_revival(entry: &mut crate::manifest::ManifestEntry) {
    cm_holder_proto::org::set(&mut entry.org, OWNER_REVIVED_UID, serde_json::json!(entry.uid));
}

/// The clock enforces the earliest possible close. The caller must also
/// deliver the notice and honor objections. Elapsed time cannot prove either.
fn past_notice(done_age: Option<std::time::Duration>, idle_seconds: f64) -> bool {
    const NOTICE: u64 = 10 * 60;
    done_age.is_some_and(|age| age.as_secs() >= NOTICE)
        || (idle_seconds.is_finite() && idle_seconds >= (2 * 3600 + NOTICE) as f64)
}

pub(crate) fn agent_close_refusal(state: &DaemonState, uid: &str) -> Option<&'static str> {
    let session = state.sessions.get(uid)?;
    match close_scope(state, uid) {
        CloseScope::Ordinary => None,
        CloseScope::OwnerOnly => Some(OWNER_CLOSE_REASON),
        CloseScope::DeeperWorker => {
            let agent = crate::agent_state::current(session);
            let done_age = session.reported_done().map(|r| r.at_instant.elapsed());
            let idle_seconds = crate::agent_state::unix_now() - agent.since;
            let eligible = agent.state == crate::agent_state::State::Idle
                && agent.background.jobs.is_empty() && agent.background.crons.is_empty()
                && past_notice(done_age, idle_seconds);
            (!eligible).then_some(WORKER_CLOSE_REASON)
        }
    }
}

/// Check only spawn ancestry, not the entire org subtree. A direct report is
/// the member's main session. Keep walking through exited parents, including
/// those that have aged out of the recent tombstone list.
fn close_scope(state: &DaemonState, uid: &str) -> CloseScope {
    let policy = &state.config.owner_close;
    if policy.sessions.contains(uid) || state.sessions.get(uid).is_some_and(|s|
        s.agent_state.lock().unwrap_or_else(|p| p.into_inner()).owner_typed)
    {
        return CloseScope::OwnerOnly;
    }
    let cache = &state.session_scope_cache;
    let mut current = uid.to_owned();
    let mut seen = std::collections::HashSet::new();
    while seen.insert(current.clone()) {
        let depth = seen.len() - 1;
        if policy.roots.contains(&current) {
            return from_root(depth);
        }
        let fact = cache.graph.sessions.get(&session_key(&cache.daemon_id, &current));
        let reports_to_owner = |id: &str| cache.graph.members.get(id)
            .is_some_and(|m| m.manager.as_deref() == Some("mem_owner"));
        if fact.is_some_and(|f| f.role == Role::Main && reports_to_owner(&f.member)) {
            return from_root(depth);
        }
        let member = crate::items::org::cached_member(&current);
        if member["acting_as"] == "main" && (member["manager_member_id"] == "mem_owner"
            || member["manager_handle"] == "owner" || member["id"].as_str().is_some_and(reports_to_owner))
        {
            return from_root(depth);
        }
        let archived;
        let (parent, org, scheduled) = if let Some(s) = state.sessions.get(&current) {
            (&s.managed_by_uid, &s.org, s.continuous_task_id.is_some() || s.workflow_run_id.is_some())
        } else if let Some(t) = state.exited_tombstone(&current) {
            (&t.managed_by_uid, &t.org, t.continuous_task_id.is_some() || t.workflow_run_id.is_some())
        } else {
            archived = crate::resume_identity::lookup_uid(state, &current).ok().flatten();
            let entry = archived.as_ref().map(|r| &r.entry).or_else(|| state.workspaces.values()
                .flat_map(|ws| &ws.sessions).find(|e| e.uid == current));
            if let Some(e) = entry {
                (&e.managed_by_uid, &e.org, e.continuous_task_id.is_some() || e.workflow_run_id.is_some())
            } else if let Some(f) = fact {
                let Some(key) = &f.spawned_by else { return from_root(depth) };
                let Some(parent) = key.strip_prefix(&format!("agent:{}:", cache.daemon_id)) else {
                    return CloseScope::OwnerOnly;
                };
                current = parent.to_owned();
                continue;
            } else {
                // A missing record is not a recorded Owner (null) spawner.
                return CloseScope::Ordinary;
            }
        };
        if depth == 0 && org.as_ref().and_then(|o| o.get(OWNER_REVIVED_UID))
            .and_then(|v| v.as_str()) == Some(uid)
        {
            return CloseScope::OwnerOnly;
        }
        if org.as_ref().is_some_and(|o| o.get("acting_as").and_then(|v| v.as_str()) == Some("main")
            && o.get("member_id").and_then(|v| v.as_str()).is_some_and(reports_to_owner)) {
            return from_root(depth);
        }
        // CM itself starts scheduler and workflow roots without an agent.
        let Some(parent) = parent else {
            return if scheduled { CloseScope::Ordinary } else { from_root(depth) };
        };
        current = parent.clone();
    }
    // Malformed cycles cannot establish a safe root.
    CloseScope::OwnerOnly
}

/// Advertised in every board heartbeat (`capabilities`).
pub const CAPABILITY: &str = "lifecycle_guard_v1";

/// What a task's close says about who closed it.
pub const TERMINAL_VIA_ITEM: &str = "item";

/// A workspace's kind (doc/org-model.md §5), recorded by S0b in the
/// workspace's org object. Absent or unknown = `Unclassified`, which keeps
/// today's teardown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceKind {
    Unclassified,
    Ephemeral,
    Home,
    Stream,
}

/// The kind this host knows for `ws`: its `org.workspace_kind`
/// (doc/org-model.md §12).
pub fn workspace_kind(ws: &ManifestWorkspace) -> WorkspaceKind {
    match cm_holder_proto::org::workspace_kind(ws.org.as_ref()) {
        Some("ephemeral") => WorkspaceKind::Ephemeral,
        Some("home") => WorkspaceKind::Home,
        Some("stream") => WorkspaceKind::Stream,
        _ => WorkspaceKind::Unclassified,
    }
}

/// Why a workspace must never be removed by a teardown, if it must not.
pub fn protected_workspace(ws: &ManifestWorkspace) -> Option<&'static str> {
    if ws.pinned {
        return Some("pinned");
    }
    match workspace_kind(ws) {
        WorkspaceKind::Home => Some("home"),
        WorkspaceKind::Stream => Some("stream"),
        WorkspaceKind::Ephemeral | WorkspaceKind::Unclassified => None,
    }
}

/// True when `sess` is a member's main session, by org S2's member cache
/// (refreshed every board heartbeat; `acting_as: "main"`). A session with no
/// member binding is not protected. The cache is a leaf lock, safe to read
/// under the daemon state lock.
pub fn is_member_main(sess: &DaemonSession) -> bool {
    crate::items::org::cached_member(&sess.uid)["acting_as"] == "main"
}

/// Whether the terminal sweep may close `sess` for a task whose close was
/// board-originated: only an ephemeral workspace's sessions.
pub fn sweepable_after_item_close(ws: Option<&ManifestWorkspace>) -> bool {
    ws.is_some_and(|ws| workspace_kind(ws) == WorkspaceKind::Ephemeral)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_close_notice_bounds() {
        use std::time::Duration;
        assert!(!past_notice(None, 7799.99));
        assert!(past_notice(None, 7800.0));
        assert!(!past_notice(None, f64::INFINITY));
        assert!(!past_notice(None, f64::NAN));
        assert!(!past_notice(Some(Duration::from_secs(599)), 10.0));
        assert!(past_notice(Some(Duration::from_secs(600)), 10.0));
    }

    #[test]
    fn owner_close_cached_ancestry_and_designations() {
        use cm_holder_proto::session_scope::Session;
        let mut state = DaemonState::new();
        let cache = &mut state.session_scope_cache;
        cache.daemon_id = "host".into();
        for (uid, parent) in [
            ("root", None), ("lead", Some("root")), ("seat", Some("lead")),
            ("child", Some("seat")), ("worker", Some("child")), ("cycle", Some("cycle")),
        ] {
            cache.graph.sessions.insert(session_key("host", uid), Session {
                member: "worker-member".into(), role: Role::Main,
                spawned_by: parent.map(|id| session_key("host", id)),
            });
        }
        assert_eq!(close_scope(&state, "root"), CloseScope::OwnerOnly);
        assert_eq!(close_scope(&state, "lead"), CloseScope::OwnerOnly);
        assert_eq!(close_scope(&state, "seat"), CloseScope::DeeperWorker);
        assert_eq!(close_scope(&state, "cycle"), CloseScope::OwnerOnly);
        state.config = toml::from_str(
            "[owner_close]\nroots = ['seat']\nsessions = ['worker']\n"
        ).unwrap();
        assert_eq!(close_scope(&state, "seat"), CloseScope::OwnerOnly);
        assert_eq!(close_scope(&state, "child"), CloseScope::OwnerOnly);
        assert_eq!(close_scope(&state, "worker"), CloseScope::OwnerOnly);
        state.config.owner_close.sessions.clear();
        assert_eq!(close_scope(&state, "worker"), CloseScope::DeeperWorker);
        assert!(owner_protected(&state, "worker"), "automatic sweeps still keep deeper workers");
    }

    fn ws(pinned: bool) -> ManifestWorkspace {
        ManifestWorkspace { id: "w".into(), pinned, ..Default::default() }
    }

    #[test]
    fn pinned_workspaces_are_protected_and_unclassified_ones_keep_todays_teardown() {
        assert_eq!(protected_workspace(&ws(true)), Some("pinned"));
        assert_eq!(protected_workspace(&ws(false)), None);
        assert_eq!(workspace_kind(&ws(false)), WorkspaceKind::Unclassified);
    }

    fn kind(kind: &str) -> ManifestWorkspace {
        let mut w = ws(false);
        cm_holder_proto::org::set(&mut w.org, "workspace_kind", serde_json::json!(kind));
        w
    }

    #[test]
    fn an_item_close_sweeps_only_ephemeral_workspaces() {
        assert!(!sweepable_after_item_close(Some(&ws(false))), "unclassified: unassigned only");
        assert!(!sweepable_after_item_close(None));
        assert!(sweepable_after_item_close(Some(&kind("ephemeral"))));
        assert!(sweepable_after_item_close(crate::manifest::ephemeral_workspace_org().map(|org| {
            ManifestWorkspace { org: Some(org), ..ws(false) }
        }).as_ref()), "what S0b's mints record");
        assert!(!sweepable_after_item_close(Some(&kind("home"))));
    }

    #[test]
    fn home_and_stream_workspaces_are_protected_and_unknown_kinds_are_unclassified() {
        assert_eq!(protected_workspace(&kind("home")), Some("home"));
        assert_eq!(protected_workspace(&kind("stream")), Some("stream"));
        assert_eq!(protected_workspace(&kind("ephemeral")), None);
        assert_eq!(workspace_kind(&kind("something-later")), WorkspaceKind::Unclassified);
    }
}
