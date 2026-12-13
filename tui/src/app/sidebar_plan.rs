//! The Task sidebar's only placement model. Task ancestry, repository paths,
//! session status and section overrides cannot create parent edges.
use super::*;
use cm_daemon::manifest::WorkspaceDisplayAnchor as Anchor;

#[derive(Clone, Debug, Default)]
pub(super) struct WorkspacePlacement {
    pub parent: Option<usize>,
    pub section: Option<String>,
    pub team: Option<String>,
    pub continuous: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct SidebarPlan {
    pub order: Vec<usize>,
    pub workspaces: HashMap<usize, WorkspacePlacement>,
    pub anchors: HashMap<String, Anchor>,
    pub unresolved: HashSet<usize>,
}

fn session_key(ts: &TerminalSession) -> String {
    serde_json::to_string(&(ts.host_id.as_str(), ts.uid.as_str())).unwrap()
}

/// Pure workspace placement. Host-qualified session identities are normalized
/// once. Attribution and saved display ownership are separate: a shared
/// checkout requires a choice, rather than picking by seniority or task name.
pub(super) fn plan_sidebar(
    workspaces: &[Workspace],
    order: Vec<usize>,
    snap: Option<&org_model::OrgSnapshot>,
    sections: &[SidebarSection],
    workspace_sections: &HashMap<String, String>,
    member_sections: &HashMap<String, String>,
    saved: &HashMap<String, Anchor>,
) -> SidebarPlan {
    let mut out = SidebarPlan {
        order,
        anchors: saved.clone(),
        ..Default::default()
    };
    let by_session: HashMap<_, _> = workspaces
        .iter()
        .enumerate()
        .filter(|(_, ws)| !ws.is_closed)
        .flat_map(|(wi, ws)| {
            ws.sessions
                .iter()
                .enumerate()
                .filter(|(_, s)| tree::is_agent_engine(&s.session_type))
                .map(move |(si, s)| ((s.host_id.as_str(), s.uid.as_str()), (wi, si)))
        })
        .collect();
    let by_workspace: HashMap<_, _> = out
        .order
        .iter()
        .map(|&wi| {
            (
                (workspaces[wi].host_id.as_str(), workspaces[wi].id.as_str()),
                wi,
            )
        })
        .collect();
    // Match member_by_session's ambiguity rule while indexing once per plan.
    let mut member_by_session = HashMap::new();
    let mut assistants = HashSet::new();
    if let Some(s) = snap {
        for (index, member) in s.members.iter().enumerate().filter(|(_, m)| !m.retired()) {
            let main = member.main.as_ref().and_then(|m| Some((m.daemon_id.as_deref()?, m.session_uid.as_deref()?)));
            assistants.extend(member.assistants.iter().filter(|a| a.acting_as == "assistant")
                .map(|a| (a.daemon_id.as_str(), a.session_uid.as_str())));
            for key in main.into_iter().chain(member.assistants.iter().map(|a| (a.daemon_id.as_str(), a.session_uid.as_str()))) {
                member_by_session.entry(key).and_modify(|slot: &mut Option<usize>| {
                    if *slot != Some(index) { *slot = None; }
                }).or_insert(Some(index));
            }
        }
    }
    let actual_member = |ts: &TerminalSession| {
        let s = snap?;
        let daemon = s.host_daemons.get(ts.host_id.as_str())?;
        let index = member_by_session.get(&(daemon.as_str(), ts.uid.as_str()))?.as_ref()?;
        s.members.get(*index)
    };
    let is_main = |member: &org_model::Member, ts: &TerminalSession| {
        member.main.as_ref().is_some_and(|main| {
            main.session_uid.as_deref() == Some(ts.uid.as_str())
                && main.daemon_id.as_deref()
                    == snap
                        .and_then(|s| s.host_daemons.get(ts.host_id.as_str()))
                        .map(String::as_str)
        })
    };
    let resolve_member = |ts: &TerminalSession| {
        let mut at = Some(ts);
        let mut seen = HashSet::new();
        while let Some(s) = at.filter(|s| seen.insert((s.host_id.as_str(), s.uid.as_str()))) {
            if let Some(m) = actual_member(s) {
                return Some(m);
            }
            at = s
                .managed_by_uid
                .as_deref()
                .and_then(|uid| by_session.get(&(s.host_id.as_str(), uid)))
                .map(|&(wi, si)| &workspaces[wi].sessions[si]);
        }
        None
    };
    let by_daemon_session: HashMap<_, _> = by_session.iter().map(|(&(host, uid), &(wi, _))| {
        ((snap.and_then(|s| s.host_daemons.get(host)).map(String::as_str), uid), wi)
    }).collect();
    let main_workspace = |member: &org_model::Member| {
        member.main.as_ref().and_then(|main| {
            by_daemon_session.get(&(main.daemon_id.as_deref(), main.session_uid.as_deref()?)).copied()
        })
    };
    let workspace_ref = |wi: usize| {
        (
            workspaces[wi].host_id.as_str().to_owned(),
            workspaces[wi].id.clone(),
        )
    };
    let spawner_workspace = |ts: &TerminalSession, own: usize| {
        let mut parent = ts.managed_by_uid.as_deref();
        let mut seen = HashSet::from([ts.uid.as_str()]);
        while let Some(uid) = parent.filter(|uid| seen.insert(*uid)) {
            let Some(&(wi, si)) = by_session.get(&(ts.host_id.as_str(), uid)) else {
                return (None, true, None);
            };
            if wi != own {
                let spawner = &workspaces[wi].sessions[si];
                return (Some(workspace_ref(wi)), spawner.session.exited, actual_member(spawner));
            }
            parent = workspaces[wi].sessions[si].managed_by_uid.as_deref();
        }
        (None, false, None)
    };
    for &wi in &out.order {
        let ws = &workspaces[wi];
        let previous = saved.get(&ws.id).filter(|a| a.host == ws.host_id.as_str());
        let agents: Vec<_> = ws
            .sessions
            .iter()
            .filter(|s| tree::is_agent_engine(&s.session_type))
            .collect();
        // A same-checkout spawn tree has one root. Multiple unrelated roots
        // (including two member mains) need an explicit display choice.
        let candidates: Vec<_> = agents
            .iter()
            .copied()
            .filter(|s| {
                s.managed_by_uid
                    .as_deref()
                    .and_then(|uid| by_session.get(&(s.host_id.as_str(), uid)))
                    .is_none_or(|&(parent, _)| parent != wi)
                    || actual_member(s).is_some_and(|m| is_main(m, s))
            })
            .collect();
        // An automatic anchor may have been saved while the main was absent.
        // Preserve explicit choices and ambiguity between multiple member mains.
        let live_mains: Vec<_> = agents
            .iter()
            .copied()
            .filter(|s| !s.session.exited && actual_member(s).is_some_and(|m| is_main(m, s)))
            .collect();
        let preferred_main = previous
            .filter(|a| !a.explicit && a.session.is_some())
            .and_then(|_| (live_mains.len() == 1).then(|| live_mains[0]));
        let chosen = preferred_main.or_else(|| {
            previous
                .and_then(|a| a.session.as_deref())
                .and_then(|uid| {
                    agents
                        .iter()
                        .copied()
                        .find(|s| s.uid == uid && s.host_id.as_str() == ws.host_id.as_str())
                })
                .or_else(|| {
                    if previous.is_some_and(|a| a.explicit) {
                        None
                    } else {
                        (candidates.len() == 1).then(|| candidates[0])
                    }
                })
        });
        let mut anchor = if let Some(ts) = chosen {
            let member = resolve_member(ts);
            let (spawn_parent, missing_spawner, spawner_member) = spawner_workspace(ts, wi);
            let main = member.is_some_and(|m| is_main(m, ts)) && actual_member(ts).is_some();
            let mut parent = None;
            if let (Some(s), Some(m)) = (snap, member) {
                if main {
                    let mut manager = m.manager_member_id.as_deref();
                    let mut seen = HashSet::new();
                    while let Some(id) = manager.filter(|id| seen.insert(*id)) {
                        let Some(mgr) = s.member(id).filter(|m| !m.retired() && !m.is_owner())
                        else {
                            break;
                        };
                        if let Some(p) = main_workspace(mgr)
                            .filter(|p| *p != wi && workspaces[*p].host_id == ws.host_id)
                        {
                            parent = Some(workspace_ref(p));
                            break;
                        }
                        manager = mgr.manager_member_id.as_deref();
                    }
                } else {
                    // Reassignment and revival can leave an assistant pointing at
                    // another member's workspace or a retired main. Keep genuine
                    // nested spawns, but use the current main for a broken link.
                    let assistant = actual_member(ts).is_some()
                        && s.host_daemons.get(ts.host_id.as_str()).is_some_and(|daemon|
                            assistants.contains(&(daemon.as_str(), ts.uid.as_str())));
                    let detached = spawn_parent.is_none() || missing_spawner
                        || spawner_member.is_some_and(|other| other.id != m.id);
                    if assistant && detached {
                        parent = main_workspace(m)
                            .filter(|p| *p != wi && workspaces[*p].host_id == ws.host_id)
                            .map(workspace_ref);
                    }
                    parent = parent.or(spawn_parent);
                }
            } else {
                parent = spawn_parent;
            }
            // A missing spawner during restore must not discard a known edge.
            if parent.is_none() && missing_spawner && !main {
                parent = previous.and_then(|a| a.parent.clone());
            }
            let mut continuous = None;
            if let (Some(s), Some(m)) = (snap, member) {
                let mut at = Some(m.id.as_str());
                let mut seen = HashSet::new();
                while let Some(id) = at.filter(|id| seen.insert(*id)) {
                    if let Some(team) = s.teams.iter().filter(|t| !t.archived()).find(|t| {
                        t.continuous
                            .as_ref()
                            .and_then(|c| c.lead_member_id.as_deref())
                            == Some(id)
                    }) {
                        continuous = Some(team.id.clone());
                    }
                    at = s.member(id).and_then(|m| m.manager_member_id.as_deref());
                }
            }
            Anchor {
                host: ws.host_id.as_str().into(),
                session: Some(ts.uid.clone()),
                member: member.map(|m| m.id.clone()),
                parent,
                team: member.and_then(|m| m.primary_team_id.clone()),
                continuous,
                section: member.and_then(|m| {
                    snap.and_then(|s| sections::member_section(s, member_sections, sections, &m.id))
                }),
                explicit: previous.is_some_and(|a| a.explicit),
            }
        } else if agents.is_empty() || previous.is_some_and(|a| a.explicit) {
            previous.cloned().unwrap_or_else(|| Anchor {
                host: ws.host_id.as_str().into(),
                ..Default::default()
            })
        } else {
            out.unresolved.insert(wi);
            Anchor {
                host: ws.host_id.as_str().into(),
                ..Default::default()
            }
        };
        if chosen.is_some()
            && snap.is_none_or(|s| !s.host_daemons.contains_key(ws.host_id.as_str()))
        {
            if let Some(previous) = previous {
                anchor.parent = anchor.parent.or_else(|| previous.parent.clone());
                anchor.member = anchor.member.or_else(|| previous.member.clone());
                anchor.team = anchor.team.or_else(|| previous.team.clone());
                anchor.continuous = anchor.continuous.or_else(|| previous.continuous.clone());
                anchor.section = anchor.section.or_else(|| previous.section.clone());
            }
        }
        // Placement can be unresolved even when co-tenants agree on a
        // section. Preserve that agreement without choosing a display owner.
        if anchor.section.is_none()
            && anchor.parent.is_none()
            && !previous.is_some_and(|a| a.explicit)
        {
            let choices: HashSet<_> = agents
                .iter()
                .filter_map(|s| actual_member(s))
                .filter_map(|m| member_sections.get(&m.id))
                .filter(|choice| {
                    choice.is_empty()
                        || sections.iter().any(|section| section.id == choice.as_str())
                })
                .collect();
            if choices.len() == 1 {
                anchor.section = choices
                    .into_iter()
                    .next()
                    .filter(|s| !s.is_empty())
                    .cloned();
            }
        }
        if let Some(choice) = workspace_sections.get(&ws.id) {
            if choice.is_empty() {
                anchor.section = None;
            } else if sections.iter().any(|s| s.id == *choice) {
                anchor.section = Some(choice.clone());
            }
        }
        if anchor
            .section
            .as_ref()
            .is_some_and(|id| !sections.iter().any(|section| section.id == *id))
        {
            anchor.section = None;
        }
        let parent = anchor
            .parent
            .as_ref()
            .and_then(|(h, id)| by_workspace.get(&(h.as_str(), id.as_str())).copied())
            .filter(|p| *p != wi);
        out.workspaces.insert(
            wi,
            WorkspacePlacement {
                parent,
                section: anchor.section.clone(),
                team: anchor.team.clone(),
                continuous: anchor.continuous.clone(),
            },
        );
        out.anchors.insert(ws.id.clone(), anchor);
    }
    // Break every cycle deterministically by stable workspace identity.
    for &wi in &out.order {
        let mut chain = Vec::new();
        let mut at = Some(wi);
        while let Some(current) = at {
            if let Some(start) = chain.iter().position(|x| *x == current) {
                let root = chain[start..]
                    .iter()
                    .min_by_key(|&&w| workspace_ref(w))
                    .copied()
                    .unwrap();
                out.workspaces.get_mut(&root).unwrap().parent = None;
                break;
            }
            chain.push(current);
            at = out.workspaces[&current].parent;
        }
    }
    // A continuous team is one box. A root's section labels its whole tree;
    // nested overrides remain saved but never silently change parent edges.
    let mut cached_box_sections: HashMap<String, HashSet<Option<String>>> = HashMap::new();
    for anchor in saved.values() {
        if let Some(team) = &anchor.continuous {
            let section = anchor
                .section
                .clone()
                .filter(|id| sections.iter().any(|s| s.id == *id));
            cached_box_sections
                .entry(team.clone())
                .or_default()
                .insert(section);
        }
    }
    let mut box_sections: HashMap<_, _> = cached_box_sections
        .into_iter()
        .map(|(team, choices)| {
            let section = if choices.len() == 1 {
                choices.into_iter().next().unwrap()
            } else {
                None
            };
            (team, section)
        })
        .collect();
    if let Some(s) = snap {
        for team in s.teams.iter().filter(|t| !t.archived()) {
            let Some(lead) = team
                .continuous
                .as_ref()
                .and_then(|c| c.lead_member_id.as_deref())
                .and_then(|id| s.member(id))
            else {
                continue;
            };
            let section = main_workspace(lead)
                .and_then(|wi| out.workspaces.get(&wi))
                .and_then(|w| w.section.clone())
                .or_else(|| sections::member_section(s, member_sections, sections, &lead.id));
            box_sections.insert(team.id.clone(), section);
        }
    }
    for &wi in &out.order {
        if let Some(parent) = out.workspaces[&wi].parent {
            if out.workspaces[&wi].continuous != out.workspaces[&parent].continuous {
                out.workspaces.get_mut(&wi).unwrap().parent = None;
            }
        }
    }
    for &wi in &out.order {
        let mut root = wi;
        while let Some(parent) = out.workspaces[&root].parent {
            root = parent;
        }
        let section = out.workspaces[&root]
            .continuous
            .as_ref()
            .and_then(|id| box_sections.get(id))
            .cloned()
            .unwrap_or_else(|| out.workspaces[&root].section.clone());
        out.workspaces.get_mut(&wi).unwrap().section = section.clone();
        out.anchors.get_mut(&workspaces[wi].id).unwrap().section = section;
    }
    out
}

impl App {
    pub(super) fn saved_display_anchor_choice(&self, wi: usize) -> Option<String> {
        self.workspace_display_anchors
            .borrow()
            .get(&self.workspaces[wi].id)
            .filter(|a| a.explicit)
            .map(|a| {
                a.session.as_ref().map_or_else(String::new, |uid| {
                    serde_json::to_string(&(a.host.as_str(), uid)).unwrap()
                })
            })
    }

