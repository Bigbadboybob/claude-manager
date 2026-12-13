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
    "Owner permission required to close an Owner-created session, direct report or spawn descendant. Leave it open for Owner.";

/// Check only spawn ancestry, not the entire org subtree. A direct report is
/// the member's main session. Keep walking through exited parents, including
/// those that have aged out of the recent tombstone list.
pub(crate) fn owner_protected(state: &DaemonState, uid: &str) -> bool {
    let cache = &state.session_scope_cache;
    let mut current = uid.to_owned();
    let mut seen = std::collections::HashSet::new();
    while seen.insert(current.clone()) {
        let fact = cache.graph.sessions.get(&session_key(&cache.daemon_id, &current));
        let reports_to_owner = |id: &str| cache.graph.members.get(id)
            .is_some_and(|m| m.manager.as_deref() == Some("mem_owner"));
        if fact.is_some_and(|f| f.role == Role::Main && reports_to_owner(&f.member)) {
            return true;
        }
        let member = crate::items::org::cached_member(&current);
        if member["acting_as"] == "main" && (member["manager_member_id"] == "mem_owner"
            || member["manager_handle"] == "owner" || member["id"].as_str().is_some_and(reports_to_owner))
        {
            return true;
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
                let Some(key) = &f.spawned_by else { return true };
                let Some(parent) = key.strip_prefix(&format!("agent:{}:", cache.daemon_id)) else { return true };
                current = parent.to_owned();
                continue;
            } else {
                // A missing record is not a recorded Owner (null) spawner.
                return false;
            }
        };
        if org.as_ref().is_some_and(|o| o.get("acting_as").and_then(|v| v.as_str()) == Some("main")
            && o.get("member_id").and_then(|v| v.as_str()).is_some_and(reports_to_owner)) {
            return true;
        }
        // CM itself starts scheduler and workflow roots without an agent.
        let Some(parent) = parent else { return !scheduled };
        current = parent.clone();
    }
    // Malformed cycles cannot establish a safe root.
    true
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
