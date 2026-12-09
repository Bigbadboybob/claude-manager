//! Workspace Task-view metadata and task commands. Placement comes exclusively
//! from sidebar_plan::plan_sidebar: each workspace and all its sessions share
//! one org/spawner position, destination and effective section. Task ancestry
//! remains available for task commands and lead badges, never display parents.

use super::*;
use std::collections::{HashMap, HashSet};

/// Workspace folds from the manifest's `folded_tasks` field, which holds
/// workspace ids since the task level went (2026-11-05). A key from the
/// task-header era (a JSON `[workspace, task]` pair) folds its workspace,
/// since a workspace header now folds what its task headers did; a bare
/// pre-pair task id, or a workspace the manifest no longer has, is dropped.
pub(super) fn migrate_workspace_folds<'a>(
    folds: &std::collections::BTreeSet<String>,
    workspaces: impl Iterator<Item = &'a String>,
) -> HashSet<String> {
    let known: HashSet<&String> = workspaces.collect();
    folds
        .iter()
        .filter_map(|key| {
            let ws = match serde_json::from_str::<[String; 2]>(key) {
                Ok([ws, _]) => ws,
                Err(_) => key.clone(),
            };
            known.contains(&ws).then_some(ws)
        })
        .collect()
}

/// What a sidebar row belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Node {
    Division(DivisionKey),
    Workspace(usize),
    Group(String),
}

pub(super) fn member_fold_key(member: &str) -> String { format!("sidebar:member:{member}") }

/// A sub-lead's fold key: its session, host-qualified. Session uids are
/// host-local, so the host is part of the identity.
pub(super) fn spawn_fold_key(host: &str, uid: &str) -> String {
    format!("sidebar:spawn:{}", serde_json::to_string(&(host, uid)).unwrap_or_default())
}

pub(super) fn checkout_key_workspace(key: &str) -> Option<String> {
    let encoded = key.strip_prefix("sidebar:checkout:").or_else(|| key.strip_prefix("sidebar:continuation:"))?;
    serde_json::from_str::<(String, String)>(encoded).ok().map(|(_, workspace)| workspace)
}

/// Tree metadata for one Task sub-view row.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct TreeRow {
    /// Enclosing nodes of the blocks this row sits inside, outermost first.
    /// Workspace ancestors determine display depth.
    pub cells: Vec<Node>,
    /// The node the row belongs to: a header's own node, a session's
    /// workspace.
    pub node: Option<Node>,
}

/// `(sessions, running, idle, alerting)` under a folded header.
pub(super) type Rollup = (usize, usize, usize, usize);

#[derive(Clone, Default)]
pub(super) struct TaskTree {
    pub items: Vec<VisualItem>,
    pub rows: HashMap<VisualItem, TreeRow>,
    /// Each node's parent in the tree.
    pub parents: HashMap<Node, Node>,
    /// The top-level block each visible workspace renders under.
    pub block_root: HashMap<usize, usize>,
    /// Rollups for folded headers.
    pub folded: HashMap<Node, Rollup>,
    /// Workspaces with child workspace blocks: their header folds.
    pub foldable: HashSet<usize>,
    /// The tasks each visible workspace row stands for (see
    /// [`App::workspace_tasks`]), for header rendering.
    pub roots: HashMap<usize, Vec<String>>,
    /// Divisions by initiative id, for header rendering.
    pub divisions: HashMap<String, crate::planning::Division>,
    /// Reporting lines for this frame: levels and live reports (the tasks
    /// whose lead carries a leader mark).
    pub org: OrgIndex,
    /// The section each visible workspace draws in (its effective block
    /// root's); loose workspaces are absent.
    pub section_of: HashMap<usize, String>,
    /// Each section's visible workspaces, in workspace order.
    pub section_members: HashMap<String, Vec<usize>>,
    pub section_sessions: HashMap<String, Vec<(usize, usize)>>,
    /// Labels for the plan's team headings.
    pub org_labels: HashMap<String, String>,
    /// Effective section per row, shared with drawing and navigation.
    pub row_sections: HashMap<VisualItem, String>,
    pub team_labels: HashMap<VisualItem, String>,
    pub boxed_rows: HashSet<VisualItem>,
    pub boxed_last: HashSet<VisualItem>,
    pub session_members: HashMap<(usize, usize), String>,
    pub org_marks: HashMap<(usize, usize), &'static str>,
    pub unresolved_anchors: HashSet<usize>,
}

/// Reporting lines and liveness, built once per frame and shared by the
/// sidebar (leader marks) and the F6 org chart.
#[derive(Clone, Default)]
pub(crate) struct OrgIndex {
    parents: HashMap<String, String>,
    /// Tasks with at least one live report: a child task that is not done
    /// or archived and has a live agent session in its own subtree (through
    /// open tasks only). An empty workspace, a bash-only or sessionless
    /// subtask, or an all-done subtree kept on disk is not a report.
    reports: HashSet<String>,
}

impl OrgIndex {
    /// A task's level below Owner: 1 for a root task, 2 for its subtask,
    /// and so on, along `parent_task_id` (a cycle ends the walk).
    pub(crate) fn level(&self, task_id: &str) -> usize {
        let mut seen = HashSet::from([task_id]);
        let mut level = 1;
        let mut cur = task_id;
        while let Some(p) = self.parents.get(cur).map(String::as_str).filter(|p| seen.insert(*p)) {
            level += 1;
            cur = p;
        }
        level
    }

    /// Whether a task has live reports (see [`OrgIndex::reports`]).
    pub(crate) fn has_reports(&self, task_id: &str) -> bool {
        self.reports.contains(task_id)
    }
}

impl TaskTree {
    /// The node and its ancestors, innermost first.
    pub(super) fn chain(&self, node: &Node) -> Vec<Node> {
        let mut out = vec![node.clone()];
        let mut seen = HashSet::from([node.clone()]);
        let mut cur = node;
        while let Some(p) = self.parents.get(cur) {
            if !seen.insert(p.clone()) {
                break;
            }
            out.push(p.clone());
            cur = p;
        }
        out
    }

    /// Whether `node` lies inside `scope` (or is it).
    pub(super) fn within(&self, node: &Node, scope: &Node) -> bool {
        self.chain(node).contains(scope)
    }
}

/// The bound tasks with no bound ancestor, in order. A parent cycle among
/// them would leave no root and hide the workspace's task: it breaks at its
/// lowest task id, which becomes a root.
fn root_tasks(bound: &[String], parents: &HashMap<&str, &str>) -> Vec<String> {
    let mut local_parent: HashMap<&str, &str> = HashMap::new();
    for t in bound {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut p = parents.get(t.as_str()).copied();
        while let Some(pt) = p.filter(|pt| seen.insert(*pt)) {
            if let Some(b) = bound.iter().find(|b| b.as_str() == pt) {
                local_parent.insert(t.as_str(), b.as_str());
                break;
            }
            p = parents.get(pt).copied();
        }
    }
    for t in bound {
        let mut seen: Vec<&str> = vec![t.as_str()];
        let mut cur = t.as_str();
        while let Some(p) = local_parent.get(cur).copied() {
            if let Some(at) = seen.iter().position(|s| *s == p) {
                if let Some(lowest) = seen[at..].iter().min().copied() {
                    local_parent.remove(lowest);
                }
                break;
            }
            seen.push(p);
            cur = p;
        }
    }
    bound
        .iter()
        .filter(|t| !local_parent.contains_key(t.as_str()))
        .cloned()
        .collect()
}

/// Hash a collection's elements in any order, without sorting or
/// allocating: the count, the sum and a mixed xor of the elements' own
/// hashes identify the multiset.
fn hash_unordered<T: std::hash::Hash>(items: impl IntoIterator<Item = T>, h: &mut impl std::hash::Hasher) {
    use std::hash::{Hash, Hasher};
    let (mut n, mut sum, mut mix) = (0u64, 0u64, 0u64);
    for item in items {
        let mut e = std::collections::hash_map::DefaultHasher::new();
        item.hash(&mut e);
        let v = e.finish();
        n += 1;
        sum = sum.wrapping_add(v);
        mix ^= v.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
    }
    (n, sum, mix).hash(h);
}

/// Host-qualified attribution for F6 and badges. It never determines a
/// workspace's display parent; unknown attribution stays explicit.
#[derive(Default)]
pub(super) struct OrgPlacement {
    pub(super) members: HashMap<String, Vec<(usize, usize)>>,
    fallback: HashSet<(usize, usize)>,
}