    pub(super) fn set_display_anchor_choice(&mut self, workspace: &str, choice: Option<&str>) {
        let Some(wi) = self.workspaces.iter().position(|w| w.id == workspace) else {
            return;
        };
        self.workspace_display_anchors.get_mut().remove(workspace);
        if let Some(choice) = choice {
            let (host, session) = if choice.is_empty() {
                (self.workspaces[wi].host_id.as_str().to_owned(), None)
            } else if let Ok((host, uid)) = serde_json::from_str::<(String, String)>(choice) {
                (host, Some(uid))
            } else {
                return;
            };
            self.workspace_display_anchors.get_mut().insert(
                workspace.into(),
                Anchor {
                    host,
                    session,
                    explicit: true,
                    ..Default::default()
                },
            );
        }
        let plan = self.sidebar_plan();
        self.workspace_display_anchors.replace(plan.anchors.clone());
    }

    pub(super) fn emit_sidebar_plan(&self, plan: &SidebarPlan, folds: bool) -> tree::TaskTree {
        use tree::{Node, TaskTree, TreeRow};
        let mut out = TaskTree {
            org: self.org_index(),
            unresolved_anchors: plan.unresolved.clone(),
            ..Default::default()
        };
        if let Some(snap) = self.org_live() {
            let attribution = self.org_placement(snap);
            out.org_marks = self.org_member_marks(snap, &attribution);
            for (member, rows) in attribution.members {
                for row in rows {
                    out.session_members.insert(row, member.clone());
                }
            }
        }
        let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
        for &wi in &plan.order {
            let place = &plan.workspaces[&wi];
            out.roots.insert(wi, self.workspace_tasks(wi));
            if let Some(parent) = place.parent {
                children.entry(parent).or_default().push(wi);
                out.parents
                    .insert(Node::Workspace(wi), Node::Workspace(parent));
            }
            let mut root = wi;
            while let Some(parent) = plan.workspaces[&root].parent {
                root = parent;
            }
            out.block_root.insert(wi, root);
            if let Some(section) = &place.section {
                out.section_of.insert(wi, section.clone());
                out.section_members
                    .entry(section.clone())
                    .or_default()
                    .push(wi);
                out.section_sessions
                    .entry(section.clone())
                    .or_default()
                    .extend((0..self.workspaces[wi].sessions.len()).map(|si| (wi, si)));
            }
        }
        let mut emitter = WorkspaceEmitter {
            app: self,
            plan,
            out: &mut out,
            children,
            folds,
        };
        for section in self
            .sections
            .iter()
            .map(|s| Some(s.id.as_str()))
            .chain(std::iter::once(None))
        {
            if let Some(sid) = section {
                emitter
                    .out
                    .items
                    .push(VisualItem::SectionHeader(sid.into()));
            }
            if !folds || section.is_none_or(|sid| self.section_by_id(sid).is_none_or(|s| !s.folded))
            {
                let mut groups: Vec<(Option<String>, Option<String>, Vec<usize>)> = Vec::new();
                for &wi in &plan.order {
                    let p = &plan.workspaces[&wi];
                    if p.parent.is_some() || p.section.as_deref() != section {
                        continue;
                    }
                    let team = p.continuous.clone().or_else(|| p.team.clone());
                    if let Some((_, _, roots)) = groups.iter_mut().find(|(t, boxed, _)| {
                        team.is_some() && *t == team && *boxed == p.continuous
                    }) {
                        roots.push(wi);
                    } else {
                        groups.push((team, p.continuous.clone(), vec![wi]));
                    }
                }
                let mut previous_group = false;
                for (team, boxed, roots) in groups {
                    if previous_group {
                        emitter.out.items.push(VisualItem::Separator);
                    }
                    previous_group = true;
                    let mut cells = Vec::new();
                    if let Some(id) = boxed.as_ref() {
                        let header = VisualItem::ContinuousTeamHeader(id.clone());
                        emitter
                            .out
                            .row_sections
                            .insert(header.clone(), section.unwrap_or("").into());
                        emitter.out.items.push(header);
                    } else if let Some(id) = team {
                        let key = format!(
                            "sidebar:team:{}",
                            serde_json::to_string(&(id.as_str(), section)).unwrap()
                        );
                        let node = Node::Group(key.clone());
                        let header = VisualItem::OrgHeader {
                            key: key.clone(),
                            depth: 0,
                        };
                        let label = self
                            .org_live()
                            .and_then(|s| s.team(&id))
                            .map_or(id.clone(), |t| t.name.clone());
                        emitter.out.org_labels.insert(key.clone(), label);
                        emitter
                            .out
                            .row_sections
                            .insert(header.clone(), section.unwrap_or("").into());
                        emitter.out.rows.insert(
                            header.clone(),
                            TreeRow {
                                cells: Vec::new(),
                                node: Some(node.clone()),
                            },
                        );
                        emitter.out.items.push(header);
                        if folds && self.folded_org.contains(&key) {
                            continue;
                        }
                        cells.push(node);
                    }
                    let start = emitter.out.items.len();
                    for (index, wi) in roots.into_iter().enumerate() {
                        if index > 0 && boxed.is_none() {
                            emitter.out.items.push(VisualItem::Separator);
                        }
                        emitter.workspace(wi, cells.clone());
                    }
                    if boxed.is_some() {
                        if let Some(last) = emitter
                            .out
                            .items
                            .get(start..)
                            .and_then(|rows| rows.last())
                            .cloned()
                        {
                            emitter.out.boxed_last.insert(last);
                        }
                    }
                }
            }
            if section.is_some() {
                emitter.out.items.push(VisualItem::SectionEnd);
            }
        }
        out
    }