impl App {
    /// Search temporarily opens folded paths. When it ends, keep the row
    /// being viewed reachable by opening only its ancestors.
    pub(super) fn clear_sidebar_filter(&mut self) {
        let active = self.sidebar_filter.take().is_some();
        self.sidebar_filter_dim = false;
        self.sidebar_filter_tick();
        if active {
            self.reveal_cursor();
        }
    }
    /// Attribution for F6 and leadership badges, not sidebar placement.
    pub(super) fn org_placement(&self, snap: &super::org_model::OrgSnapshot) -> OrgPlacement {
        let mut result = OrgPlacement::default();
        let mut member_by_session = HashMap::new();
        for (index, member) in snap.members.iter().enumerate().filter(|(_, m)| !m.retired()) {
            let main = member.main.as_ref().and_then(|m| Some((m.daemon_id.as_deref()?, m.session_uid.as_deref()?)));
            for key in main.into_iter().chain(member.assistants.iter().map(|a| (a.daemon_id.as_str(), a.session_uid.as_str()))) {
                member_by_session.entry(key).and_modify(|slot: &mut Option<usize>| {
                    if *slot != Some(index) { *slot = None; }
                }).or_insert(Some(index));
            }
        }
        let by_uid: HashMap<_, _> = self.workspaces.iter().flat_map(|ws| &ws.sessions)
            .filter(|s| is_agent_engine(&s.session_type))
            .map(|s| ((s.host_id.as_str(), s.uid.as_str()), s)).collect();
        let plan = self.sidebar_plan();
        for (wi, ws) in self.workspaces.iter().enumerate().filter(|(_, ws)| !ws.is_closed) {
            for (si, ts) in ws.sessions.iter().enumerate() {
                let mut current = Some(ts);
                let mut seen = HashSet::new();
                let mut member = None;
                if is_agent_engine(&ts.session_type) {
                    while let Some(s) = current.filter(|s| seen.insert((s.host_id.as_str(), s.uid.as_str()))) {
                        member = snap.host_daemons.get(s.host_id.as_str())
                            .and_then(|d| member_by_session.get(&(d.as_str(), s.uid.as_str())))
                            .and_then(|index| index.and_then(|i| snap.members.get(i)));
                        if member.is_some() { break; }
                        current = s.managed_by_uid.as_deref().and_then(|uid| by_uid.get(&(s.host_id.as_str(), uid))).copied();
                    }
                } else {
                    member = plan.anchors.get(&ws.id).and_then(|a| a.member.as_deref()).and_then(|id| snap.member(id));
                }
                if let Some(member) = member { result.members.entry(member.id.clone()).or_default().push((wi, si)); }
                else { result.fallback.insert((wi, si)); }
            }
        }
        result
    }

    /// Marks belong only to a member's actual main, and use live org
    /// relations rather than task ancestry. Shells never confer a mark.
    pub(super) fn org_member_marks(&self, snap: &super::org_model::OrgSnapshot, placement: &OrgPlacement)
        -> HashMap<(usize, usize), &'static str>
    {
        let mut marks = HashMap::new();
        // Build the ancestor set once. Scanning every member subtree for every
        // other member made each remote activity-driven rebuild quadratic.
        let mut by_id = HashMap::new();
        for member in &snap.members { by_id.entry(member.id.as_str()).or_insert(member); }
        let mut reporting_ancestors = HashSet::new();
        for (id, rows) in &placement.members {
            if !rows.iter().any(|&(wi, si)| {
                let ts = &self.workspaces[wi].sessions[si];
                !ts.session.exited && is_agent_engine(&ts.session_type)
            }) { continue; }
            let mut seen = HashSet::from([id.as_str()]);
            let mut parent = by_id.get(id.as_str()).and_then(|m| m.manager_member_id.as_deref());
            while let Some(current) = parent.filter(|p| seen.insert(*p)) {
                reporting_ancestors.insert(current);
                parent = by_id.get(current).and_then(|m| m.manager_member_id.as_deref());
            }
        }
        for member in &snap.members {
            let Some(rows) = placement.members.get(&member.id) else { continue; };
            let main = rows.iter().copied().find(|(wi, si)| {
                let ts = &self.workspaces[*wi].sessions[*si];
                is_agent_engine(&ts.session_type) && member.main.as_ref().is_some_and(|m| m.session_uid.as_deref() == Some(&ts.uid)
                    && m.daemon_id.as_deref() == snap.host_daemons.get(ts.host_id.as_str()).map(String::as_str))
            });
            let Some(main) = main else { continue; };
            if member.is_owner() { marks.insert(main, super::symbols::OWNER); continue; }
            let live = |wi: usize, si: usize| {
                let ts = &self.workspaces[wi].sessions[si];
                !ts.session.exited && is_agent_engine(&ts.session_type)
            };
            let assistant = rows.iter().any(|&(wi, si)| (wi, si) != main && live(wi, si));
            let report = reporting_ancestors.contains(member.id.as_str());
            if !assistant && !report { continue; }
            let mut depth = 1;
            let mut seen = HashSet::from([member.id.as_str()]);
            let mut parent = member.manager_member_id.as_deref();
            while let Some(id) = parent.filter(|id| seen.insert(*id)) {
                let Some(manager) = snap.member(id) else { break; };
                if manager.is_owner() { break; }
                depth += 1;
                parent = manager.manager_member_id.as_deref();
            }
            marks.insert(main, leader_glyph(depth));
        }
        marks
    }
}