    pub(super) fn sidebar_plan(&self) -> std::rc::Rc<SidebarPlan> {
        let key = self.sidebar_plan_cache_key();
        if let Some((cached_key, plan)) = self.sidebar_plan_cache.borrow().as_ref() {
            if *cached_key == key { return std::rc::Rc::clone(plan); }
        }
        let order = self
            .workspaces
            .iter()
            .enumerate()
            .filter(|(wi, ws)| !ws.is_closed && !self.is_past_workspace(*wi))
            .map(|(wi, _)| wi)
            .collect();
        let plan = std::rc::Rc::new(plan_sidebar(
            &self.workspaces,
            order,
            self.org_live(),
            &self.sections,
            &self.workspace_sections,
            &self.member_sections,
            &self.workspace_display_anchors.borrow(),
        ));
        *self.sidebar_plan_cache.borrow_mut() = Some((key, std::rc::Rc::clone(&plan)));
        plan
    }

    pub(super) fn display_anchor_choices(&self, wi: usize) -> Vec<(String, String)> {
        let mut choices = vec![(String::new(), "Top level".into())];
        choices.extend(
            self.workspaces[wi]
                .sessions
                .iter()
                .filter(|s| tree::is_agent_engine(&s.session_type))
                .map(|s| (session_key(s), s.label.clone())),
        );
        choices
    }
}

struct WorkspaceEmitter<'a> {
    app: &'a App,
    plan: &'a SidebarPlan,
    out: &'a mut tree::TaskTree,
    children: HashMap<usize, Vec<usize>>,
    folds: bool,
}