impl App {
    /// Tasks bound to workspace `wi`, in display order: its planning
    /// bindings, then tasks known only from `sessions` (stale API state,
    /// sorted), so none silently vanish.
    fn bound_tasks<'a>(&self, wi: usize, sessions: impl Iterator<Item = &'a TerminalSession>) -> Vec<String> {
        let ws = &self.workspaces[wi];
        let mut bound: Vec<String> = Vec::new();
        for task in &self.tasks {
            if task.workspace_id.as_deref() == Some(ws.id.as_str()) {
                if let Some(tid) = task.task_id.as_ref().filter(|t| !bound.contains(t)) {
                    bound.push(tid.clone());
                }
            }
        }
        let mut tail: Vec<String> = sessions
            .filter_map(|ts| ts.task_id.clone())
            .filter(|t| !bound.contains(t))
            .collect();
        tail.sort();
        tail.dedup();
        bound.extend(tail);
        bound
    }

    /// The tasks a workspace row stands for: the root tasks bound to it
    /// (planning bindings first), where a subtask sharing its parent's
    /// checkout belongs to that parent. Usually one; several when unrelated
    /// tasks share the checkout. A-e and A-i show them all; A-d, A-w, A-s
    /// and A-f act on the workspace's task only when there is exactly one
    /// ([`App::workspace_task`]).
    pub(crate) fn workspace_tasks(&self, wi: usize) -> Vec<String> {
        let Some(ws) = self.workspaces.get(wi) else {
            return Vec::new();
        };
        let bound = self.bound_tasks(wi, ws.sessions.iter());
        root_tasks(&bound, &self.task_parent_map())
    }

    /// The workspace's task, when exactly one root task is bound to it.
    pub(crate) fn workspace_task(&self, wi: usize) -> Option<String> {
        let mut tasks = self.workspace_tasks(wi);
        (tasks.len() == 1).then(|| tasks.remove(0))
    }

    /// In the Task sub-view the workspace header is a tree row, as the task
    /// header it replaced was: no keys reach a terminal from it, even when
    /// the workspace has a single session (that session is one row down),
    /// and Space/Enter fold its nested blocks.
    pub(crate) fn workspace_header_is_tree_row(&self) -> bool {
        self.tree_view() && self.cursor_column == SidebarColumn::Main
    }

    /// The Task sub-view's rows and their tree metadata, owned (tests).
    #[cfg(test)]
    pub(super) fn task_tree(&self) -> TaskTree {
        // While filtering, folds are ignored so a match is never hidden.
        self.task_tree_shared_with(self.sidebar_filter.is_none() || self.sidebar_filter_dim).as_ref().clone()
    }

    /// Shared tree model for rendering. The draw path only needs immutable
    /// access, so avoid cloning all row metadata on every frame.
    pub(super) fn task_tree_shared(&self) -> std::rc::Rc<TaskTree> {
        self.task_tree_shared_with(self.sidebar_filter.is_none() || self.sidebar_filter_dim)
    }
    /// Only placement inputs belong here: activity and fold changes affect
    /// emitted rows, but cannot change the placement plan.
    pub(super) fn sidebar_plan_cache_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for t in &self.tasks {
            t.workspace_id.hash(&mut h);
            matches!(t.api_status, TaskStatus::Done).hash(&mut h);
        }
        self.workspaces.len().hash(&mut h);
        for (wi, ws) in self.workspaces.iter().enumerate() {
            if ws.is_closed && ws.sessions.is_empty() { continue; }
            wi.hash(&mut h);
            ws.id.hash(&mut h);
            ws.host_id.hash(&mut h);
            ws.is_closed.hash(&mut h);
            ws.is_cloud.hash(&mut h);
            for ts in &ws.sessions {
                ts.uid.hash(&mut h);
                ts.host_id.hash(&mut h);
                ts.session_type.hash(&mut h);
                ts.managed_by_uid.hash(&mut h);
                ts.session.exited.hash(&mut h);
            }
        }
        hash_unordered(self.workspace_display_anchors.borrow().iter(), &mut h);
        hash_unordered(&self.workspace_sections, &mut h);
        hash_unordered(&self.member_sections, &mut h);
        for section in &self.sections { section.id.hash(&mut h); }
        self.org_live().is_some().hash(&mut h);
        if let Some(snap) = self.org_live() {
            hash_unordered(&snap.host_daemons, &mut h);
            for member in &snap.members {
                member.id.hash(&mut h);
                member.kind.hash(&mut h);
                member.status.hash(&mut h);
                member.manager_member_id.hash(&mut h);
                member.primary_team_id.hash(&mut h);
                if let Some(main) = &member.main {
                    main.daemon_id.hash(&mut h);
                    main.session_uid.hash(&mut h);
                }
                for assistant in &member.assistants {
                    assistant.daemon_id.hash(&mut h);
                    assistant.session_uid.hash(&mut h);
                }
            }
            for team in &snap.teams {
                team.id.hash(&mut h);
                team.status.hash(&mut h);
                team.continuous.as_ref().and_then(|c| c.lead_member_id.as_deref()).hash(&mut h);
            }
        }
        h.finish()
    }
    /// Hash the inputs read by the forest/emitter. This keeps the cache
    /// correct across manifest refreshes and fold changes without requiring
    /// every mutation path to remember an explicit invalidation call. It
    /// runs on every key and frame, so it neither sorts nor allocates, and
    /// a closed workspace without sessions (the laptop keeps thousands for
    /// A-O) costs one check: it draws nothing and the tree reads nothing
    /// from it.
    pub(super) fn task_tree_cache_key(&self, folds: bool) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        folds.hash(&mut h);
        for t in &self.tasks {
            t.task_id.hash(&mut h);
            t.parent_task_id.hash(&mut h);
            t.workspace_id.hash(&mut h);
            t.is_continuous.hash(&mut h);
            t.metadata
                .as_ref()
                .and_then(|m| m.get("filer"))
                .and_then(|f| f.get("task_id"))
                .and_then(serde_json::Value::as_str)
                .hash(&mut h);
            match t.api_status {
                TaskStatus::Running => 0u8,
                TaskStatus::Blocked => 1,
                TaskStatus::Backlog => 2,
                TaskStatus::Done => 3,
            }
            .hash(&mut h);
        }
        hash_unordered(self.workspace_display_anchors.borrow().iter(), &mut h);
        self.org_live().is_some().hash(&mut h);
        if let Some(snap) = self.org_live() {
            hash_unordered(&snap.host_daemons, &mut h);
            for member in &snap.members {
                member.id.hash(&mut h);
                member.kind.hash(&mut h);
                member.status.hash(&mut h);
                member.manager_member_id.hash(&mut h);
                member.primary_team_id.hash(&mut h);
                member.handle.hash(&mut h);
                if let Some(main) = &member.main {
                    main.daemon_id.hash(&mut h);
                    main.session_uid.hash(&mut h);
                }
                for session in &member.assistants {
                    session.daemon_id.hash(&mut h);
                    session.session_uid.hash(&mut h);
                    session.acting_as.hash(&mut h);
                }
            }
            for team in &snap.teams {
                team.id.hash(&mut h);
                team.status.hash(&mut h);
                team.name.hash(&mut h);
                if let Some(marker) = &team.continuous {
                    marker.lead_member_id.hash(&mut h);
                    marker.host_id.hash(&mut h);
                    marker.lead_session_uid.hash(&mut h);
                    marker.next_run.map(f64::to_bits).hash(&mut h);
                    marker.cadence_secs.map(f64::to_bits).hash(&mut h);
                    marker.schedule_kind.hash(&mut h);
                    marker.missed_count.hash(&mut h);
                    marker.health.hash(&mut h);
                    serde_json::to_string(&marker.queues).unwrap_or_default().hash(&mut h);
                } else {
                    0u8.hash(&mut h);
                }
            }
        }
        hash_unordered(&self.sidebar_task_parents, &mut h);
        hash_unordered(&self.sidebar_done_task_ids, &mut h);
        // Open workspaces hash with their index: closing or removing one
        // shifts the indices after it.
        self.workspaces.len().hash(&mut h);
        let mut has_workspace_rollups = false;
        for (wi, ws) in self.workspaces.iter().enumerate() {
            if ws.is_closed && ws.sessions.is_empty() {
                continue;
            }
            wi.hash(&mut h);
            ws.id.hash(&mut h);
            ws.is_closed.hash(&mut h);
            ws.is_cloud.hash(&mut h);
            ws.host_id.hash(&mut h);
            ws.worktree_path.hash(&mut h);
            // Folds are read for drawn workspaces only.
            let folded = self.folded_workspaces.contains(&ws.id);
            folded.hash(&mut h);
            has_workspace_rollups |= folds && !ws.is_closed && folded;
            for ts in &ws.sessions {
                ts.uid.hash(&mut h);
                ts.host_id.hash(&mut h);
                ts.task_id.hash(&mut h);
                ts.managed_by_uid.hash(&mut h);
                ts.continuous_task_id.hash(&mut h);
                ts.session_type.hash(&mut h);
                ts.workflow_run_id.hash(&mut h);
                ts.workflow_role.hash(&mut h);
                ts.session.exited.hash(&mut h);
                ts.hidden.hash(&mut h);
                match ts.status {
                    SessionStatus::Running => 0u8,
                    SessionStatus::Idle => 1,
                }
                .hash(&mut h);
            }
        }
        // Agent state and alert changes only affect cached fold rollups; row
        // badges themselves are drawn from live state. Avoid rebuilding the
        // forest on every remote heartbeat when no workspace is folded.
        if has_workspace_rollups {
        let agent_states = self.agent_states.iter().map(|((host, uid), state)| {
            let activity = match state.activity {
                super::agent_state::Activity::Working => 0u8,
                super::agent_state::Activity::Background => 1,
                super::agent_state::Activity::Waiting => 2,
                super::agent_state::Activity::Errored => 3,
                super::agent_state::Activity::Idle => 4,
                super::agent_state::Activity::Starting => 5,
                super::agent_state::Activity::Exited => 6,
                super::agent_state::Activity::Unknown => 7,
            };
            (host, uid, activity, state.stalled)
        });
        hash_unordered(agent_states, &mut h);
        hash_unordered(self.owner_alert_rows.keys(), &mut h);
        hash_unordered(self.alerts.keys(), &mut h);
        }
        hash_unordered(self.workflow_runs.iter().map(|run| (&run.run_id, &run.workflow_name)), &mut h);
        hash_unordered(self.workflows.iter().map(|(name, wf)| (name, &wf.role_order)), &mut h);
        for section in &self.sections {
            section.id.hash(&mut h);
            section.folded.hash(&mut h);
        }
        hash_unordered(&self.workspace_sections, &mut h);
        hash_unordered(&self.fallback_only_workspace_sections, &mut h);
        hash_unordered(&self.member_sections, &mut h);
        hash_unordered(&self.folded_org, &mut h);
        hash_unordered(&self.folded_divisions, &mut h);
        // What `divisions_by_task` and the closed set (`org_index`) read,
        // without building them.
        hash_unordered(
            self.planning
                .loaded_tasks()
                .filter(|t| t.initiative_kind.as_deref() == Some("division"))
                .map(|t| (&t.id, &t.initiative_id, &t.initiative_name, &t.initiative_color, t.is_initiative_coordinator)),
            &mut h,
        );
        hash_unordered(
            self.planning
                .loaded_tasks()
                .filter(|t| matches!(t.status, crate::planning::PlanStatus::Done | crate::planning::PlanStatus::Archived))
                .map(|t| &t.id),
            &mut h,
        );
        h.finish()
    }


    /// Make a session's row show: clear an A-/ filter that excludes it,
    /// then unfold every workspace and division header above its workspace
    /// (whose own fold never hides it) and its root block's section. For
    /// jumps from the org chart (F6) and the board (A-B). Returns true when
    /// anything changed.
    pub(crate) fn reveal_session(&mut self, uid: &str) -> bool {
        let Some((wi, si)) = self
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(wi, ws)| Some((wi, ws.sessions.iter().position(|ts| ts.uid == uid)?)))
        else {
            return false;
        };
        let tree = self.task_tree_unfolded();
        let boxed = VisualItem::ContinuousTeamSession(wi, si);
        let row = if tree.rows.contains_key(&boxed) { boxed } else { VisualItem::Session(wi, si) };
        let node = tree.rows.get(&row).and_then(|r| r.node.clone()).unwrap_or(Node::Workspace(wi));
        self.reveal_row(row, Some(wi), Some(&node))
    }

    /// Reveal the cursor's row when a fold, a folded section or the filter
    /// hides it. Called by the jumps (A-p, A-;, A-g, alerts, org chart) and
    /// by the sidebar draw when the cursor moved since the last draw (spawn,
    /// fork, plan launch, restore, events), so none of those leaves the
    /// cursor on no row; an unmoved cursor never undoes Owner's filter or
    /// folds. Returns true when anything changed.
    pub(crate) fn reveal_cursor(&mut self) -> bool {
        if matches!(self.cursor, Cursor::Backtest(_)) {
            return self.reveal_backtest_cursor();
        }
        if self.team_view_shown() && !self.tree_view() {
            return self.reveal_team_cursor();
        }
        let Some((row, wi, node)) = self.cursor_target() else {
            return false;
        };
        self.reveal_row(row, wi, node.as_ref())
    }

    /// Team-view folds hide deeper team headers and member sessions. Open
    /// only the containers whose displayed ranges include the selected row.
    fn reveal_team_cursor(&mut self) -> bool {
        let rows = self.visual_items_team_unfolded();
        let Some(at) = self.sidebar_cursor_index(&rows) else { return false; };
        let row = &rows[at];
        let mut changed = false;
        if self.sidebar_filter.is_some() && !self.sidebar_filter_dim
            && !self.filter_visual_items(vec![row.clone()]).contains(row)
        {
            self.sidebar_filter = None;
            self.sidebar_filter_tick();
            changed = true;
        }
        for (i, item) in rows[..at].iter().enumerate() {
            let VisualItem::OrgHeader { key, depth } = item else { continue };
            if !self.folded_org.contains(key) { continue; }
            let team = key.starts_with("team:");
            let hides = rows[i + 1..=at].iter().all(|item| match item {
                VisualItem::Separator => false,
                VisualItem::OrgHeader { depth: child, .. } => team && child > depth,
                _ => true,
            });
            if hides { changed |= self.folded_org.remove(key); }
        }
        if changed { self.needs_redraw = true; }
        changed
    }

    fn reveal_backtest_cursor(&mut self) -> bool {
        let Cursor::Backtest(cursor) = &self.cursor else { return false; };
        let groups = group_backtest_rows(&self.backtest_rows);
        let (row, fleet) = match cursor {
            BacktestCursor::Group if !self.backtest_rows.is_empty() => (VisualItem::BacktestHeader, None),
            BacktestCursor::Fleet(stem) if groups.iter().any(|g| matches!(g, BacktestGroupItem::Fleet { stem: s, .. } if s == stem)) =>
                (VisualItem::BacktestFleet(stem.clone()), None),
            BacktestCursor::Run(id) => {
                let Some(index) = self.backtest_rows.iter().position(|r| &r.task_id == id) else { return false; };
                let fleet = groups.iter().find_map(|g| match g {
                    BacktestGroupItem::Fleet { stem, members } if members.contains(&index) => Some(stem.clone()),
                    _ => None,
                });
                (VisualItem::BacktestRun { task_id: id.clone(), depth: u8::from(fleet.is_some()) }, fleet)
            }
            _ => return false,
        };
        let mut changed = false;
        if self.sidebar_filter.is_some() && !self.sidebar_filter_dim
            && !self.filter_visual_items(vec![row.clone()]).contains(&row)
        {
            self.sidebar_filter = None;
            self.sidebar_filter_tick();
            changed = true;
        }
        if !matches!(row, VisualItem::BacktestHeader) && self.backtests_folded {
            self.backtests_folded = false;
            changed = true;
        }
        if let Some(stem) = fleet { changed |= self.backtest_unfolded_fleets.insert(stem); }
        if changed { self.needs_redraw = true; }
        changed
    }

    /// The main-column Task sub-view row the cursor stands for:
    /// `(row, optional workspace, optional node)`. Section, org, division,
    /// and section headers are selectable even without a workspace.
    fn cursor_target(&self) -> Option<(VisualItem, Option<usize>, Option<Node>)> {
        if !self.tree_view() || self.cursor_column != SidebarColumn::Main {
            return None;
        }
        let tree = self.task_tree_unfolded();
        let row = tree.items.get(self.sidebar_cursor_index(&tree.items)?)?.clone();
        let wi = match row {
            VisualItem::WorkspaceHeader(wi) | VisualItem::Session(wi, _)
            | VisualItem::ContinuousTeamSession(wi, _) => Some(wi),
            _ => None,
        };
        let node = tree.rows.get(&row).and_then(|r| r.node.clone()).or_else(|| match &row {
            VisualItem::WorkspaceHeader(wi) | VisualItem::Session(wi, _)
            | VisualItem::ContinuousTeamSession(wi, _) => Some(Node::Workspace(*wi)),
            VisualItem::DivisionHeader(key) => Some(Node::Division(key.clone())),
            _ => None,
        });
        Some((row, wi, node))
    }

    /// Whether the cursor's row is missing from `visible` (a frame's rows).
    pub(super) fn cursor_row_hidden(&self, visible: &[VisualItem]) -> bool {
        self.cursor_target()
            .is_some_and(|(row, ..)| !visible.contains(&row))
    }

    fn reveal_row(&mut self, row: VisualItem, wi: Option<usize>, node: Option<&Node>) -> bool {
        let shown = |app: &App| app.visual_items().contains(&row);
        if shown(self) {
            return false;
        }
        let mut changed = false;
        // A dim filter never hides a row. A hide filter is dropped only when
        // it excludes this row; a fold alone must not discard either filter.
        let filter_hides_row = self.sidebar_filter.is_some() && !self.sidebar_filter_dim
            && !self.filter_visual_items(vec![row.clone()]).contains(&row);
        if filter_hides_row {
            self.sidebar_filter = None;
            self.sidebar_filter_dim = false;
            self.sidebar_filter_tick();
            changed = true;
            if shown(self) {
                self.needs_redraw = true;
                return true;
            }
        }
        if let Some(node) = node {
            changed |= self.reveal_node(node);
        }
        let tree = self.task_tree_unfolded();
        let section = tree.row_sections.get(&row).cloned().or_else(|| match &row {
            VisualItem::DivisionHeader(key) => key.section.clone(),
            _ => wi.and_then(|wi| self.section_of_workspace(tree.block_root.get(&wi).copied().unwrap_or(wi))),
        });
        if let Some(sid) = section {
            if let Some(sec) = self.sections.iter_mut().find(|s| s.id == sid && s.folded) {
                sec.folded = false;
                changed = true;
            }
        }
        if changed {
            self.needs_redraw = true;
        }
        changed
    }

    /// Clear the folds above `node`.
    fn reveal_node(&mut self, node: &Node) -> bool {
        let mut changed = false;
        let chain = self.task_tree_unfolded().chain(node);
        for n in chain.into_iter().skip(1) {
            changed |= match n {
                Node::Workspace(wi) => match self.workspaces.get(wi) {
                    Some(ws) => self.folded_workspaces.remove(&ws.id),
                    None => false,
                },
                Node::Division(d) => self.folded_divisions.remove(&d.fold_key()),
                Node::Group(key) => self.folded_org.remove(&key),
            };
        }
        if changed {
            self.needs_redraw = true;
        }
        changed
    }

    /// The tree with every fold open: what exists, not what shows.
    pub(super) fn task_tree_unfolded(&self) -> std::rc::Rc<TaskTree> {
        self.task_tree_shared_with(false)
    }

    fn task_tree_shared_with(&self, folds: bool) -> std::rc::Rc<TaskTree> {
        let cache_key = self.task_tree_cache_key(folds);
        let slot = usize::from(folds);
        if let Some((key, cached)) = self.task_tree_cache.borrow()[slot].as_ref() {
            if *key == cache_key { return cached.clone(); }
        }
        let out = self.emit_sidebar_plan(&self.sidebar_plan(), folds);
        let cached = std::rc::Rc::new(out);
        self.task_tree_cache.borrow_mut()[slot] = Some((cache_key, cached.clone()));
        cached
    }

    /// `(sessions, running, idle)` for a set of session rows: engine state
    /// when reported, else the PTY status. Exited sessions are not counted.
    pub(super) fn rollup<'a>(&self, sessions: impl Iterator<Item = &'a TerminalSession>) -> Rollup {
        use super::agent_state::Activity;
        let (mut n, mut running, mut idle, mut alerting) = (0, 0, 0, 0);
        for ts in sessions {
            n += 1;
            if self.session_has_alert(&ts.uid, &ts.host_id) {
                alerting += 1;
            }
            if ts.session.exited {
                continue;
            }
            match self.agent_activity(ts) {
                Some(Activity::Working | Activity::Starting | Activity::Background) => running += 1,
                Some(Activity::Idle) => idle += 1,
                Some(_) => {}
                None => match ts.status {
                    SessionStatus::Running => running += 1,
                    SessionStatus::Idle => idle += 1,
                },
            }
        }
        (n, running, idle, alerting)
    }

    /// The row the cursor is on, as a tree node. A row nested under its
    /// spawner stands for its member block, so the focus strip still marks
    /// the whole block.
    pub(super) fn cursor_node(&self) -> Option<Node> {
        match &self.cursor {
            Cursor::Division(id) => Some(Node::Division(id.clone())),
            Cursor::Workspace(wi) => Some(Node::Workspace(*wi)),
            Cursor::Session(wi, si) => {
                self.workspaces.get(*wi)?.sessions.get(*si)?;
                let tree = self.task_tree_unfolded();
                let node = tree.rows.get(&VisualItem::Session(*wi, *si))
                    .or_else(|| tree.rows.get(&VisualItem::ContinuousTeamSession(*wi, *si)))
                    .and_then(|r| r.node.clone());
                node.or(Some(Node::Workspace(*wi)))
            }
            Cursor::Org(key) if key.starts_with("sidebar:team:") => Some(Node::Group(key.clone())),
            Cursor::Backtest(_) | Cursor::Section(_) | Cursor::Org(_) => None,
        }
    }

    pub(super) fn tree_folded(&self, node: &Node) -> bool {
        match node {
            Node::Workspace(wi) => self
                .workspaces
                .get(*wi)
                .is_some_and(|ws| self.folded_workspaces.contains(&ws.id)),
            Node::Division(d) => self.folded_divisions.contains(&d.fold_key()),
            Node::Group(key) => self.folded_org.contains(key),
        }
    }

    /// Fold the selected header, or a session's nearest foldable container.
    /// Resolve parents from the displayed workspace graph, not task ancestry.
    /// Moving to the header before collapsing also prevents reveal_cursor from
    /// immediately reopening a container around a now-hidden session.
    pub(super) fn toggle_sidebar_fold(&mut self) -> bool {
        let previous = self.cursor.clone();
        let previous_session = self.cursor_session_uid();
        if let Cursor::Session(wi, si) = self.cursor {
            let target = if self.tree_view() {
                let tree = self.task_tree_unfolded();
                let row = tree.rows.get(&VisualItem::Session(wi, si))
                    .or_else(|| tree.rows.get(&VisualItem::ContinuousTeamSession(wi, si)));
                let workspace = tree.foldable.contains(&wi).then_some(Cursor::Workspace(wi));
                let enclosing = row.into_iter().flat_map(|r| r.cells.iter().rev()).find_map(|node| match node {
                    Node::Workspace(parent) if tree.foldable.contains(parent) => Some(Cursor::Workspace(*parent)),
                    Node::Division(key) => Some(Cursor::Division(key.clone())),
                    Node::Group(key) => Some(Cursor::Org(key.clone())),
                    _ => None,
                });
                workspace.or(enclosing).or_else(|| {
                    tree.row_sections.get(&VisualItem::Session(wi, si))
                        .or_else(|| tree.row_sections.get(&VisualItem::ContinuousTeamSession(wi, si)))
                        .filter(|id| self.section_by_id(id).is_some())
                        .map(|id| Cursor::Section(id.clone()))
                })
            } else if self.team_view_shown() {
                let rows = self.visual_items_team_unfolded();
                rows.iter().position(|r| *r == VisualItem::Session(wi, si)).and_then(|at| {
                    rows[..at].iter().rev().find_map(|r| match r {
                        VisualItem::OrgHeader { key, .. } => Some(Cursor::Org(key.clone())),
                        _ => None,
                    })
                })
            } else {
                None
            };
            let Some(target) = target else { return false; };
            self.cursor = target;
        }
        let mut changed = self.toggle_backtest_fold() || self.toggle_tree_fold() || self.toggle_section_fold();
        // A singleton backtest has no fleet; its container is the whole group.
        if !changed && matches!(self.cursor, Cursor::Backtest(BacktestCursor::Run(_))) {
            self.cursor = Cursor::Backtest(BacktestCursor::Group);
            changed = self.toggle_backtest_fold();
        }
        if changed {
            // A filtered-out header cannot hold the selection after collapse.
            if self.sidebar_filter.is_some() && self.sidebar_cursor_index(&self.visual_items()).is_none() {
                self.sidebar_filter = None;
                self.sidebar_filter_dim = false;
            }
            self.note_session_focus_change(previous_session);
        } else {
            self.cursor = previous;
        }
        changed
    }

    /// Space/Enter on a workspace (Task sub-view), division or Team header:
    /// fold or unfold it. A workspace without nested blocks has nothing to
    /// fold.
    pub(crate) fn toggle_tree_fold(&mut self) -> bool {
        let (set, id) = match self.cursor.clone() {
            Cursor::Workspace(wi) if self.workspace_header_is_tree_row() => {
                let Some(ws_id) = self.workspaces.get(wi).map(|w| w.id.clone()) else {
                    return false;
                };
                if !self.folded_workspaces.contains(&ws_id)
                    && !self.task_tree_unfolded().foldable.contains(&wi)
                {
                    self.set_status_msg("No subtasks to fold");
                    return true;
                }
                (&mut self.folded_workspaces, ws_id)
            }
            Cursor::Division(key) => (&mut self.folded_divisions, key.fold_key()),
            Cursor::Session(wi, _) if self.task_tree_unfolded().foldable.contains(&wi) => {
                let Some(ws) = self.workspaces.get(wi) else { return false; };
                (&mut self.folded_workspaces, ws.id.clone())
            }
            Cursor::Session(_, _) => return false,
            Cursor::Org(key) if checkout_key_workspace(&key).is_some() => return false,
            Cursor::Org(key) => (&mut self.folded_org, key),
            _ => return false,
        };
        if !set.remove(&id) {
            set.insert(id);
        }
        self.save_session_manifest();
        self.needs_redraw = true;
        true
    }


    /// The A-e Lead field: Owner, then the task's live agent sessions as
    /// `(uid, label)` in spawn order (a pinned session that no longer qualifies is listed
    /// too, marked, so the form shows it), and the current pin.
    pub(super) fn lead_choices(&self, task_id: &str) -> (Vec<(String, String)>, Option<String>) {
        let pinned = self
            .find_task_entry(task_id)
            .and_then(|e| e.metadata.as_ref())
            .and_then(pinned_lead)
            .map(str::to_owned);
        let mut choices: Vec<(String, String)> = self
            .workspaces
            .iter()
            .filter(|w| !w.is_closed)
            .flat_map(|w| &w.sessions)
            .filter(|ts| ts.task_id.as_deref() == Some(task_id))
            .filter(|ts| !ts.session.exited && is_agent_engine(&ts.session_type))
            .map(|ts| (ts.uid.clone(), ts.label.clone()))
            .collect();
        choices.sort_by(|a, b| {
            spawn_order(&a.0)
                .cmp(&spawn_order(&b.0))
                .then_with(|| a.0.cmp(&b.0))
        });
        // Owner can lead any task (shown first after auto).
        choices.insert(0, (OWNER_LEAD.to_owned(), "Owner".to_owned()));
        let pinned = pinned.map(|p| if is_owner_pin(&p) { OWNER_LEAD.to_owned() } else { p });
        if let Some(p) = pinned
            .as_ref()
            .filter(|p| !choices.iter().any(|(u, _)| u == *p))
        {
            choices.push((p.clone(), format!("{p} (not a live agent here)")));
        }
        (choices, pinned)
    }

    /// For a nested workspace (drawn inside another task's block), the
    /// section it inherits from its root block, as the A-e Section field
    /// shows it. None for a top-level block.
    pub(super) fn nested_section_label(&self, workspace_id: &str) -> Option<String> {
        let wi = self.workspaces.iter().position(|w| w.id == workspace_id)?;
        let root = *self.task_tree_unfolded().block_root.get(&wi)?;
        if root == wi {
            return None;
        }
        let section = self.section_of_workspace(root).map_or_else(
            || "none".to_string(),
            |id| {
                self.section_by_id(&id)
                    .map_or(id.clone(), |s| s.name.clone())
            },
        );
        Some(format!(
            "inherits {section} from {} (nested)",
            self.workspaces[root].name
        ))
    }

    /// Write a task's lead pin locally (the ★ moves at once); returns the
    /// previous pin.
    pub(super) fn set_local_lead_pin(
        &mut self,
        task_id: &str,
        pin: Option<String>,
    ) -> Option<String> {
        let task = self
            .tasks
            .iter_mut()
            .find(|t| t.task_id.as_deref() == Some(task_id))?;
        let meta = task.metadata.get_or_insert_with(|| serde_json::json!({}));
        let previous = pinned_lead(meta).map(str::to_owned);
        if let Some(m) = meta.as_object_mut() {
            m.insert(
                "lead_session_uid".into(),
                pin.map_or(serde_json::Value::Null, Into::into),
            );
        }
        previous
    }

    /// The API refused a lead pin: restore the previous one, unless a newer
    /// pin has been set locally since.
    pub(super) fn on_task_lead_failed(
        &mut self,
        task_id: &str,
        attempted: Option<String>,
        previous: Option<String>,
        error: &str,
    ) {
        let current = self
            .find_task_entry(task_id)
            .and_then(|t| t.metadata.as_ref())
            .and_then(pinned_lead)
            .map(str::to_owned);
        if current == attempted {
            self.set_local_lead_pin(task_id, previous);
            self.needs_redraw = true;
        }
        self.set_status_msg(&format!("Lead not saved: {error}"));
    }

    /// Reporting lines and live reports, from the task tree and the live
    /// sessions; build it once per frame (see [`OrgIndex`]).
    pub(crate) fn org_index(&self) -> OrgIndex {
        let parents: HashMap<String, String> = self
            .task_parent_map()
            .into_iter()
            .map(|(t, p)| (t.to_owned(), p.to_owned()))
            .collect();
        // Borrowed: the planning snapshot's done tasks number thousands.
        let mut closed: HashSet<&str> = self
            .planning
            .loaded_tasks()
            .filter(|t| matches!(t.status, crate::planning::PlanStatus::Done | crate::planning::PlanStatus::Archived))
            .map(|t| t.id.as_str())
            .collect();
        closed.extend(self.sidebar_done_task_ids.iter().map(String::as_str));
        closed.extend(
            self.tasks
                .iter()
                .filter(|t| t.api_status == TaskStatus::Done)
                .filter_map(|t| t.task_id.as_deref()),
        );
        // Walk up from every open task with a live agent session: each open
        // task on the way is a live report of its parent. A closed task
        // breaks the chain.
        let mut active: HashSet<String> = HashSet::new();
        let mut reports: HashSet<String> = HashSet::new();
        let staffed = self
            .workspaces
            .iter()
            .filter(|w| !w.is_closed)
            .flat_map(|w| &w.sessions)
            .filter(|ts| !ts.session.exited && is_agent_engine(&ts.session_type))
            .filter_map(|ts| ts.task_id.as_deref());
        for t in staffed {
            let mut cur = t;
            while !closed.contains(cur) && active.insert(cur.to_owned()) {
                let Some(p) = parents.get(cur) else { break };
                reports.insert(p.clone());
                cur = p;
            }
        }
        OrgIndex { parents, reports }
    }

    /// Leader marks by session uid: the lead (shared rule, [`task_leads`])
    /// of each task with live reports gets its level's glyph. The sidebar
    /// and the F6 org chart both draw these.
    ///
    /// [`task_leads`]: App::task_leads
    pub(crate) fn leader_marks(&self, org: &OrgIndex) -> HashMap<String, &'static str> {
        self.task_leads()
            .into_iter()
            .filter(|(t, _)| org.has_reports(t))
            .map(|(t, uid)| (uid, leader_glyph(org.level(&t))))
            .collect()
    }

    /// Every task's lead by the shared rule ([`task_lead`]): tasks with
    /// sessions, division roots (Owner stands in when nobody is live) and
    /// tasks pinned to Owner. A task's pin comes from its work-list row's
    /// metadata (which A-e updates at once) when that is loaded, else from
    /// the planning row.
    pub(crate) fn all_leads(&self) -> HashMap<String, Lead> {
        let mut by_task: HashMap<&str, Vec<LeadCandidate>> = HashMap::new();
        for ws in self.workspaces.iter().filter(|w| !w.is_closed) {
            for ts in &ws.sessions {
                if let Some(t) = ts.task_id.as_deref() {
                    by_task.entry(t).or_default().push(LeadCandidate {
                        uid: &ts.uid,
                        engine: &ts.session_type,
                        live: !ts.session.exited,
                    });
                }
            }
        }
        let mut pins = self.planning.lead_pins();
        // A work-list row's metadata (which A-e updates at once) wins; a row
        // without metadata (not loaded) leaves the planning row's pin.
        for t in &self.tasks {
            if let (Some(id), Some(meta)) = (t.task_id.as_ref(), t.metadata.as_ref()) {
                match pinned_lead(meta) {
                    Some(pin) => pins.insert(id.clone(), pin.to_owned()),
                    None => pins.remove(id),
                };
            }
        }
        let roots: HashSet<String> = self
            .planning
            .divisions_by_task()
            .into_iter()
            .filter(|(_, d)| d.coordinator)
            .map(|(t, _)| t)
            .collect();
        let mut ids: HashSet<&str> = by_task.keys().copied().collect();
        ids.extend(roots.iter().map(String::as_str));
        ids.extend(pins.iter().filter(|(_, p)| is_owner_pin(p)).map(|(t, _)| t.as_str()));
        ids.into_iter()
            .map(|t| {
                let candidates = by_task.get(t).map_or(&[][..], Vec::as_slice);
                (t.to_owned(), task_lead(pins.get(t).map(String::as_str), candidates, roots.contains(t)))
            })
            .filter(|(_, lead)| *lead != Lead::None)
            .collect()
    }

    /// Lead session of every task whose lead is a session.
    pub(super) fn task_leads(&self) -> HashMap<String, String> {
        self.all_leads()
            .into_iter()
            .filter_map(|(t, lead)| Some((t, lead.session()?.to_owned())))
            .collect()
    }

    /// Tasks Owner leads, with whether Owner only stands in.
    pub(crate) fn owner_leads(&self) -> HashMap<String, bool> {
        self.all_leads()
            .into_iter()
            .filter_map(|(t, lead)| match lead {
                Lead::Owner { stand_in } => Some((t, stand_in)),
                _ => None,
            })
            .collect()
    }
}