impl WorkspaceEmitter<'_> {
    fn push(&mut self, row: VisualItem, wi: usize, cells: &[tree::Node]) {
        let p = &self.plan.workspaces[&wi];
        self.out
            .row_sections
            .insert(row.clone(), p.section.as_deref().unwrap_or("").into());
        self.out.rows.insert(
            row.clone(),
            tree::TreeRow {
                cells: cells.to_vec(),
                node: Some(tree::Node::Workspace(wi)),
            },
        );
        if p.continuous.is_some() {
            self.out.boxed_rows.insert(row.clone());
        }
        self.out.items.push(row);
    }

    fn workspace(&mut self, wi: usize, cells: Vec<tree::Node>) {
        use tree::Node;
        let ws = &self.app.workspaces[wi];
        let node = Node::Workspace(wi);
        if let Some(parent) = cells.last() {
            self.out.parents.insert(node.clone(), parent.clone());
        }
        self.push(VisualItem::WorkspaceHeader(wi), wi, &cells);
        let boxed = self.plan.workspaces[&wi].continuous.is_some();
        let session_row = |si| {
            if boxed {
                VisualItem::ContinuousTeamSession(wi, si)
            } else {
                VisualItem::Session(wi, si)
            }
        };
        let mut groups: std::collections::BTreeMap<&str, Vec<usize>> =
            std::collections::BTreeMap::new();
        for running in [true, false] {
            for (si, ts) in ws.sessions.iter().enumerate() {
                if ts.workflow_run_id.is_none() && (ts.status == SessionStatus::Running) == running
                {
                    self.push(session_row(si), wi, &cells);
                }
            }
        }
        for (si, ts) in ws.sessions.iter().enumerate() {
            if let Some(id) = ts.workflow_run_id.as_deref() {
                groups.entry(id).or_default().push(si);
            }
        }
        for (id, mut rows) in groups {
            if let Some(run) = self.app.workflow_runs.iter().find(|r| r.run_id == id) {
                self.push(
                    VisualItem::WorkflowHeader {
                        ws_idx: wi,
                        run_id: id.into(),
                    },
                    wi,
                    &cells,
                );
                if let Some(wf) = self.app.workflows.get(&run.workflow_name) {
                    rows.sort_by_key(|&si| {
                        wf.role_order
                            .iter()
                            .position(|r| {
                                Some(r.as_str()) == ws.sessions[si].workflow_role.as_deref()
                            })
                            .unwrap_or(usize::MAX)
                    });
                }
            }
            for si in rows {
                self.push(session_row(si), wi, &cells);
            }
        }
        let children = self.children.get(&wi).cloned().unwrap_or_default();
        if children.is_empty() {
            return;
        }
        self.out.foldable.insert(wi);
        if self.folds && self.app.tree_folded(&node) {
            let mut hidden = Vec::new();
            let mut stack = children;
            while let Some(child) = stack.pop() {
                hidden.extend(self.app.workspaces[child].sessions.iter());
                stack.extend(self.children.get(&child).into_iter().flatten().copied());
            }
            self.out
                .folded
                .insert(node, self.app.rollup(hidden.into_iter()));
            return;
        }
        let mut inner = cells;
        inner.push(node);
        for child in children {
            self.workspace(child, inner.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::org_model::fixtures::{member, owner, snapshot, team};
    use super::super::sections::layout_tests::{bare_ws, sidebar_buffer, task, test_app};
    use super::*;
    use cm_daemon::host_id::HostId;
    use serde_json::json;

    fn session(app: &mut App, wi: usize, uid: &str, engine: &str, spawner: Option<&str>) {
        let pty =
            crate::session::Session::new("/bin/true", &[], 80, 24, None, HashMap::new(), None)
                .unwrap();
        let mut ts =
            super::super::model::make_simple_session_with_uid(uid.into(), uid, engine, pty, None);
        ts.host_id = HostId::new("h1");
        ts.managed_by_uid = spawner.map(String::from);
        ts.session.exited = false;
        app.workspaces[wi].sessions.push(ts);
    }

    fn app(names: &[&str]) -> App {
        let mut app = test_app();
        app.sidebar_view = SidebarView::Task;
        app.workspaces = names
            .iter()
            .map(|id| {
                let mut ws = bare_ws(id);
                ws.host_id = HostId::new("h1");
                ws
            })
            .collect();
        app.sections = ["SEJD", "other"]
            .iter()
            .map(|id| SidebarSection {
                id: id.to_string(),
                name: id.to_string(),
                ..Default::default()
            })
            .collect();
        app
    }

    fn accept(app: &mut App, members: Vec<serde_json::Value>, teams: Vec<serde_json::Value>) {
        let mut value = snapshot(1, std::iter::once(owner()).chain(members).collect(), teams);
        value["host_daemons"] = json!({"h1":"d1", "h2":"d2"});
        app.org.accept(value);
    }

    fn fill() -> App {
        let mut a = app(&["Execution-Pipeline", "RL-Lead", "Fill model refit"]);
        session(&mut a, 0, "ep", "codex", None);
        session(&mut a, 1, "RL-Lead", "codex", Some("ep"));
        session(&mut a, 2, "Fill-Model", "claude-code", Some("RL-Lead"));
        session(&mut a, 2, "bash", "bash", None);
        let mut ep = member(
            "ep-member",
            "EP",
            Some("mem-owner"),
            Some("pipeline"),
            Some("ep"),
        );
        ep["assistants"] = json!([
            {"daemon_id":"d1","session_uid":"RL-Lead","acting_as":"assistant"},
            {"daemon_id":"d1","session_uid":"Fill-Model","acting_as":"assistant"}]);
        accept(
            &mut a,
            vec![ep],
            vec![team(
                "pipeline",
                "Execution Pipeline",
                None,
                Some("ep-member"),
                &[],
            )],
        );
        a.member_sections.insert("ep-member".into(), "SEJD".into());
        a
    }

    #[test]
    fn plan_cache_ignores_activity_and_folds_but_tracks_placement() {
        let mut a = fill();
        let first = a.sidebar_plan();
        a.folded_workspaces.insert(a.workspaces[0].id.clone());
        a.apply_agent_state(&HostId::new("h1"), "ep", &json!({"state":"working"}));
        assert!(std::rc::Rc::ptr_eq(&first, &a.sidebar_plan()));
        a.workspaces[1].sessions[0].managed_by_uid = None;
        assert!(!std::rc::Rc::ptr_eq(&first, &a.sidebar_plan()));
    }

    #[test]
    fn folded_parent_hides_nested_workspace_and_search_opens_the_path() {
        let mut a = fill();
        let child = VisualItem::Session(2, 0);
        assert!(a.visual_items().contains(&child));
        a.folded_workspaces.insert("RL-Lead".into());
        assert!(!a.visual_items().contains(&child));
        a.sidebar_filter = Some("Fill-Model".into());
        assert!(a.visual_items().contains(&child), "search bypasses the parent fold");
    }

    #[test]
    fn clearing_filter_keeps_nested_session_visible_and_focused() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        for key in [KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT), KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)] {
            let mut a = fill();
            a.workspaces.push(bare_ws("unrelated"));
            a.folded_workspaces.insert("unrelated".into());
            a.folded_workspaces.insert("RL-Lead".into());
            a.sections[0].folded = true;
            a.sidebar_filter = Some("Fill-Model".into());
            a.cursor = Cursor::Session(2, 0);
            let _ = sidebar_buffer(&mut a, 20); // record the same cursor as the last draw
            let uid = a.cursor_session_uid();
            assert!(a.handle_event(&Event::Key(key)));
            assert_eq!(a.cursor_session_uid(), uid);
            assert!(a.visual_items().contains(&VisualItem::Session(2, 0)));
            assert!(!a.folded_workspaces.contains("RL-Lead"));
            assert!(!a.sections[0].folded);
            assert!(a.folded_workspaces.contains("unrelated"));
            let _ = sidebar_buffer(&mut a, 20);
            assert_eq!(a.cursor_session_uid(), uid, "drawing keeps the terminal's session");
        }
    }

    #[test]
    fn clearing_filter_reveals_selected_team_header_inside_folded_section() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        for key in [KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT), KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)] {
            let mut a = fill();
            a.sections[0].folded = true;
            a.sidebar_filter = Some("Execution Pipeline".into());
            let header = a.visual_items().into_iter().find(|r| matches!(r, VisualItem::OrgHeader { key, .. } if key.starts_with("sidebar:team:"))).unwrap();
            let VisualItem::OrgHeader { key: id, .. } = &header else { unreachable!() };
            a.cursor = Cursor::Org(id.clone());
            let _ = sidebar_buffer(&mut a, 20);
            assert!(a.handle_event(&Event::Key(key)));
            assert_eq!(a.cursor, Cursor::Org(id.clone()));
            assert!(a.visual_items().contains(&header));
            assert!(!a.sections[0].folded);
            a.clamp_cursor();
            let _ = sidebar_buffer(&mut a, 20);
            assert_eq!(a.cursor, Cursor::Org(id.clone()));
        }
    }

    #[test]
    fn clearing_filter_keeps_selected_section_and_its_fold() {
        let mut a = fill();
        a.sections[0].folded = true;
        a.sidebar_filter = Some("SEJD".into());
        a.cursor = Cursor::Section("SEJD".into());
        a.clear_sidebar_filter();
        assert_eq!(a.cursor, Cursor::Section("SEJD".into()));
        assert!(a.visual_items().contains(&VisualItem::SectionHeader("SEJD".into())));
        assert!(a.sections[0].folded);
    }

    #[test]
    fn filter_results_follow_query_edits_and_manifest_session_renames() {
        use super::super::input::SubmitAction;
        let mut a = shared();
        a.workspaces[0].sessions[0].label = "alpha-parser".into();
        a.workspaces[0].sessions[1].label = "alpha-writer".into();
        let edit = |a: &mut App, query: &str| a.apply_submit_action(SubmitAction::SetSidebarFilter { query: query.into() });
        edit(&mut a, "alpha");
        assert!(a.visual_items().contains(&VisualItem::Session(0, 0)));
        assert!(a.visual_items().contains(&VisualItem::Session(0, 1)));
        edit(&mut a, "alpha-parser");
        assert!(a.visual_items().contains(&VisualItem::Session(0, 0)));
        assert!(!a.visual_items().contains(&VisualItem::Session(0, 1)));
        edit(&mut a, "alpha");
        assert!(a.visual_items().contains(&VisualItem::Session(0, 1)), "widening restores matches");
        edit(&mut a, "needle");
        assert!(!a.visual_items().contains(&VisualItem::Session(0, 0)));
        for (revision, label, expected) in [(1, "needle-worker", true), (2, "renamed-worker", false), (3, "needle-again", true)] {
            a.apply_manifest_diff_from_host(HostId::new("h1"), cm_daemon::manifest::ManifestDiff::Updated {
                uid: "a".into(), entry: json!({"name_revision": revision, "label": label}),
            });
            assert_eq!(a.visual_items().contains(&VisualItem::Session(0, 0)), expected, "revision {revision}");
        }
    }

    #[test]
    fn active_filter_refreshes_shell_attribution_after_display_anchor_changes() {
        let mut a = shared();
        let choice_a = session_key(&a.workspaces[0].sessions[0]);
        a.set_display_anchor_choice("shared", Some(&choice_a));
        a.org.filter_items.insert("board".into(), vec![json!({"title":"unique-ticket", "holders":[{"member_id":"a"}]})]);
        a.sidebar_filter = Some("unique-ticket".into());
        assert!(a.visual_items().contains(&VisualItem::Session(0, 2)), "shell follows member a");
        let choice_b = session_key(&a.workspaces[0].sessions[1]);
        a.set_display_anchor_choice("shared", Some(&choice_b));
        assert!(!a.visual_items().contains(&VisualItem::Session(0, 2)), "shell no longer matches a's item");
        a.set_display_anchor_choice("shared", Some(&choice_a));
        assert!(a.visual_items().contains(&VisualItem::Session(0, 2)), "switching back refreshes attribution again");
    }

    #[test]
    fn indexed_org_attribution_preserves_reports_and_ambiguity() {
        let mut a = app(&["a", "b", "c"]);
        for (wi, uid) in ["a", "b", "c"].iter().enumerate() {
            session(&mut a, wi, uid, "codex", None);
        }
        let people = || vec![
            member("m1", "One", Some("mem-owner"), None, Some("a")),
            member("m2", "Two", Some("m1"), None, Some("b")),
            member("m3", "Three", Some("m2"), None, Some("c")),
        ];
        accept(&mut a, people(), vec![]);
        let tree = a.task_tree();
        assert_eq!(tree.session_members.get(&(1, 0)).map(String::as_str), Some("m2"));
        assert!(tree.org_marks.contains_key(&(0, 0)));
        assert!(tree.org_marks.contains_key(&(1, 0)));
        assert!(!tree.org_marks.contains_key(&(2, 0)));
        let mut ambiguous = people();
        ambiguous[2]["assistants"] = json!([{"daemon_id":"d1", "session_uid":"b"}]);
        accept(&mut a, ambiguous, vec![]);
        let tree = a.task_tree();
        assert!(!tree.session_members.contains_key(&(1, 0)));
        assert!(tree.org_marks.contains_key(&(0, 0)), "a live grandchild still confers a mark");
        assert!(!tree.org_marks.contains_key(&(1, 0)), "an ambiguous main cannot carry a mark");
    }

    #[test]
    fn folded_workspace_team_header_matches_a_members_held_item() {
        let mut a = fill();
        a.org.filter_items.insert("swarm".into(), vec![json!({"n":7,"title":"Parser", "holders":[{"pid":"agent:d1:ep", "daemon_id":"d1", "session_uid":"ep"}]})]);
        a.sidebar_filter = Some("Parser".into());
        a.sidebar_filter_dim = true;
        let header = a.visual_items().into_iter().find(|row| matches!(row, VisualItem::OrgHeader { key, .. } if key.starts_with("sidebar:team:"))).expect("workspace team header");
        let VisualItem::OrgHeader { key, .. } = &header else { unreachable!() };
        a.folded_org.insert(key.clone());
        assert!(a.visual_item_matches(&header, "parser"));
        assert!(a.visual_items().contains(&header), "folded header remains visible");
        let buffer = sidebar_buffer(&mut a, 20);
        let y = (0..buffer.area.height).find(|&y| (0..buffer.area.width).map(|x| buffer[(x,y)].symbol()).collect::<String>().contains("Execution Pipeline")).unwrap();
        let x = (0..buffer.area.width).find(|&x| buffer[(x,y)].symbol() == "E").unwrap();
        assert_ne!(buffer[(x,y)].fg, theme::DIM);
    }

    fn neural() -> App {
        let mut a = app(&[
            "Neural-Exchange-Perf",
            "execution-policy",
            "Latent-Arb",
            "Trade-Review",
            "RM-ES2",
            "RL-Lead",
        ]);
        session(&mut a, 0, "neural-bash", "bash", None);
        a.workspaces[0].sessions[0].task_id = Some("neural-task".into());
        a.tasks
            .push(task("neural-task", "Neural-Exchange-Perf", None));
        a.planning
            .update_from_api(vec![serde_json::from_value(json!({
            "id":"neural-task", "slug":"neural-task", "created_at":"2026-12-04T00:00:00Z",
            "repo_url":"", "repo_branch":"main", "status":"running", "project":"p",
            "initiative_id":"legacy-pipeline",
            "initiative":{"id":"legacy-pipeline", "name":"Execution Pipeline", "kind":"division",
                "coordinator_task_id":"unopened-division-lead"}
        })).unwrap()]);
        assert_eq!(
            a.planning.divisions_by_task()["neural-task"].name,
            "Execution Pipeline"
        );
        let mut members = Vec::new();
        for (wi, uid) in ["policy", "arb", "review", "rm", "rl"].iter().enumerate() {
            session(&mut a, wi + 1, uid, "codex", None);
            members.push(member(
                uid,
                uid,
                Some("mem-owner"),
                Some("pipeline"),
                Some(uid),
            ));
        }
        accept(
            &mut a,
            members,
            vec![team(
                "pipeline",
                "Execution Pipeline",
                None,
                Some("policy"),
                &[],
            )],
        );
        for ws in &a.workspaces {
            a.workspace_sections.insert(ws.id.clone(), "SEJD".into());
        }
        a
    }

    fn main_and_assistant() -> App {
        let mut a = fill();
        let mut rows = std::mem::take(&mut a.workspaces[1].sessions);
        rows.append(&mut a.workspaces[2].sessions);
        a.workspaces[0].sessions.extend(rows);
        a.workspaces.truncate(1);
        a
    }
    fn chain() -> App {
        let mut a = fill();
        a.workspaces.push({
            let mut w = bare_ws("leaf");
            w.host_id = HostId::new("h1");
            w
        });
        session(&mut a, 3, "leaf", "codex", Some("Fill-Model"));
        a
    }
    fn shared() -> App {
        let mut a = app(&["shared"]);
        session(&mut a, 0, "a", "codex", None);
        session(&mut a, 0, "b", "codex", None);
        session(&mut a, 0, "bash", "bash", None);
        accept(
            &mut a,
            vec![
                member("a", "A", Some("mem-owner"), None, Some("a")),
                member("b", "B", Some("mem-owner"), None, Some("b")),
            ],
            vec![],
        );
        a
    }
    fn cross_host() -> App {
        let mut a = app(&["one", "two"]);
        session(&mut a, 0, "same", "codex", None);
        session(&mut a, 1, "same", "codex", Some("same"));
        a.workspaces[1].host_id = HostId::new("h2");
        a.workspaces[1].sessions[0].host_id = HostId::new("h2");
        // A common repository is not a workspace identity or parent edge.
        for ws in &mut a.workspaces {
            ws.main_repo_path = Some("/repo".into());
        }
        let mut b = member("b", "B", Some("mem-owner"), None, Some("same"));
        b["main"]["daemon_id"] = json!("d2");
        accept(
            &mut a,
            vec![member("a", "A", Some("mem-owner"), None, Some("same")), b],
            vec![],
        );
        a
    }
    fn override_section() -> App {
        let mut a = fill();
        a.workspace_sections
            .insert("RL-Lead".into(), "other".into());
        a.workspace_sections
            .insert("Fill model refit".into(), String::new());
        a
    }
    fn continuous() -> App {
        let mut a = fill();
        a.org.snapshot.as_mut().unwrap().teams[0].continuous =
            Some(serde_json::from_value(json!({"lead_member_id":"ep-member"})).unwrap());
        a.workspace_sections
            .insert("Fill model refit".into(), "other".into());
        a
    }
    fn empty_saved() -> App {
        let mut a = fill();
        a.workspace_display_anchors
            .replace(a.sidebar_plan().anchors.clone());
        a.workspaces[1].sessions.clear();
        a.workspaces[2].sessions.remove(0); // Shell retains its workspace's saved placement.
        a.org.error = "offline".into();
        a
    }
    fn watch_and_workflow() -> App {
        let mut a = fill();
        session(&mut a, 2, "watch", "backtest", None);
        // A missing run must still render these sessions once in their workspace.
        a.workspaces[2].sessions[0].workflow_run_id = Some("finished-run".into());
        a.workspaces[2].sessions[0].workflow_role = Some("worker".into());
        a
    }
    fn renamed_wrapper() -> App {
        let mut a = fill();
        a.workspaces[2].name = "agent: renamed investigation".into();
        a.workspaces[2].sessions[0].continuous_task_id = Some("old-scheduler-record".into());
        a
    }
    fn contradictory_tasks() -> App {
        let mut a = fill();
        a.tasks = vec![
            task("ep-task", "Execution-Pipeline", Some("fill-task")),
            task("fill-task", "Fill model refit", None),
        ];
        a.tasks[1].metadata = Some(json!({"filer":{"task_id":"ep-task"}}));
        a
    }

    #[test]
    fn real_sidebar_shapes_use_one_workspace_graph() {
        type Case = (&'static str, fn() -> App, Vec<Option<usize>>);
        let cases: Vec<Case> = vec![
            (
                "A screenshot qc608efi: Neural is a peer",
                neural,
                vec![None; 6],
            ),
            (
                "B screenshot h1jhtnht: Fill and bash under RL",
                fill,
                vec![None, Some(0), Some(1)],
            ),
            (
                "C main, assistant and shell share one checkout",
                main_and_assistant,
                vec![None],
            ),
            (
                "D three-level spawner chain",
                chain,
                vec![None, Some(0), Some(1), Some(2)],
            ),
            (
                "E unrelated members in a shared checkout",
                shared,
                vec![None],
            ),
            (
                "F duplicate UID on separate hosts and common repo",
                cross_host,
                vec![None, None],
            ),
            (
                "G nested overrides are saved without reparenting",
                override_section,
                vec![None, Some(0), Some(1)],
            ),
            (
                "H continuous team is one box",
                continuous,
                vec![None, Some(0), Some(1)],
            ),
            (
                "I empty/shell-only with saved anchor and offline org",
                empty_saved,
                vec![None, Some(0), Some(1)],
            ),
            (
                "J watch and missing workflow",
                watch_and_workflow,
                vec![None, Some(0), Some(1)],
            ),
            (
                "K renamed adoption marker and legacy continuous stamp",
                renamed_wrapper,
                vec![None, Some(0), Some(1)],
            ),
            (
                "L contradictory task/filer edges",
                contradictory_tasks,
                vec![None, Some(0), Some(1)],
            ),
        ];
        for (name, make, parents) in cases {
            let a = make();
            let plan = a.sidebar_plan();
            assert_eq!(
                plan.order
                    .iter()
                    .map(|wi| plan.workspaces[wi].parent)
                    .collect::<Vec<_>>(),
                parents,
                "{name}"
            );
            let tree = a.task_tree();
            for &wi in &plan.order {
                assert_eq!(
                    tree.items
                        .iter()
                        .filter(|row| **row == VisualItem::WorkspaceHeader(wi))
                        .count(),
                    1,
                    "{name}: header {wi}"
                );
                for si in 0..a.workspaces[wi].sessions.len() {
                    let row = if plan.workspaces[&wi].continuous.is_some() {
                        VisualItem::ContinuousTeamSession(wi, si)
                    } else {
                        VisualItem::Session(wi, si)
                    };
                    assert_eq!(
                        tree.items.iter().filter(|r| **r == row).count(),
                        1,
                        "{name}: session {wi}/{si}"
                    );
                    assert_eq!(
                        tree.rows[&row].node,
                        Some(tree::Node::Workspace(wi)),
                        "{name}"
                    );
                }
            }
            assert!(
                !tree
                    .items
                    .iter()
                    .any(|row| matches!(row, VisualItem::DivisionHeader(_))),
                "{name}: no competing division pass"
            );
            if name.starts_with('A') {
                assert_eq!(
                    tree.org_labels
                        .values()
                        .filter(|v| *v == "Execution Pipeline")
                        .count(),
                    1
                );
            }
            if name.starts_with('E') {
                assert_eq!(plan.unresolved, HashSet::from([0]));
            }
            if name.starts_with('G') {
                assert_eq!(plan.workspaces[&2].section.as_deref(), Some("SEJD"));
                assert_eq!(a.workspace_sections["RL-Lead"], "other");
            }
            if name.starts_with('H') {
                assert!(plan
                    .workspaces
                    .values()
                    .all(|w| w.continuous.as_deref() == Some("pipeline")));
                assert_eq!(
                    tree.items
                        .iter()
                        .filter(|r| matches!(r, VisualItem::ContinuousTeamHeader(_)))
                        .count(),
                    1
                );
            }
        }
    }

    #[test]
    fn screenshot_buffers_and_folds_keep_peers_and_shells_together() {
        let mut a = neural();
        a.cursor = Cursor::Workspace(0);
        let tree = a.task_tree();
        for wi in 1..a.workspaces.len() {
            assert!(!tree.within(&tree::Node::Workspace(wi), &tree::Node::Workspace(0)));
        }
        let buffer = sidebar_buffer(&mut a, 40);
        let lines: Vec<String> = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect();
        let column = |text: &str| {
            lines
                .iter()
                .find_map(|l| l.find(text).map(|at| l[..at].chars().count()))
                .unwrap()
        };
        assert_eq!(column("Neural-Exchange-Perf"), column("Latent-Arb"));
        let mut a = fill();
        let tree = a.task_tree();
        let at = tree
            .items
            .iter()
            .position(|r| *r == VisualItem::Session(2, 0))
            .unwrap();
        assert_eq!(tree.items[at + 1], VisualItem::Session(2, 1));
        assert_eq!(
            tree.rows[&VisualItem::Session(2, 0)].cells,
            tree.rows[&VisualItem::Session(2, 1)].cells
        );
        a.folded_workspaces.insert("RL-Lead".into());
        let folded = a.task_tree();
        assert!(!folded.items.contains(&VisualItem::Session(2, 1)));
        assert_eq!(folded.folded[&tree::Node::Workspace(1)].0, 2);
        a.cursor = Cursor::Session(2, 1);
        assert!(a.reveal_cursor());
        assert!(a.task_tree().items.contains(&VisualItem::Session(2, 1)));
    }

    #[test]
    fn shared_workspace_choice_is_explicit_and_persists_without_changing_attribution() {
        let mut a = shared();
        let _home = crate::test_support::home_lock();
        a.sessions_restored = true;
        let choices = a.display_anchor_choices(0);
        let choose_b = choices
            .iter()
            .find(|(_, label)| label == "b")
            .unwrap()
            .0
            .clone();
        a.set_display_anchor_choice("shared", Some(&choose_b));
        assert_eq!(
            a.sidebar_plan().anchors["shared"].member.as_deref(),
            Some("b")
        );
        assert!(a.sidebar_plan().unresolved.is_empty());
        assert!(a.try_save_session_manifest());
        a.flush_session_manifest().unwrap();
        let saved = App::load_manifest();
        assert!(saved.workspace_display_anchors["shared"].explicit);
        assert_eq!(
            saved.workspace_display_anchors["shared"].session.as_deref(),
            Some("b")
        );
        assert_eq!(
            a.org_live()
                .unwrap()
                .member_by_session("d1", "a")
                .unwrap()
                .id,
            "a"
        );
        a.set_display_anchor_choice("shared", Some(""));
        assert_eq!(a.sidebar_plan().anchors["shared"].member, None);
        a.set_display_anchor_choice("shared", None);
        assert_eq!(a.sidebar_plan().unresolved, HashSet::from([0]));
    }

    #[test]
    fn cached_anchors_survive_agent_exit_and_legacy_manifest_loads_without_them() {
        let mut a = fill();
        let _home = crate::test_support::home_lock();
        a.sessions_restored = true;
        assert!(a.try_save_session_manifest());
        a.flush_session_manifest().unwrap();
        a.workspaces[2].sessions.remove(0);
        assert_eq!(a.sidebar_plan().workspaces[&2].parent, Some(1));
        let old: cm_daemon::manifest::Manifest =
            serde_json::from_value(json!({"workspaces":{}})).unwrap();
        assert!(old.workspace_display_anchors.is_empty());
    }

    #[test]
    fn cycles_break_by_stable_workspace_id_and_reordering_does_not_change_ownership() {
        let mut a = app(&["a", "b"]);
        session(&mut a, 0, "one", "codex", Some("two"));
        session(&mut a, 1, "two", "codex", Some("one"));
        let graph = |a: &App| {
            let p = a.sidebar_plan();
            p.order
                .iter()
                .map(|&wi| {
                    (
                        a.workspaces[wi].id.clone(),
                        p.workspaces[&wi].parent.map(|p| a.workspaces[p].id.clone()),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        assert_eq!(
            graph(&a),
            std::collections::BTreeMap::from([("a".into(), None), ("b".into(), Some("a".into()))])
        );
        a.workspaces.swap(0, 1);
        assert_eq!(
            graph(&a),
            std::collections::BTreeMap::from([("a".into(), None), ("b".into(), Some("a".into()))])
        );
    }

    #[test]
    fn anchor_picker_saves_the_captured_workspace_after_reorder() {
        use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
        let mut a = shared();
        let _home = crate::test_support::home_lock();
        a.sessions_restored = true;
        a.cursor = Cursor::Workspace(0);
        a.open_session_settings();
        let InputMode::WorkspaceSettings { active_field, .. } = &mut a.input_mode else {
            panic!("workspace form");
        };
        *active_field = 8;
        for _ in 0..3 {
            // Auto -> top level -> agent a -> agent b.
            a.handle_input_event(&Event::Key(KeyEvent::new(
                KeyCode::Right,
                KeyModifiers::NONE,
            )));
        }
        a.workspaces.insert(0, bare_ws("unrelated"));
        a.handle_input_event(&Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        assert_eq!(
            a.sidebar_plan().anchors["shared"].session.as_deref(),
            Some("b")
        );
        assert!(
            !a.workspace_display_anchors
                .borrow()
                .get("unrelated")
                .unwrap()
                .explicit
        );
        a.flush_session_manifest().unwrap();
        assert_eq!(
            App::load_manifest().workspace_display_anchors["shared"]
                .session
                .as_deref(),
            Some("b")
        );
    }

    #[test]
    fn member_and_spawn_folds_migrate_once_without_changing_sections() {
        let mut a = override_section();
        let _home = crate::test_support::home_lock();
        a.sessions_restored = true;
        a.folded_org.insert(tree::member_fold_key("ep-member"));
        a.folded_org.insert(tree::spawn_fold_key("h1", "RL-Lead"));
        let choices = a.workspace_sections.clone();
        a.member_section_migration_tick();
        assert!(a.folded_workspaces.contains("Execution-Pipeline"));
        assert!(a.folded_workspaces.contains("RL-Lead"));
        assert!(a.folded_org.is_empty());
        assert_eq!(a.workspace_sections, choices);
        a.folded_workspaces.remove("Execution-Pipeline");
        a.member_section_migration_tick();
        assert!(!a.folded_workspaces.contains("Execution-Pipeline"));
    }

    #[test]
    fn workflow_groups_stay_inside_the_workspace_and_invalidate_the_cache() {
        use std::collections::BTreeMap;
        let mut a = fill();
        session(&mut a, 2, "reviewer", "codex", Some("Fill-Model"));
        for (si, role) in [(0, "worker"), (2, "reviewer")] {
            a.workspaces[2].sessions[si].workflow_run_id = Some("wf".into());
            a.workspaces[2].sessions[si].workflow_role = Some(role.into());
        }
        a.workflow_runs.push(WorkflowRun::new(
            "wf".into(),
            "wf".into(),
            "Fill model refit".into(),
            BTreeMap::new(),
            "worker".into(),
            BTreeMap::new(),
            None,
            BTreeMap::new(),
            0,
        ));
        a.workflows.insert(
            "wf".into(),
            Workflow {
                name: "wf".into(),
                description: String::new(),
                roles: BTreeMap::new(),
                role_order: vec!["reviewer".into(), "worker".into()],
                transitions: vec![],
            },
        );
        let first = a.task_tree_shared();
        let group = first
            .items
            .iter()
            .position(|r| matches!(r, VisualItem::WorkflowHeader { run_id, .. } if run_id == "wf"))
            .unwrap();
        assert_eq!(
            &first.items[group + 1..group + 3],
            &[VisualItem::Session(2, 2), VisualItem::Session(2, 0)]
        );
        assert_eq!(
            first.rows[&first.items[group]].node,
            Some(tree::Node::Workspace(2))
        );
        a.workflows.get_mut("wf").unwrap().role_order.reverse();
        let next = a.task_tree_shared();
        assert!(!std::rc::Rc::ptr_eq(&first, &next));
        assert_eq!(
            &next.items[group + 1..group + 3],
            &[VisualItem::Session(2, 0), VisualItem::Session(2, 2)]
        );
        assert_eq!(a.sidebar_plan().workspaces[&2].parent, Some(1));
    }

    #[test]
    fn nested_continuous_teams_claim_whole_workspaces_once_and_shells_never_lead() {
        let mut a = app(&["lead", "report"]);
        session(&mut a, 0, "lead", "codex", None);
        session(&mut a, 1, "report", "codex", Some("lead"));
        session(&mut a, 1, "bash", "bash", None);
        let mut outer = team("outer", "Outer", None, Some("lead"), &[]);
        outer["continuous"] = json!({"lead_member_id":"lead"});
        let mut inner = team("inner", "Inner", None, Some("report"), &[]);
        inner["continuous"] = json!({"lead_member_id":"report"});
        accept(
            &mut a,
            vec![
                member(
                    "lead",
                    "Lead",
                    Some("mem-owner"),
                    Some("outer"),
                    Some("lead"),
                ),
                member(
                    "report",
                    "Report",
                    Some("lead"),
                    Some("inner"),
                    Some("report"),
                ),
            ],
            vec![inner, outer],
        );
        let p = a.sidebar_plan();
        assert!(p
            .workspaces
            .values()
            .all(|w| w.continuous.as_deref() == Some("outer")));
        let t = a.task_tree();
        assert_eq!(
            t.items
                .iter()
                .filter(|r| matches!(r, VisualItem::ContinuousTeamHeader(_)))
                .count(),
            1
        );
        assert_eq!(
            t.items
                .iter()
                .filter(|r| **r == VisualItem::ContinuousTeamSession(1, 1))
                .count(),
            1
        );
        assert!(!t.org_marks.contains_key(&(1, 1)));
    }

    #[test]
    fn an_assistant_sharing_its_mains_uid_on_another_host_still_follows_its_spawner() {
        let mut a = app(&["main", "remote-lead", "remote-worker"]);
        session(&mut a, 0, "same", "codex", None);
        session(&mut a, 1, "remote-lead", "codex", None);
        session(&mut a, 2, "same", "codex", Some("remote-lead"));
        for ws in &mut a.workspaces[1..] {
            ws.host_id = HostId::new("h2");
            ws.sessions[0].host_id = HostId::new("h2");
        }
        let mut m = member("m", "Member", Some("mem-owner"), None, Some("same"));
        m["assistants"] = json!([
            {"daemon_id":"d2","session_uid":"remote-lead","acting_as":"assistant"},
            {"daemon_id":"d2","session_uid":"same","acting_as":"assistant"}]);
        accept(&mut a, vec![m], vec![]);
        assert_eq!(a.sidebar_plan().workspaces[&2].parent, Some(1));
    }

    #[test]
    fn deleting_a_section_cannot_hide_cached_empty_or_shell_only_workspaces() {
        let mut a = empty_saved();
        a.org.snapshot = None;
        a.sections.clear();
        let plan = a.sidebar_plan();
        assert!(plan.workspaces.values().all(|w| w.section.is_none()));
        let tree = a.task_tree();
        for wi in 0..3 {
            assert!(tree.items.contains(&VisualItem::WorkspaceHeader(wi)));
        }
        assert!(tree.items.contains(&VisualItem::Session(2, 0)));
    }

    #[test]
    fn offline_continuous_reports_keep_one_box_when_the_leads_workspace_is_missing() {
        let mut a = app(&["lead", "one", "two"]);
        for (wi, uid) in ["lead", "one", "two"].iter().enumerate() {
            session(&mut a, wi, uid, "codex", None);
        }
        let mut ct = team("ct", "Continuous", None, Some("lead"), &[]);
        ct["continuous"] = json!({"lead_member_id":"lead"});
        accept(
            &mut a,
            vec![
                member("lead", "Lead", Some("mem-owner"), Some("ct"), Some("lead")),
                member("one", "One", Some("lead"), Some("ct"), Some("one")),
                member("two", "Two", Some("lead"), Some("ct"), Some("two")),
            ],
            vec![ct],
        );
        a.member_sections.insert("lead".into(), "SEJD".into());
        a.workspace_sections.insert("two".into(), "other".into());
        a.workspace_display_anchors
            .replace(a.sidebar_plan().anchors.clone());
        a.workspaces[0].is_closed = true;
        a.org.snapshot = None;
        let tree = a.task_tree();
        assert_eq!(tree.section_of[&1], "SEJD");
        assert_eq!(tree.section_of[&2], "SEJD");
        assert_eq!(
            tree.items
                .iter()
                .filter(|r| matches!(r, VisualItem::ContinuousTeamHeader(_)))
                .count(),
            1
        );
    }

    #[test]
    fn reassigned_and_orphaned_assistants_follow_the_current_main_after_revival() {
        let mut a = app(&["ep", "markets", "design", "odds", "alerts", "nested"]);
        session(&mut a, 0, "ep", "codex", None);
        session(&mut a, 1, "markets", "codex", Some("ep"));
        session(&mut a, 2, "design", "codex", Some("old-markets"));
        session(&mut a, 3, "odds", "codex", Some("ep"));
        session(&mut a, 4, "alerts", "codex", Some("ep"));
        session(&mut a, 5, "nested", "codex", Some("odds"));
        let mut markets = member("markets", "Markets", Some("mem-owner"), None, Some("markets"));
        markets["assistants"] = json!(["design", "odds", "alerts", "nested"].map(|uid|
            json!({"daemon_id":"d1","session_uid":uid,"acting_as":"assistant"})));
        accept(&mut a, vec![member("ep", "EP", Some("mem-owner"), None, Some("ep")), markets], vec![]);
        a.member_sections.insert("ep".into(), "SEJD".into());
        let plan = a.sidebar_plan();
        for wi in [2, 3, 4] {
            assert_eq!(plan.workspaces[&wi].parent, Some(1));
            assert!(!a.task_tree().section_of.contains_key(&wi));
        }
        assert_eq!(plan.workspaces[&5].parent, Some(3));
        a.set_display_anchor_choice("odds", Some(""));
        assert_eq!(a.sidebar_plan().workspaces[&3].parent, None);
    }

    #[test]
    fn an_org_reparent_of_a_main_wins_over_its_old_spawner_and_cached_parent() {
        let mut a = app(&["manager", "report"]);
        session(&mut a, 0, "manager", "codex", None);
        session(&mut a, 1, "report", "codex", Some("manager"));
        accept(
            &mut a,
            vec![
                member(
                    "manager",
                    "Manager",
                    Some("mem-owner"),
                    None,
                    Some("manager"),
                ),
                member("report", "Report", Some("manager"), None, Some("report")),
            ],
            vec![],
        );
        assert_eq!(a.sidebar_plan().workspaces[&1].parent, Some(0));
        a.workspace_display_anchors
            .replace(a.sidebar_plan().anchors.clone());
        a.org
            .snapshot
            .as_mut()
            .unwrap()
            .members
            .iter_mut()
            .find(|m| m.id == "report")
            .unwrap()
            .manager_member_id = Some("mem-owner".into());
        assert_eq!(a.sidebar_plan().workspaces[&1].parent, None);
    }

    #[test]
    fn returning_member_main_replaces_saved_assistant_anchor_unless_explicit() {
        let mut a = app(&["ep", "manager", "report"]);
        session(&mut a, 0, "ep", "codex", None);
        session(&mut a, 1, "manager", "codex", None);
        session(&mut a, 2, "report", "codex", Some("ep"));
        session(&mut a, 2, "assistant", "codex", Some("report"));
        let mut report = member("report", "Report", Some("manager"), None, Some("report"));
        report["assistants"] = json!([
            {"daemon_id":"d1","session_uid":"assistant","acting_as":"assistant"}]);
        accept(
            &mut a,
            vec![
                member("ep", "EP", Some("mem-owner"), None, Some("ep")),
                member(
                    "manager",
                    "Manager",
                    Some("mem-owner"),
                    None,
                    Some("manager"),
                ),
                report,
            ],
            vec![],
        );
        a.workspace_display_anchors.get_mut().insert(
            "report".into(),
            Anchor {
                host: "h1".into(),
                session: Some("assistant".into()),
                ..Default::default()
            },
        );
        let plan = a.sidebar_plan();
        assert_eq!(plan.anchors["report"].session.as_deref(), Some("report"));
        assert_eq!(plan.workspaces[&2].parent, Some(1));

        // The saved assistant becomes the fallback while the main is down;
        // when the main returns, the cached plan must be invalidated again.
        a.workspaces[2].sessions[0].session.exited = true;
        assert_eq!(a.sidebar_plan().anchors["report"].session.as_deref(), Some("assistant"));
        a.workspaces[2].sessions[0].session.exited = false;
        assert_eq!(a.sidebar_plan().anchors["report"].session.as_deref(), Some("report"));

        a.workspace_display_anchors
            .get_mut()
            .get_mut("report")
            .unwrap()
            .explicit = true;
        let plan = a.sidebar_plan();
        assert_eq!(plan.anchors["report"].session.as_deref(), Some("assistant"));
        assert_eq!(plan.workspaces[&2].parent, Some(0));
    }

    #[test]
    fn member_main_without_manager_workspace_never_follows_spawner() {
        let mut a = app(&["ep", "report", "remote-manager"]);
        session(&mut a, 0, "ep", "codex", None);
        session(&mut a, 1, "report", "codex", Some("ep"));
        session(&mut a, 2, "manager", "codex", None);
        a.workspaces[2].host_id = HostId::new("h2");
        a.workspaces[2].sessions[0].host_id = HostId::new("h2");
        let mut manager = member(
            "manager",
            "Manager",
            Some("mem-owner"),
            None,
            Some("manager"),
        );
        manager["main"]["daemon_id"] = json!("d2");
        accept(
            &mut a,
            vec![
                member("ep", "EP", Some("mem-owner"), None, Some("ep")),
                manager,
                member(
                    "report",
                    "Report",
                    Some("manager"),
                    Some("team"),
                    Some("report"),
                ),
            ],
            vec![team("team", "Team", None, None, &[])],
        );
        let plan = a.sidebar_plan();
        assert_eq!(plan.workspaces[&1].parent, None);
        assert_eq!(plan.workspaces[&1].team.as_deref(), Some("team"));
    }

    #[test]
    fn shared_member_section_survives_unresolved_anchor_after_revive() {
        let mut a = app(&["shared", "report"]);
        session(&mut a, 0, "ep", "claude-code", None);
        session(&mut a, 0, "steward", "claude-code", Some("ep"));
        session(&mut a, 0, "compute", "claude-code", Some("ep"));
        session(&mut a, 0, "lease", "claude-code", Some("compute"));
        session(&mut a, 1, "report", "claude-code", Some("ep"));
        let mut ep = member("ep", "EP", Some("mem-owner"), None, Some("ep"));
        ep["assistants"] = json!([
            {"daemon_id":"d1","session_uid":"compute","acting_as":"assistant"},
            {"daemon_id":"d1","session_uid":"lease","acting_as":"assistant"}]);
        accept(
            &mut a,
            vec![
                ep,
                member("steward", "Steward", Some("ep"), None, Some("steward")),
                member("report", "Report", Some("ep"), None, Some("report")),
            ],
            vec![],
        );
        a.member_sections.insert("ep".into(), "SEJD".into());
        a.member_sections.insert("steward".into(), "SEJD".into());
        // An unresolved automatic anchor can survive restore; revived
        // sessions retain their UIDs.
        a.workspace_display_anchors.get_mut().insert(
            "shared".into(),
            Anchor {
                host: "h1".into(),
                ..Default::default()
            },
        );
        for si in [1, 2, 3] {
            a.workspaces[0].sessions[si].session.exited = true;
        }
        let while_down = a.sidebar_plan();
        a.workspace_display_anchors.replace(while_down.anchors.clone());
        for si in [1, 2, 3] {
            a.workspaces[0].sessions[si].session.exited = false;
        }
        let plan = a.sidebar_plan();
        assert!(plan.unresolved.contains(&0));
        assert_eq!(plan.anchors["shared"].session, None);
        assert_eq!(plan.workspaces[&0].section.as_deref(), Some("SEJD"));
        assert_eq!(plan.workspaces[&1].parent, Some(0));
        assert_eq!(plan.workspaces[&1].section.as_deref(), Some("SEJD"));

        // Distinct explicit choices, including an explicit loose choice,
        // must not be resolved arbitrarily.
        for choice in ["other", ""] {
            a.member_sections.insert("steward".into(), choice.into());
            assert_eq!(a.sidebar_plan().workspaces[&0].section, None);
        }
        a.member_sections.insert("steward".into(), "SEJD".into());
        a.workspace_sections.insert("shared".into(), String::new());
        assert_eq!(a.sidebar_plan().workspaces[&0].section, None);
    }
}