/// Leader marks by level below Owner, shared by the sidebar and the F6 org
/// chart: ★ for a root task's lead, ☆ one level down, then ✦, then ✧ for
/// every deeper level. ◆ is taken (divisions, coordinators).
pub(crate) const LEADER_GLYPHS: [&str; 4] = ["\u{2605}", "\u{2606}", "\u{2726}", "\u{2727}"];

/// The leader mark for a lead at `level` (1 = a root task).
pub(crate) fn leader_glyph(level: usize) -> &'static str {
    LEADER_GLYPHS[level.clamp(1, LEADER_GLYPHS.len()) - 1]
}

// The lead rule is shared with the daemon's `org` tool: one function.
pub(crate) use cm_daemon::org::{
    is_agent_engine, is_owner_pin, pinned_lead, spawn_order, task_lead, Lead,
    LeadCandidate, OWNER_LEAD,
};
#[cfg(test)]
mod task_command_tests {
    use super::*;
    use super::super::sections::layout_tests::{bare_ws, task, test_app, sidebar_buffer};
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    fn session(app: &mut App, wi: usize, tid: &str, uid: &str, engine: &str) {
        let pty =
            crate::session::Session::new("/bin/true", &[], 80, 24, None, HashMap::new(), None)
                .unwrap();
        let mut ts = super::super::model::make_simple_session_with_uid(
            uid.to_string(),
            uid,
            engine,
            pty,
            None,
        );
        ts.task_id = Some(tid.into());
        ts.session.exited = false;
        app.workspaces[wi].sessions.push(ts);
    }

    fn org_app() -> App {
        let mut app = test_app();
        app.sidebar_view = SidebarView::Task;
        app.workspaces = ["r", "c", "g", "o", "l"].into_iter().map(bare_ws).collect();
        app.tasks = vec![
            task("tr", "r", None),
            task("tr2", "r", Some("tr")),
            task("tc", "c", Some("tr")),
            task("tg", "g", Some("tc")),
            task("tx", "gone", Some("tr")),
            task("to", "o", Some("tx")),
            task("tl", "l", None),
        ];
        for (wi, t, uid) in [
            (0, "tr", "ts-10-0"),
            (0, "tr2", "ts-11-0"),
            (1, "tc", "ts-12-0"),
            (2, "tg", "ts-13-0"),
            (3, "to", "ts-14-0"),
            (4, "tl", "ts-15-0"),
        ] {
            session(&mut app, wi, t, uid, "codex");
        }
        app
    }

    fn outline(app: &App) -> Vec<String> {
        let tree = app.task_tree();
        tree.items
            .iter()
            .filter_map(|vi| {
                let label = match vi {
                    VisualItem::WorkspaceHeader(wi) => format!("ws:{}", app.workspaces[*wi].id),
                    VisualItem::Session(wi, si) => app.workspaces[*wi].sessions[*si].uid.clone(),
                    VisualItem::DivisionHeader(key) => format!("division:{}", key.id),
                    _ => return None,
                };
                let row = &tree.rows[vi];
                Some(format!("{}{label}", ">".repeat(row.cells.len())))
            })
            .collect()
    }

    fn chart_marks(app: &App) -> HashMap<String, &'static str> {
        let mut out = HashMap::new();
        for show_bash in [false, true] {
            for node in app.org_model(show_bash).nodes {
                for s in node.sessions {
                    if let Some(g) = s.mark {
                        assert_eq!(*out.entry(s.uid.clone()).or_insert(g), g, "{}", s.uid);
                    }
                }
            }
        }
        out
    }

    fn sidebar_marks(app: &mut App) -> HashMap<String, &'static str> {
        let buffer = sidebar_buffer(app, 40);
        let mut out = HashMap::new();
        for y in 0..40u16 {
            let row: String = (0..40u16).map(|x| buffer[(x, y)].symbol().to_string()).collect();
            for g in LEADER_GLYPHS {
                if let Some(at) = row.find(&format!("{g} ts-")) {
                    let uid: String = row[at + g.len() + 1..].split_whitespace().next().unwrap().into();
                    out.insert(uid, g);
                }
            }
        }
        out
    }

    fn division_task(id: &str, parent: Option<&str>, coordinator: bool) -> crate::api::Task {
        serde_json::from_value(serde_json::json!({
            "id": id, "slug": id, "created_at": "2026-10-20T00:00:00Z", "repo_url": "", "repo_branch": "main",
            "status": "running", "project": "p", "parent_task_id": parent,
            "initiative_id": "div-1",
            "initiative": {"id": "div-1", "name": "Trader", "kind": "division",
                           "coordinator_task_id": if coordinator { id } else { "tr" }},
        }))
        .unwrap()
    }

    fn owner_division_app() -> App {
        let mut app = org_app();
        app.planning.update_from_api(vec![
            division_task("tr", None, true),
            division_task("tc", Some("tr"), false),
            division_task("tl", None, false),
        ]);
        app
    }

    #[test]
    fn a_workspace_header_keeps_the_cursor_through_a_task_refresh() {
        let mut app = org_app();
        let api = |id: &str, parent: Option<&str>| -> crate::api::Task {
            serde_json::from_value(serde_json::json!({
                "id": id, "created_at": "2026-10-21T00:00:00Z", "repo_url": "",
                "repo_branch": "main", "name": id, "status": "running",
                "parent_task_id": parent,
            }))
            .unwrap()
        };
        let feed = vec![
            api("tr", None),
            api("tr2", Some("tr")),
            api("tc", Some("tr")),
            api("tg", Some("tc")),
            api("to", Some("tx")),
            api("tl", None),
        ];
        // Move c to the end first, so the re-sort really moves it.
        let c = app.workspaces.remove(1);
        app.workspaces.push(c);
        app.cursor = Cursor::Workspace(4);
        for _ in 0..3 {
            app.reconcile_tasks(feed.clone());
            let Cursor::Workspace(wi) = &app.cursor else {
                panic!("cursor left the workspace header: {:?}", app.cursor);
            };
            assert_eq!(app.workspaces[*wi].id, "c");
        }
        // A workspace whose task only its sessions know (not in the feed
        // yet) holds the cursor too: its header is a tree row.
        app.tasks.retain(|t| t.task_id.as_deref() != Some("tl"));
        let wl = app.workspaces.iter().position(|w| w.id == "l").unwrap();
        app.cursor = Cursor::Workspace(wl);
        app.clamp_cursor();
        assert_eq!(app.cursor, Cursor::Workspace(wl));
        assert_eq!(app.workspace_task(wl).as_deref(), Some("tl"));
    }

    #[test]
    fn only_leads_with_reports_carry_their_levels_mark_in_both_views() {
        assert_eq!(
            (1..=6).map(leader_glyph).collect::<Vec<_>>(),
            ["\u{2605}", "\u{2606}", "\u{2726}", "\u{2727}", "\u{2727}", "\u{2727}"]
        );
        assert_eq!(leader_glyph(0), "\u{2605}");
        assert!(!LEADER_GLYPHS.contains(&"\u{25c6}"), "◆ marks divisions");
        let mut app = org_app();
        // A deeper chain: tg → tz (level 4) → ty (level 5).
        app.workspaces.push(bare_ws("z"));
        app.workspaces.push(bare_ws("y"));
        app.tasks.push(task("tz", "z", Some("tg")));
        app.tasks.push(task("ty", "y", Some("tz")));
        session(&mut app, 5, "tz", "ts-16-0", "codex");
        session(&mut app, 6, "ty", "ts-17-0", "codex");
        let org = app.org_index();
        assert_eq!(
            ["tr", "tr2", "tc", "tg", "tx", "to", "tz", "ty", "tl"].map(|t| org.level(t)),
            [1, 2, 2, 3, 2, 3, 4, 5, 1]
        );
        let marks = app.leader_marks(&app.task_tree().org);
        let expected = HashMap::from([
            ("ts-10-0".to_string(), "\u{2605}"), // tr: tr2, c and o report to it
            ("ts-12-0".to_string(), "\u{2606}"), // tc: g
            ("ts-13-0".to_string(), "\u{2726}"), // tg: z
            ("ts-16-0".to_string(), "\u{2727}"), // tz: y
        ]);
        assert_eq!(marks, expected, "leaves (tr2, to, ty, tl) carry none");
        assert!(chart_marks(&app).is_empty(), "task ancestry does not create displayed org marks");
    }

    #[test]
    fn only_live_reports_confer_leader_marks_in_both_views() {
        // tc's only report is g (tg, one codex session).
        let base = || {
            let mut app = org_app();
            app.cursor = Cursor::Workspace(4);
            app
        };
        let mut app = base();
        assert!(sidebar_marks(&mut app).is_empty());
        assert!(chart_marks(&app).is_empty());

        // Sessionless: g's workspace stays, its session is gone.
        let mut app = base();
        app.workspaces[2].sessions.clear();
        // Bash-only.
        let mut bash = base();
        bash.workspaces[2].sessions.clear();
        session(&mut bash, 2, "tg", "ts-13-0", "bash");
        // Only an exited agent.
        let mut exited = base();
        exited.workspaces[2].sessions[0].session.exited = true;
        // Done, kept on disk: by the planning feed, or by the work list.
        let mut done = base();
        done.sidebar_done_task_ids.insert("tg".into());
        let mut done_entry = base();
        done_entry.tasks.iter_mut().find(|t| t.task_id.as_deref() == Some("tg")).unwrap().api_status =
            TaskStatus::Done;
        for (case, app) in [
            ("sessionless", &mut app),
            ("bash-only", &mut bash),
            ("exited", &mut exited),
            ("done", &mut done),
            ("done entry", &mut done_entry),
        ] {
            assert!(!app.org_index().has_reports("tc"), "{case}");
            let sidebar = sidebar_marks(app);
            assert!(!sidebar.contains_key("ts-12-0"), "{case}: no mark on tc's lead");
            assert_eq!(chart_marks(app), sidebar, "{case}: the chart agrees");
            assert!(sidebar.is_empty(), "{case}: no task-derived marks");
        }

        // tr's lead exits: the mark moves to its next live agent, in both
        // views; with no live agent left, neither view marks tr.
        let mut app = base();
        session(&mut app, 0, "tr", "ts-30-0", "claude");
        app.workspaces[0].sessions[0].session.exited = true; // ts-10-0
        let sidebar = sidebar_marks(&mut app);
        assert!(sidebar.is_empty());
        assert!(!sidebar.contains_key("ts-10-0"));
        assert_eq!(chart_marks(&app), sidebar);
        let last = app.workspaces[0].sessions.len() - 1;
        app.workspaces[0].sessions[last].session.exited = true;
        let sidebar = sidebar_marks(&mut app);
        assert!(!sidebar.contains_key("ts-10-0") && !sidebar.contains_key("ts-30-0"));
        assert_eq!(chart_marks(&app), sidebar);
    }

    #[test]
    fn saved_task_folds_migrate_to_their_workspace() {
        let workspaces = ["c".to_string(), "c2".to_string()];
        let folds = std::collections::BTreeSet::from([
            serde_json::to_string(&["c", "tc"]).unwrap(),
            "c2".to_string(),
            "tc".to_string(),
            serde_json::to_string(&["gone", "tg"]).unwrap(),
        ]);
        let migrated = migrate_workspace_folds(&folds, workspaces.iter());
        assert_eq!(migrated, HashSet::from(["c".to_string(), "c2".to_string()]));
        let saved = migrated.iter().cloned().collect();
        assert_eq!(migrate_workspace_folds(&saved, workspaces.iter()), migrated, "stable");
    }

    #[test]
    fn a_workspace_header_never_stands_in_for_its_session() {
        let mut app = org_app();
        app.cursor = Cursor::Workspace(4);
        assert!(app.active_session().is_none());
        assert!(app.active_session_mut().is_none());
        app.sidebar_view = SidebarView::Status;
        assert!(app.active_session().is_some());
    }

    #[test]
    fn fold_state_rides_the_manifest() {
        let mut app = org_app();
        app.folded_workspaces.insert("c".into());
        app.folded_divisions.insert("div-1".into());
        let manifest: cm_daemon::manifest::Manifest = serde_json::from_value(serde_json::json!({
            "folded_tasks": ["tc"], "folded_divisions": ["div-1"],
        }))
        .unwrap();
        assert!(
            manifest.folded_tasks.contains("tc") && manifest.folded_divisions.contains("div-1")
        );
        let json = serde_json::to_value(&cm_daemon::manifest::Manifest::default()).unwrap();
        assert!(
            json.get("folded_tasks").is_none(),
            "empty sets stay out of the file"
        );
    }

    #[test]
    fn owner_leads_match_the_shared_rule() {
        let mut app = owner_division_app();
        let rows: HashMap<&str, serde_json::Value> = [
            ("tr", serde_json::json!({"id": "tr", "initiative": {"kind": "division", "coordinator_task_id": "tr"}})),
            ("tc", serde_json::json!({"id": "tc", "initiative": {"kind": "division", "coordinator_task_id": "tr"}})),
            ("tl", serde_json::json!({"id": "tl", "initiative": {"kind": "division", "coordinator_task_id": "tr"}})),
            ("tg", serde_json::json!({"id": "tg"})),
        ]
        .into();
        let check = |app: &App, why: &str| {
            let leads = app.all_leads();
            for (t, row) in &rows {
                let owned: Vec<(String, String, bool)> = app
                    .workspaces
                    .iter()
                    .flat_map(|w| &w.sessions)
                    .filter(|s| s.task_id.as_deref() == Some(*t))
                    .map(|s| (s.uid.clone(), s.session_type.clone(), !s.session.exited))
                    .collect();
                let candidates: Vec<LeadCandidate> =
                    owned.iter().map(|(uid, engine, live)| LeadCandidate { uid, engine, live: *live }).collect();
                let pin = app.find_task_entry(t).and_then(|e| e.metadata.as_ref()).and_then(pinned_lead).map(str::to_owned);
                let want = task_lead(pin.as_deref(), &candidates, cm_daemon::org::is_division_root(row));
                assert_eq!(leads.get(*t).cloned().unwrap_or(Lead::None), want, "{why}: {t}");
            }
        };
        check(&app, "every task has a live session");
        assert!(app.owner_leads().is_empty());
        // The root loses its session: Owner stands in; a member doesn't.
        app.workspaces[0].sessions.retain(|s| s.uid != "ts-10-0");
        app.workspaces[4].sessions.clear(); // tl
        check(&app, "root and tl without a session");
        assert_eq!(app.owner_leads(), HashMap::from([("tr".to_string(), true)]));
        assert!(!app.all_leads().contains_key("tl"), "a non-root task with no lead has none");
        // A live session overrides the stand-in again.
        let pty = crate::session::Session::new("/bin/true", &[], 80, 24, None, HashMap::new(), None).unwrap();
        let mut ts = super::super::model::make_simple_session_with_uid("ts-30-0".into(), "ts-30-0", "claude", pty, None);
        ts.task_id = Some("tr".into());
        ts.session.exited = false;
        app.workspaces[0].sessions.push(ts);
        assert_eq!(app.all_leads()["tr"], Lead::Session("ts-30-0".into()));
        // Explicit Owner on tc: Owner leads even with tc's live session, and
        // that session loses its ★ (sessions only lead when Owner doesn't).
        app.set_local_lead_pin("tc", Some("owner".into()));
        check(&app, "tc pinned to Owner");
        assert_eq!(app.all_leads()["tc"], Lead::Owner { stand_in: false });
        assert!(!app.task_leads().contains_key("tc"));
        assert!(!app.leader_marks(&app.task_tree().org).contains_key("ts-12-0"));
        assert_eq!(app.leader_marks(&app.task_tree().org).get("ts-30-0"), Some(&"\u{2605}"), "tr's lead keeps its mark");
    }

    #[test]
    fn a_planning_pin_shows_when_the_work_list_row_has_no_metadata() {
        let mut app = org_app();
        let mut pinned = division_task("tc", Some("tr"), false);
        pinned.metadata = Some(serde_json::json!({"lead_session_uid": "owner"}));
        app.planning.update_from_api(vec![division_task("tr", None, true), pinned]);
        assert!(app.find_task_entry("tc").unwrap().metadata.is_none());
        assert_eq!(app.all_leads()["tc"], Lead::Owner { stand_in: false });
        // Loaded work-list metadata wins, both ways.
        app.set_local_lead_pin("tc", None);
        assert_eq!(app.all_leads()["tc"], Lead::Session("ts-12-0".into()));
    }

    #[test]
    fn the_lead_field_offers_owner() {
        let mut app = owner_division_app();
        let (choices, pinned) = app.lead_choices("tc");
        assert_eq!(choices[0], ("owner".to_string(), "Owner".to_string()));
        assert_eq!(pinned, None);
        app.cursor = Cursor::Workspace(1);
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        assert!(app.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::ALT))));
        for _ in 0..5 {
            app.handle_event(&key(KeyCode::Tab));
        }
        app.handle_event(&key(KeyCode::Right));
        let InputMode::WorkspaceSettings { tasks, task_at, active_field, .. } = &app.input_mode else { panic!("open") };
        assert_eq!(*active_field, 5);
        assert_eq!(tasks[*task_at].task_id, "tc");
        assert_eq!(tasks[*task_at].lead.as_deref(), Some("owner"));
        app.handle_event(&key(KeyCode::Enter));
        let meta = app.find_task_entry("tc").and_then(|t| t.metadata.as_ref()).unwrap();
        assert_eq!(pinned_lead(meta), Some("owner"));
        assert_eq!(app.lead_choices("tc").1.as_deref(), Some("owner"));
    }

    #[test]
    fn owner_led_headers_carry_the_level_mark_with_the_owner_crown() {
        let mut app = owner_division_app();
        app.workspaces[0].sessions.retain(|s| s.uid != "ts-10-0"); // tr: stand-in
        app.set_local_lead_pin("tc", Some("owner".into()));
        let buffer = sidebar_buffer(&mut app, 30);
        let rows: Vec<String> = (0..30u16).map(|y| (0..40u16).map(|x| buffer[(x, y)].symbol().to_string()).collect()).collect();
        let joined = rows.join("\n");
        assert!(!joined.contains("Trader"), "legacy division headings do not place workspace rows: {joined}");
        assert!(!rows.iter().any(|r| r.contains("\u{2605}\u{2654} \u{25c6} r")), "task-derived Owner mark: {joined}");
        assert!(!rows.iter().any(|r| r.contains("\u{2606}\u{2654} c")), "task-derived Owner mark: {joined}");
        assert!(!rows.iter().any(|r| r.contains("\u{2654} l")), "tl is led by its session: {joined}");
    }

    #[test]
    fn the_lead_field_pins_another_session() {
        let mut app = org_app();
        session(&mut app, 1, "tc", "ts-20-0", "claude");
        session(&mut app, 1, "tc", "ts-05-0", "bash");
        app.tasks
            .iter_mut()
            .find(|t| t.task_id.as_deref() == Some("tc"))
            .unwrap()
            .workspace_id = Some("c".into());
        assert_eq!(app.task_leads()["tc"], "ts-12-0");
        app.cursor = Cursor::Workspace(1);
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        assert!(app.handle_event(&Event::Key(KeyEvent::new(
            KeyCode::Char('e'),
            KeyModifiers::ALT
        ))));
        let InputMode::WorkspaceSettings { tasks, .. } = &app.input_mode else {
            panic!(
                "workspace settings, got {:?}",
                std::mem::discriminant(&app.input_mode)
            );
        };
        assert_eq!(tasks.len(), 1, "c's one task");
        assert_eq!(tasks[0].lead, None, "no pin yet: auto");
        let uids: Vec<&str> = tasks[0].lead_choices.iter().map(|(u, _)| u.as_str()).collect();
        assert_eq!(
            uids,
            ["owner", "ts-12-0", "ts-20-0"],
            "Owner, then live agents only, in spawn order"
        );
        for _ in 0..5 {
            app.handle_event(&key(KeyCode::Tab));
        }
        app.handle_event(&key(KeyCode::Left));
        let InputMode::WorkspaceSettings { tasks, .. } = &app.input_mode else {
            panic!("still open")
        };
        assert_eq!(
            tasks[0].lead.as_deref(),
            Some("ts-20-0"),
            "← wraps from auto to the last choice"
        );
        app.handle_event(&key(KeyCode::Enter));
        assert!(matches!(app.input_mode, InputMode::Normal));
        assert_eq!(app.task_leads()["tc"], "ts-20-0");
        let meta = app
            .find_task_entry("tc")
            .and_then(|t| t.metadata.as_ref())
            .unwrap();
        assert_eq!(pinned_lead(meta), Some("ts-20-0"));
    }

    #[test]
    fn a_parent_cycle_in_one_workspace_keeps_its_sessions() {
        let mut app = test_app();
        app.sidebar_view = SidebarView::Task;
        app.workspaces = vec![bare_ws("w")];
        app.tasks = vec![task("t2", "w", Some("t1")), task("t1", "w", Some("t2"))];
        session(&mut app, 0, "t1", "ts-1-0", "codex");
        session(&mut app, 0, "t2", "ts-2-0", "codex");
        assert_eq!(outline(&app), ["ws:w", "ts-1-0", "ts-2-0"]);
        assert_eq!(app.workspace_task(0).as_deref(), Some("t1"), "the cycle breaks at t1");
    }

    #[test]
    fn a_vanished_header_moves_the_cursor_to_a_row() {
        let mut app = org_app();
        app.cursor = Cursor::Division(DivisionKey { id: "div-gone".into(), section: None });
        app.clamp_cursor();
        assert_eq!(app.cursor, Cursor::Workspace(0));
        // tl's only session leaves: the cursor moves to l's header.
        app.workspaces[4].sessions.clear();
        app.cursor = Cursor::Session(4, 0);
        app.clamp_cursor();
        assert_eq!(app.cursor, Cursor::Workspace(4));
    }

    #[test]
    fn a_failed_lead_pin_rolls_back_unless_superseded() {
        let mut app = org_app();
        let previous = app.set_local_lead_pin("tc", Some("ts-12-0".into()));
        assert_eq!(previous, None);
        app.on_task_lead_failed("tc", Some("ts-12-0".into()), previous, "500");
        let pin = |app: &App| {
            app.find_task_entry("tc")
                .and_then(|t| t.metadata.as_ref())
                .and_then(pinned_lead)
                .map(str::to_owned)
        };
        assert_eq!(pin(&app), None, "rolled back");
        app.set_local_lead_pin("tc", Some("ts-12-0".into()));
        app.set_local_lead_pin("tc", Some("ts-99-0".into()));
        app.on_task_lead_failed("tc", Some("ts-12-0".into()), None, "500");
        assert_eq!(pin(&app).as_deref(), Some("ts-99-0"), "a newer pin is kept");
    }

    #[test]
    fn the_workspace_row_stands_for_its_task() {
        let mut app = org_app();
        app.tasks
            .iter_mut()
            .find(|t| t.task_id.as_deref() == Some("tc"))
            .unwrap()
            .prompt = Some("Fix the flaky bench".into());
        app.cursor = Cursor::Workspace(1);
        let peek = format!("{:?}", app.build_peek_lines());
        assert!(peek.contains("Fix the flaky bench"), "{peek}");
        assert!(!peek.contains("Also here"), "{peek}");
        assert_eq!(app.cursor_scope_task_id().as_deref(), Some("tc"));
        assert_eq!(app.cursor_task_id(), None, "A-x on the row deletes the workspace, not the task");
        // A second, unrelated task in c's checkout.
        app.tasks.push(task("tq", "c", None));
        assert_eq!(app.workspace_tasks(1), ["tc", "tq"]);
        assert_eq!(app.workspace_task(1), None);
        assert_eq!(app.cursor_scope_task_id(), None, "ambiguous: a session row picks");
        let peek = format!("{:?}", app.build_peek_lines());
        assert!(peek.contains("Fix the flaky bench") && peek.contains("Also here"), "{peek}");
        app.open_session_settings();
        let InputMode::WorkspaceSettings { tasks, .. } = &app.input_mode else {
            panic!("workspace settings")
        };
        let ids: Vec<&str> = tasks.iter().map(|t| t.task_id.as_str()).collect();
        assert_eq!(ids, ["tc", "tq"]);
    }

    #[test]
    fn the_workspace_form_renames_its_task() {
        let mut app = org_app();
        app.cursor = Cursor::Workspace(4);
        app.open_session_settings();
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        for _ in 0..4 {
            app.handle_event(&key(KeyCode::Tab));
        }
        for c in "-v2".chars() {
            app.handle_event(&key(KeyCode::Char(c)));
        }
        app.handle_event(&key(KeyCode::Enter));
        assert!(matches!(app.input_mode, InputMode::Normal));
        let name = |app: &App| app.tasks.iter().find(|t| t.task_id.as_deref() == Some("tl")).unwrap().name.clone();
        assert_eq!(name(&app), "tl-v2");
        assert_eq!(app.workspaces[4].name, "l", "the workspace keeps its own name");
        // The legacy task colour prefills the workspace's Color field, and
        // a save moves it onto the workspace; another workspace showing the
        // same task keeps it as its own.
        app.workspaces.push(bare_ws("l2"));
        session(&mut app, 5, "tl", "ts-50-0", "codex");
        app.task_colors.insert("tl".into(), "cyan".into());
        app.open_session_settings();
        let InputMode::WorkspaceSettings { color, .. } = &app.input_mode else {
            panic!("workspace settings")
        };
        assert_eq!(color.as_deref(), Some("cyan"));
        app.handle_event(&key(KeyCode::Enter));
        assert_eq!(app.workspaces[4].color.as_deref(), Some("cyan"));
        assert_eq!(app.workspaces[5].color.as_deref(), Some("cyan"));
        assert!(!app.task_colors.contains_key("tl"));
    }

    #[test]
    fn task_tree_cache_skips_closed_workspaces_without_sessions() {
        let mut app = org_app();
        let mut gone = super::super::sections::layout_tests::bare_ws("gone");
        gone.is_closed = true;
        app.workspaces.push(gone);
        let gi = app.workspaces.len() - 1;
        let first = app.task_tree_shared();
        app.folded_workspaces.insert("gone".into());
        assert!(std::rc::Rc::ptr_eq(&first, &app.task_tree_shared()));

        app.workspaces[gi].is_closed = false;
        let reopened = app.task_tree_shared();
        assert!(!std::rc::Rc::ptr_eq(&first, &reopened));
        assert!(reopened.items.contains(&VisualItem::WorkspaceHeader(gi)));

        let id = app.workspaces[0].id.clone();
        app.folded_workspaces.insert(id);
        assert!(!std::rc::Rc::ptr_eq(&reopened, &app.task_tree_shared()));
    }

    #[test]
    fn folded_and_unfolded_tree_caches_coexist_and_invalidate() {
        let mut app = org_app();
        let folded = app.task_tree_shared();
        let unfolded = app.task_tree_unfolded();
        assert!(std::rc::Rc::ptr_eq(&folded, &app.task_tree_shared()));
        assert!(std::rc::Rc::ptr_eq(&unfolded, &app.task_tree_unfolded()));
        app.workspaces[0].is_closed = true;
        assert!(!std::rc::Rc::ptr_eq(&folded, &app.task_tree_shared()));
        assert!(!std::rc::Rc::ptr_eq(&unfolded, &app.task_tree_unfolded()));
    }

    #[test]
    fn activity_rebuilds_only_when_a_fold_rollup_can_depend_on_it() {
        let mut app = org_app();
        app.folded_workspaces.clear();
        let host = app.workspaces[0].sessions[0].host_id.clone();
        let uid = app.workspaces[0].sessions[0].uid.clone();
        let initial = app.task_tree_shared();
        app.apply_agent_state(&host, &uid, &serde_json::json!({"state":"working"}));
        assert!(std::rc::Rc::ptr_eq(&initial, &app.task_tree_shared()));
        app.folded_workspaces.insert(app.workspaces[0].id.clone());
        let folded = app.task_tree_shared();
        app.apply_agent_state(&host, &uid, &serde_json::json!({"state":"working-background"}));
        assert!(!std::rc::Rc::ptr_eq(&folded, &app.task_tree_shared()));
    }
}
