//! F6 drawn from teams and managers (doc/org-model.md §11), used whenever
//! `org.snapshot` answers with members (app/org_model.rs); otherwise F6
//! keeps the task-tree chart (app/orgchart.rs).
//!
//! - A team box carries its lead on top (the lead's main session and
//!   assistants), its current epics as chips, and its members under it.
//!   Sub-teams nest under their parent team. Standby teams are greyed;
//!   archived ones are not drawn (their members go to their managers).
//! - A member nests under its manager when the manager is a member of the
//!   same team, else under its primary team's box, else under its
//!   manager's box, else under Owner. Whenever the box drawn above a member
//!   is not its manager's, the card says who is (⋯, matrix cases).
//! - A member whose lead box lives in another team shows a pointer line in
//!   the other teams it leads; its sessions are drawn once.
//! - Guests get an empty ⊹ box in the team they visit; vacant members an
//!   empty ∅ box naming their stand-in.
//! - Every other session goes under the member responsible for it
//!   ([`App::session_attachments`]), walking up until it reaches a member's
//!   main session or stamp through its spawner (`managed_by_uid`). Shells
//!   are displayed in their member's workspace. Sessions fold under the box
//!   as a count with state glyphs; `a`
//!   expands them. Exited ones are hidden.
//!   Placement depends only on that path, never on how long a session lives.
//! - Sessions Owner started (no spawner) that reach no member sit in an
//!   Owner's sessions box under Owner, one box per task or loose workspace;
//!   only the rare rest (spawned, but no path) sit in Unassigned.
//! - A box with more than [`STACK_AT`] boxes under it that have none of their
//!   own stacks those in one column (as leaders do), so a wide fan-out never
//!   needs horizontal scrolling.
use super::org_model::{Member, OrgSnapshot, Team};
use super::orgchart::{ChartModel, ChartNode, ChartSession, NodeKind, OrgCard};
use super::*;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// Text from S5 projections is explicitly marked untrusted. Treat both the
/// current wrapper and older bare values as data, never terminal controls.
fn projection_text(value: &Value) -> Option<String> {
    fn collect(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::String(s) => {
                let clean: String = s.chars().filter(|c| !c.is_control()).take(400).collect();
                if !clean.is_empty() { out.push(clean); }
            }
            Value::Array(values) => for v in values.iter().take(10) { collect(v, out); },
            Value::Object(map) => if let Some(v) = map.get("untrusted_text") { collect(v, out); },
            _ => {}
        }
    }
    let mut parts = Vec::new();
    collect(value, &mut parts);
    let text: String = parts.join("; ").chars().take(400).collect();
    (!text.is_empty()).then_some(text)
}

/// The Owner-level box for sessions with no path to a member that some
/// session spawned (rare: the spawner leads nowhere either).
pub(super) const UNASSIGNED_LABEL: &str = "Unassigned";
pub(super) const UNASSIGNED_KEY: &str = "org:unassigned";
/// The Owner-level box for sessions Owner started directly (no spawner)
/// that reach no member through their task or workspace.
pub(super) const OWNER_SESSIONS_LABEL: &str = "Owner's sessions";
pub(super) const OWNER_SESSIONS_KEY: &str = "org:owner-sessions";

/// More leaf boxes than this under one box stack in a column; up to this
/// many sit side by side.
pub(super) const STACK_AT: usize = 3;

/// Whose box a non-member session goes under.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Attach {
    Member(String),
    /// A team's coordinator task (its lead's box, or a leadless team's).
    Team(String),
}

/// How a session was attached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Via {
    /// The member's home workspace (or its main session's): an assistant.
    Workspace,
    /// Spawned (`managed_by_uid`) by this session, or by one under it.
    Spawned(String),
    /// The daemon's member stamp (`org.member_id`, S4).
    Stamp,
    /// Stamped `acting_as = main`: a member's main session the snapshot
    /// doesn't name (drawn in its box, never as an assistant).
    Main,
}

/// Host-qualified snapshot placements, plus the unchanged fallback for
/// older daemons that do not identify themselves in the snapshot reply.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Attachments {
    legacy: HashMap<String, (Attach, Via)>,
    by_identity: HashMap<(String, String), (Attach, Via)>,
    ambiguous_legacy_uids: HashSet<String>,
}

impl std::ops::Deref for Attachments {
    type Target = HashMap<String, (Attach, Via)>;
    fn deref(&self) -> &Self::Target { &self.legacy }
}

impl Attachments {
    pub(super) fn for_session(&self, snap: &OrgSnapshot, ts: &TerminalSession) -> Option<&(Attach, Via)> {
        match snap.host_daemons.get(ts.host_id.as_str()) {
            Some(daemon) => self.by_identity.get(&(daemon.clone(), ts.uid.clone())),
            None if !self.ambiguous_legacy_uids.contains(&ts.uid) => self.legacy.get(&ts.uid),
            None => None,
        }
    }
}

/// The daemon's stamp on a session: `org.member_id`, `org.acting_as`.
fn stamp_of(ts: &TerminalSession) -> (Option<&str>, Option<&str>) {
    let org = ts.org.as_ref();
    let get = |k: &str| org.and_then(|o| o.get(k)).and_then(|v| v.as_str());
    (get("member_id"), get("acting_as"))
}

pub(super) fn team_rank(t: &Team) -> u8 {
    match t.kind.as_str() {
        "division" => 0,
        "team" => 1,
        _ => 2,
    }
}

/// `handle · title`, or the handle alone.
fn member_line(m: &Member) -> String {
    match m.title.as_deref().filter(|t| !t.is_empty()) {
        Some(t) => format!("{} \u{00b7} {t}", m.handle),
        None => m.handle.clone(),
    }
}

impl App {
    /// The chart from the org snapshot: Owner → teams → members, with the
    /// live sessions placed by member.
    pub(super) fn team_chart_model(&self, snap: &OrgSnapshot, show_bash: bool) -> ChartModel {
        let mut m = ChartModel::default();
        let owner = m.push(None, "owner".into(), NodeKind::Owner, "Owner".into(), None, 0);
        let opened_on = self.orgchart.bash_uid.as_deref();
        let keep = |ts: &TerminalSession| show_bash || ts.session_type != "bash" || opened_on == Some(ts.uid.as_str());
        let muted = Style::default().fg(theme::MUTED);
        let dim = Style::default().fg(theme::DIM);
        let owner_id = snap.owner().map(|o| o.id.clone());

        let people: Vec<&Member> = snap.members.iter().filter(|x| !x.is_owner() && !x.retired()).collect();
        // Every main session is its member's; every other session goes to
        // the member its stamp or spawner chain leads to.
        let mains: HashSet<(usize, usize)> = people.iter().filter_map(|x| self.find_member_main(snap, x)).collect();
        let attached = self.session_attachments(snap);
        let mut under: HashMap<Attach, Vec<(usize, usize)>> = HashMap::new();
        for (wi, ws) in self.workspaces.iter().enumerate().filter(|(_, w)| !w.is_closed) {
            for (si, ts) in ws.sessions.iter().enumerate() {
                if let Some((to, _)) = attached.for_session(snap, ts) {
                    if !ts.session.exited && keep(ts) {
                        under.entry(to.clone()).or_default().push((wi, si));
                    }
                }
            }
        }

        // Teams, parents first.
        let teams: Vec<&Team> = snap.teams.iter().filter(|t| !t.archived()).collect();
        let shown: HashSet<&str> = teams.iter().map(|t| t.id.as_str()).collect();
        let mut kids: HashMap<Option<&str>, Vec<&Team>> = HashMap::new();
        for t in &teams {
            let parent = t.parent_team_id.as_deref().filter(|p| shown.contains(p) && *p != t.id);
            kids.entry(parent).or_default().push(t);
        }
        for v in kids.values_mut() {
            v.sort_by(|a, b| team_rank(a).cmp(&team_rank(b)).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        }
        let mut team_node: HashMap<&str, usize> = HashMap::new();
        let mut order: Vec<&Team> = Vec::new();
        let mut stack: Vec<(Option<usize>, &Team)> = kids.get(&None).into_iter().flatten().rev().map(|t| (None, *t)).collect();
        while let Some((parent, t)) = stack.pop() {
            if team_node.contains_key(t.id.as_str()) {
                continue;
            }
            let card = OrgCard { team_id: Some(t.id.clone()), greyed: t.standby(), keep: true, ..OrgCard::default() };
            let i = m.push(Some(parent.unwrap_or(owner)), format!("team:{}", t.id), NodeKind::Team, t.name.clone(), None, team_rank(t));
            m.nodes[i].card = Some(card);
            team_node.insert(&t.id, i);
            order.push(t);
            for c in kids.get(&Some(t.id.as_str())).into_iter().flatten().rev() {
                stack.push((Some(i), c));
            }
        }
        // A cycle in parent_team_id leaves teams unreached: under Owner.
        for t in &teams {
            if !team_node.contains_key(t.id.as_str()) {
                let i = m.push(Some(owner), format!("team:{}", t.id), NodeKind::Team, t.name.clone(), None, team_rank(t));
                m.nodes[i].card = Some(OrgCard { team_id: Some(t.id.clone()), greyed: t.standby(), keep: true, ..OrgCard::default() });
                team_node.insert(&t.id, i);
                order.push(t);
            }
        }

        // Where each lead's own box is: the team it leads that is its primary
        // team, else the first it leads.
        let mut lead_home: HashMap<&str, usize> = HashMap::new();
        for t in &order {
            let Some(lead) = t.lead_member_id.as_deref() else { continue };
            if !people.iter().any(|x| x.id == lead) {
                continue;
            }
            let primary = snap.member(lead).and_then(|x| x.primary_team_id.as_deref()) == Some(t.id.as_str());
            if primary || !lead_home.contains_key(lead) {
                lead_home.insert(lead, team_node[t.id.as_str()]);
            }
        }

        // Member boxes, managers first.
        let mut member_node: HashMap<String, usize> = HashMap::new();
        let mut placing: HashSet<String> = HashSet::new();
        for x in &people {
            self.place_member(&mut m, snap, x, owner, &team_node, &lead_home, &mut member_node, &mut placing);
        }

        // Who a box stands for, for the matrix check: a member box its
        // member, a team box its lead, Owner's box Owner.
        let node_member = |m: &ChartModel, i: usize| -> Option<String> {
            let n = &m.nodes[i];
            match n.kind {
                NodeKind::Owner => owner_id.clone(),
                NodeKind::Member => n.card.as_ref()?.member_id.clone(),
                NodeKind::Team => snap.team(n.card.as_ref()?.team_id.as_deref()?)?.lead_member_id.clone(),
                _ => None,
            }
        };

        // Team boxes: the lead line (or a pointer, or the stand-in), the lead's
        // sessions, epic chips.
        for t in &order {
            let i = team_node[t.id.as_str()];
            let mut top = Vec::new();
            match t.lead_member_id.as_deref().and_then(|l| snap.member(l)).filter(|l| !l.retired()) {
                Some(l) if l.is_owner() => top.push((format!("{} Owner", symbols::OWNER), symbols::owner_style())),
                Some(l) if lead_home.get(l.id.as_str()) == Some(&i) => {
                    top.push((member_line(l), Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)));
                    let card = m.nodes[i].card.as_mut().unwrap();
                    card.member_id = Some(l.id.clone());
                    // A vacant lead is drawn like a vacant member: empty, with its stand-in.
                    if l.vacant() {
                        top.push((self.vacant_line(snap, l), dim));
                    } else {
                        m.nodes[i].sessions = self.member_main(l, &keep);
                    }
                    let mut extra = under.remove(&Attach::Member(l.id.clone())).unwrap_or_default();
                    extra.extend(under.remove(&Attach::Team(t.id.clone())).unwrap_or_default());
                    self.fold_attached(&mut m.nodes[i], extra, &attached);
                }
                Some(l) => {
                    let home = lead_home.get(l.id.as_str()).map(|&h| m.nodes[h].title.clone());
                    let text = match home {
                        Some(h) => format!("lead {} (in {h})", l.handle),
                        None => format!("lead {}", l.handle),
                    };
                    top.push((text, muted));
                }
                None => {
                    // A leadless team shows its parent's lead as stand-in.
                    let mut cur = t.parent_team_id.as_deref().and_then(|p| snap.team(p));
                    let mut seen = HashSet::new();
                    let mut stand_in = None;
                    while let Some(p) = cur.filter(|p| seen.insert(p.id.as_str())) {
                        if let Some(l) = p.lead_member_id.as_deref() {
                            stand_in = Some(snap.handle(l));
                            break;
                        }
                        cur = p.parent_team_id.as_deref().and_then(|q| snap.team(q));
                    }
                    top.push((format!("no lead \u{00b7} stand-in {}", stand_in.unwrap_or_else(|| "Owner".into())), dim));
                }
            }
            // A team's own workers when its box isn't its lead's.
            if let Some(extra) = under.remove(&Attach::Team(t.id.clone())) {
                self.fold_attached(&mut m.nodes[i], extra, &attached);
            }
            if t.standby() {
                top.push(("standby".into(), dim));
            }
            let epics = self.orgchart.boards.epics_of(&t.id);
            let card = m.nodes[i].card.as_mut().unwrap();
            card.top = top;
            if !epics.is_empty() {
                let chips: Vec<String> = epics.iter().map(|(_, g)| format!("{} {}", symbols::EPIC, g["name"].as_str().unwrap_or("epic"))).collect();
                card.bottom.push((chips.join("  "), Style::default().fg(theme::HEADER)));
            }
        }

        // Member boxes: title, vacancy, matrix, sessions.
        for x in &people {
            let Some(&i) = member_node.get(&x.id) else { continue };
            let mut top = Vec::new();
            if let Some(t) = x.title.as_deref().filter(|t| !t.is_empty()) {
                top.push((t.to_owned(), muted));
            }
            if x.vacant() {
                top.push((self.vacant_line(snap, x), dim));
            }
            if x.status == "suspended" {
                top.push(("suspended".into(), dim));
            }
            m.nodes[i].card.as_mut().unwrap().top = top;
            if !x.vacant() {
                m.nodes[i].sessions = self.member_main(x, &keep);
            }
            let extra = under.remove(&Attach::Member(x.id.clone())).unwrap_or_default();
            self.fold_attached(&mut m.nodes[i], extra, &attached);
        }

        // Matrix: the box drawn above isn't the manager's.
        for i in 0..m.nodes.len() {
            let Some(card) = &m.nodes[i].card else { continue };
            let Some(member) = card.member_id.as_deref().and_then(|id| snap.member(id)) else { continue };
            let Some(manager) = member.manager_member_id.as_deref() else { continue };
            let above = m.nodes[i].parent.and_then(|p| node_member(&m, p));
            if above.as_deref() != Some(manager) {
                let who = snap.handle(manager);
                let card = m.nodes[i].card.as_mut().unwrap();
                card.matrix = Some(who.clone());
                card.top.push((format!("{} reports to {who}", symbols::MATRIX), muted));
            }
        }

        // A lead may have a manager in a different team. Keep the team
        // hierarchy intact and place a navigable reference under the manager
        // so the reporting line is visible from both sides.
        for x in &people {
            let Some(&target) = lead_home.get(x.id.as_str()) else { continue };
            let Some(manager) = x.manager_member_id.as_deref() else { continue };
            let manager_box = lead_home.get(manager).copied()
                .or_else(|| member_node.get(manager).copied());
            let Some(parent) = manager_box else { continue };
            if parent == target || m.nodes[target].parent == Some(parent) { continue; }
            let team = m.nodes[target].title.clone();
            let target_key = m.nodes[target].key.clone();
            let i = m.push(Some(parent), format!("report-link:{}", x.id), NodeKind::Member,
                format!("↪ {}", x.handle), None, 4);
            m.nodes[i].card = Some(OrgCard {
                member_id: Some(x.id.clone()),
                top: vec![(format!("in {team} · Enter opens"), muted)],
                link_to: Some(target_key),
                keep: true,
                ..OrgCard::default()
            });
        }

        // Guests: an empty box in each team they visit.
        for t in &order {
            for g in t.members.iter().filter(|g| g.role == "guest") {
                let Some(x) = people.iter().find(|x| x.id == g.member_id) else { continue };
                if x.primary_team_id.as_deref() == Some(t.id.as_str()) {
                    continue;
                }
                let home = x.primary_team_id.as_deref().and_then(|p| snap.team(p)).map_or_else(|| "no team".to_owned(), |p| p.name.clone());
                let i = m.push(Some(team_node[t.id.as_str()]), format!("guest:{}:{}", t.id, x.id), NodeKind::Member, format!("{} {}", symbols::GUEST, x.handle), None, 5);
                m.nodes[i].card = Some(OrgCard {
                    member_id: Some(x.id.clone()),
                    team_id: Some(t.id.clone()),
                    top: vec![(format!("guest \u{00b7} from {home}"), muted)],
                    guest: true,
                    keep: true,
                    ..OrgCard::default()
                });
            }
        }

        // Attached to a member with no box of its own (a lead drawn under
        // another team): nobody; they would be lost, so Unassigned takes them.
        let lost: HashSet<(usize, usize)> = under.values().flatten().copied().collect();

        // Everyone no member claims, by task, else workspace: what Owner
        // started (no spawner) under Owner's sessions, the rare rest (a
        // spawner that leads nowhere) under Unassigned.
        let mut groups: HashMap<&str, usize> = HashMap::new();
        let tasks: HashMap<&str, &TaskEntry> = self.tasks.iter().filter_map(|t| Some((t.task_id.as_deref()?, t))).collect();
        let mut boxes: HashMap<String, usize> = HashMap::new();
        for (wi, ws) in self.workspaces.iter().enumerate().filter(|(_, w)| !w.is_closed) {
            for (si, ts) in ws.sessions.iter().enumerate() {
                let claimed = mains.contains(&(wi, si)) || (attached.for_session(snap, ts).is_some() && !lost.contains(&(wi, si)));
                if claimed || !keep(ts) {
                    continue;
                }
                let known_host = snap.host_daemons.contains_key(ts.host_id.as_str());
                let (group, label, prefix, rank) = if known_host || (ts.managed_by_uid.is_none() && !lost.contains(&(wi, si))) {
                    (OWNER_SESSIONS_KEY, OWNER_SESSIONS_LABEL, "", 8)
                } else {
                    (UNASSIGNED_KEY, UNASSIGNED_LABEL, "u:", 9)
                };
                let u = *groups.entry(group).or_insert_with(|| m.push(Some(owner), group.into(), NodeKind::Org, label.into(), None, rank));
                let (key, kind, title, task, rank) = match ts.task_id.as_deref().filter(|_| !known_host) {
                    Some(t) => (format!("{prefix}task:{t}"), NodeKind::Task, tasks.get(t).map_or_else(|| format!("task {}", t.chars().take(8).collect::<String>()), |r| r.name.clone()), Some(t.to_owned()), 1),
                    None => (format!("{prefix}ws:{}", ws.id), NodeKind::Workspace, ws.name.clone(), None, 2),
                };
                let i = *boxes.entry(key.clone()).or_insert_with(|| m.push(Some(u), key, kind, title, task, rank));
                m.nodes[i].sessions.push(ChartSession { uid: ts.uid.clone(), wi, si, lead: false, mark: None });
            }
        }

        for node in &mut m.nodes {
            if matches!(node.kind, NodeKind::Task | NodeKind::Workspace) {
                node.sessions.sort_by_key(|s| spawn_order(&s.uid));
            }
        }
        let mut m = m.prune();
        for node in &mut m.nodes {
            if let Some(card) = node.card.as_mut() {
                card.topic_match = card.member_id.as_deref().is_some_and(|id| self.org.topic_members.contains(id))
                    || (node.kind == NodeKind::Team && card.team_id.as_deref().and_then(|id| snap.team(id)).and_then(|team| team.lead_member_id.as_deref()).is_some_and(|id| self.org.topic_members.contains(id)));
            }
        }
        // Teams and members with reports stack their leaf reports, as do
        // other boxes (Owner, Unassigned) with a wide fan-out of leaves.
        for i in 0..m.nodes.len() {
            let leaves = m.nodes[i].children.iter().filter(|&&c| m.nodes[c].children.is_empty()).count();
            let org_box = matches!(m.nodes[i].kind, NodeKind::Team | NodeKind::Member) && !m.nodes[i].children.is_empty();
            m.nodes[i].leader = org_box || leaves > STACK_AT;
        }
        m.sort_children();
        m
    }

    /// Push `x`'s box (its manager's first) unless it lives in a team box.
    #[allow(clippy::too_many_arguments)]
    fn place_member(
        &self,
        m: &mut ChartModel,
        snap: &OrgSnapshot,
        x: &Member,
        owner: usize,
        team_node: &HashMap<&str, usize>,
        lead_home: &HashMap<&str, usize>,
        member_node: &mut HashMap<String, usize>,
        placing: &mut HashSet<String>,
    ) -> Option<usize> {
        if let Some(&i) = lead_home.get(x.id.as_str()) {
            return Some(i);
        }
        if let Some(&i) = member_node.get(&x.id) {
            return Some(i);
        }
        if x.is_owner() || x.retired() || !placing.insert(x.id.clone()) {
            // Owner, a retired member, or a manager cycle: Owner's box.
            return None;
        }
        let team = x.primary_team_id.as_deref().and_then(|t| team_node.get(t).copied());
        let manager = x.manager_member_id.as_deref().and_then(|id| snap.member(id)).filter(|mg| !mg.is_owner() && !mg.retired());
        // The manager's box, when the manager shares the primary team (or
        // there is no team to draw under).
        let same_team = |mg: &Member| team.is_none() || mg.primary_team_id == x.primary_team_id;
        let via_manager = manager.filter(|mg| same_team(mg)).and_then(|mg| self.place_member(m, snap, mg, owner, team_node, lead_home, member_node, placing));
        // A manager whose own box is a team box (a lead) puts the member
        // under its primary team's box, not the team the manager leads.
        let parent = match (via_manager, team) {
            (Some(p), Some(t)) if m.nodes[p].kind == NodeKind::Team => t,
            (Some(p), _) => p,
            (None, Some(t)) => t,
            (None, None) => owner,
        };
        let deputy = x.primary_team_id.as_deref().and_then(|t| snap.team(t)).and_then(|t| t.role_of(&x.id)) == Some("deputy");
        let mut title = if x.vacant() { format!("{} {}", symbols::VACANT, x.handle) } else { x.handle.clone() };
        if deputy {
            title.push_str(" (deputy)");
        }
        let i = m.push(Some(parent), format!("member:{}", x.id), NodeKind::Member, title, None, 3);
        m.nodes[i].card = Some(OrgCard {
            member_id: Some(x.id.clone()),
            team_id: x.primary_team_id.clone(),
            greyed: x.status == "suspended",
            keep: true,
            ..OrgCard::default()
        });
        member_node.insert(x.id.clone(), i);
        Some(i)
    }

    /// `∅ vacant · stand-in X`: the snapshot's stand-in, else the manager.
    fn vacant_line(&self, snap: &OrgSnapshot, x: &Member) -> String {
        let who = x.stand_in.as_deref().or(x.manager_member_id.as_deref()).map_or_else(|| "Owner".to_owned(), |id| snap.handle(id));
        format!("{} vacant \u{00b7} stand-in {who}", symbols::VACANT)
    }

    /// A member's main session, as its box's lead line.
    pub(super) fn find_member_main(&self, snap: &OrgSnapshot, x: &Member) -> Option<(usize, usize)> {
        let main = x.main.as_ref()?;
        let uid = main.session_uid.as_deref()?;
        if let Some(daemon) = main.daemon_id.as_deref() {
            if snap.host_daemons.values().any(|known| known == daemon) {
                return self.workspaces.iter().enumerate().filter(|(_, ws)| !ws.is_closed).find_map(|(wi, ws)| {
                    ws.sessions.iter().enumerate().find_map(|(si, ts)|
                        (ts.uid == uid && snap.host_daemons.get(ts.host_id.as_str()).map(String::as_str) == Some(daemon)).then_some((wi, si)))
                });
            }
        }
        // An old host without a source identity retains its legacy lookup.
        let mut candidates = self.workspaces.iter().enumerate().filter(|(_, ws)| !ws.is_closed).flat_map(|(wi, ws)| {
            ws.sessions.iter().enumerate().filter_map(move |(si, ts)|
                (ts.uid == uid && !snap.host_daemons.contains_key(ts.host_id.as_str())).then_some((wi, si)))
        });
        let first = candidates.next()?;
        candidates.next().is_none().then_some(first)
    }

    fn member_main(&self, x: &Member, keep: &dyn Fn(&TerminalSession) -> bool) -> Vec<ChartSession> {
        let Some((wi, si)) = self.org_live().and_then(|snap| self.find_member_main(snap, x)) else { return Vec::new() };
        let ts = &self.workspaces[wi].sessions[si];
        if !keep(ts) {
            return Vec::new();
        }
        vec![ChartSession { uid: ts.uid.clone(), wi, si, lead: !ts.session.exited, mark: None }]
    }

    /// Put attached sessions under a box: one line each once expanded
    /// (`a`), else folded into the count line. Records how each worker got
    /// there for the info pane, and names the task-tree ones on the card.
    fn fold_attached(&self, node: &mut ChartNode, mut extra: Vec<(usize, usize)>, attached: &Attachments) {
        if extra.is_empty() {
            return;
        }
        extra.sort_by_key(|&(wi, si)| spawn_order(&self.workspaces[wi].sessions[si].uid));
        extra.dedup();
        // Shells (shown with `b`) and stamped mains sit in their member's
        // box as session lines of their own, never in the assistants count.
        let (shells, extra): (Vec<_>, Vec<_>) = extra.into_iter().partition(|&(wi, si)| {
            let ts = &self.workspaces[wi].sessions[si];
            ts.session_type == "bash" || self.org_live().is_some_and(|snap| matches!(attached.for_session(snap, ts), Some((_, Via::Main))))
        });
        for (wi, si) in shells {
            let uid = self.workspaces[wi].sessions[si].uid.clone();
            node.sessions.push(ChartSession { uid, wi, si, lead: false, mark: None });
        }
        if extra.is_empty() {
            return;
        }
        let Some(card) = node.card.as_mut() else { return };
        for &(wi, si) in &extra {
            let ts = &self.workspaces[wi].sessions[si];
            let uid = &ts.uid;
            match self.org_live().and_then(|snap| attached.for_session(snap, ts)).map(|(_, v)| v) {
                Some(Via::Spawned(by)) => {
                    let who = self.workspaces.iter().flat_map(|ws| &ws.sessions)
                        .find(|parent| parent.host_id == ts.host_id && parent.uid == *by)
                        .map_or_else(|| by.clone(), |parent| parent.label.clone());
                    card.via.insert(uid.clone(), format!("spawned by {who}"));
                }
                Some(Via::Stamp) => {
                    card.via.insert(uid.clone(), "member stamp".into());
                }
                Some(Via::Workspace) => {
                    card.via.insert(uid.clone(), "in the member's workspace".into());
                }
                _ => {}
            }
        }
        let open = card.expand_key().is_some_and(|k| self.orgchart.expanded.contains(&k));
        if open {
            for (wi, si) in extra {
                let uid = self.workspaces[wi].sessions[si].uid.clone();
                node.sessions.push(ChartSession { uid, wi, si, lead: false, mark: None });
            }
        } else {
            card.folded.extend(extra);
        }
    }

    /// Who each non-member session belongs to, and how: walk up from the
    /// session until a member's main session or a team's task is reached —
    /// its spawner (`managed_by_uid`, recursively), then its task's
    /// `parent_task_id` chain (a task some member's main session is bound
    /// to, or a team's coordinator task), then its workspace (a member's
    /// home workspace, else the one its main session is in). Main sessions
    /// and sessions with no path are absent. Also the roster's filter.
    pub(super) fn session_attachments(&self, snap: &OrgSnapshot) -> std::rc::Rc<Attachments> {
        // Cached on the snapshot, session links and stamps, and workspaces.
        let key = {
            use std::hash::{Hash, Hasher};
            let mut h = std::collections::hash_map::DefaultHasher::new();
            // Shell attribution uses the workspace's display anchor via
            // org_placement, so every placement input must invalidate this
            // cache as well (including an explicit anchor change).
            self.sidebar_plan_cache_key().hash(&mut h);
            snap.version.hash(&mut h);
            snap.members.len().hash(&mut h);
            let mut hosts: Vec<_> = snap.host_daemons.iter().collect();
            hosts.sort();
            hosts.hash(&mut h);
            for member in &snap.members {
                member.id.hash(&mut h);
                member.manager_member_id.hash(&mut h);
                if let Some(main) = &member.main { main.daemon_id.hash(&mut h); main.session_uid.hash(&mut h); }
                for fact in &member.assistants {
                    fact.daemon_id.hash(&mut h); fact.session_uid.hash(&mut h); fact.acting_as.hash(&mut h);
                }
            }
            for ws in &self.workspaces {
                (ws.id.as_str(), ws.is_closed, ws.worktree_path.as_deref()).hash(&mut h);
                for ts in &ws.sessions {
                    (ts.host_id.as_str(), ts.uid.as_str(), ts.managed_by_uid.as_deref(), ts.session_type.as_str(), ts.session.exited).hash(&mut h);
                    let (m, a) = stamp_of(ts);
                    (m, a).hash(&mut h);
                }
            }
            h.finish()
        };
        if let Some((k, v)) = self.attach_cache.borrow().as_ref() {
            if *k == key {
                return v.clone();
            }
        }
        let v = std::rc::Rc::new(self.compute_attachments(snap));
        *self.attach_cache.borrow_mut() = Some((key, v.clone()));
        v
    }

    fn compute_attachments(&self, snap: &OrgSnapshot) -> Attachments {
        let legacy = self.compute_legacy_attachments(snap);
        let mut by_identity = HashMap::new();
        if !snap.host_daemons.is_empty() {
            let placement = self.org_placement(snap);
            for (id, rows) in &placement.members {
                let Some(member) = snap.member(id) else { continue; };
                if member.is_owner() { continue; }
                for &(wi, si) in rows {
                    let ts = &self.workspaces[wi].sessions[si];
                    let Some(daemon) = snap.host_daemons.get(ts.host_id.as_str()) else { continue; };
                    if member.main.as_ref().is_some_and(|main| main.daemon_id.as_deref() == Some(daemon.as_str())
                        && main.session_uid.as_deref() == Some(ts.uid.as_str())) { continue; }
                    let via = if ts.session_type == "bash" { Via::Workspace }
                        else if member.assistants.iter().any(|fact| &fact.daemon_id == daemon && fact.session_uid == ts.uid && fact.acting_as == "main") { Via::Main }
                        else if member.assistants.iter().any(|fact| &fact.daemon_id == daemon && fact.session_uid == ts.uid) { Via::Stamp }
                        else if let Some(parent) = &ts.managed_by_uid { Via::Spawned(parent.clone()) }
                        else { Via::Stamp };
                    by_identity.insert((daemon.clone(), ts.uid.clone()), (Attach::Member(id.clone()), via));
                }
            }
        }
        let mut seen: HashMap<&str, &str> = HashMap::new();
        let mut ambiguous_legacy_uids = HashSet::new();
        for ts in self.workspaces.iter().flat_map(|ws| &ws.sessions) {
            if let Some(previous) = seen.insert(&ts.uid, ts.host_id.as_str()) {
                if previous != ts.host_id.as_str() { ambiguous_legacy_uids.insert(ts.uid.clone()); }
            }
        }
        Attachments { legacy, by_identity, ambiguous_legacy_uids }
    }

    fn compute_legacy_attachments(&self, snap: &OrgSnapshot) -> HashMap<String, (Attach, Via)> {
        // A stable order so ties (two mains on one task or in one
        // workspace) resolve the same way every rebuild: the more senior
        // member first (fewer steps up the manager chain to Owner), then by
        // handle, then id.
        let depth = |x: &Member| {
            let mut d = 0usize;
            let mut cur = x.manager_member_id.as_deref();
            while let Some(m) = cur.and_then(|id| snap.member(id)).filter(|m| !m.is_owner() && d < 32) {
                d += 1;
                cur = m.manager_member_id.as_deref();
            }
            d
        };
        let mut people: Vec<&Member> = snap.members.iter().filter(|x| !x.is_owner() && !x.retired()).collect();
        people.sort_by(|a, b| depth(a).cmp(&depth(b)).then_with(|| a.handle.cmp(&b.handle)).then_with(|| a.id.cmp(&b.id)));
        let members: HashSet<&str> = people.iter().map(|x| x.id.as_str()).collect();
        // Closed workspaces' sessions too: they link chains, never draw.
        let mut by_uid: HashMap<&str, (usize, &TerminalSession)> = HashMap::new();
        for (wi, ws) in self.workspaces.iter().enumerate() {
            for ts in &ws.sessions {
                if !ws.is_closed || !by_uid.contains_key(ts.uid.as_str()) {
                    by_uid.insert(ts.uid.as_str(), (wi, ts));
                }
            }
        }
        // Mains: the snapshot's, then sessions stamped `acting_as = main`.
        let mut main_of: HashMap<&str, &str> = people.iter().filter_map(|x| Some((x.main_uid()?, x.id.as_str()))).collect();
        let mut stamped_mains: Vec<&str> = by_uid
            .iter()
            .filter(|(uid, (_, ts))| !main_of.contains_key(**uid) && matches!(stamp_of(ts), (Some(m), Some("main")) if members.contains(m)))
            .map(|(uid, _)| *uid)
            .collect();
        stamped_mains.sort_unstable();
        let mut out: HashMap<String, (Attach, Via)> = HashMap::new();
        for uid in stamped_mains {
            let m = stamp_of(by_uid[uid].1).0.unwrap();
            main_of.insert(uid, members.get(m).copied().unwrap());
            out.insert(uid.to_owned(), (Attach::Member(m.to_owned()), Via::Main));
        }
        // An assistant stamp: the member, unless the stamp is unknown.
        let stamped = |ts: &TerminalSession| -> Option<&str> {
            match stamp_of(ts) {
                (Some(m), a) if a != Some("main") && members.contains(m) => Some(members.get(m).copied().unwrap()),
                _ => None,
            }
        };
        // Workspaces: a member's home workspace, then its main's.
        let mut ws_to: HashMap<usize, &str> = HashMap::new();
        for x in &people {
            let home = x.home_workspace.as_ref().and_then(|h| {
                self.workspaces.iter().position(|w| {
                    !w.is_closed
                        && (h.workspace_id.as_deref() == Some(w.id.as_str())
                            || h.path.as_deref().is_some_and(|p| w.worktree_path.as_deref() == Some(Path::new(p))))
                })
            });
            if let Some(wi) = home {
                ws_to.entry(wi).or_insert(x.id.as_str());
            }
        }
        for x in &people {
            if let Some(&(wi, _)) = x.main_uid().and_then(|u| by_uid.get(u)) {
                ws_to.entry(wi).or_insert(x.id.as_str());
            }
        }
        let mut uids: Vec<&str> = by_uid.keys().copied().collect();
        uids.sort_unstable();
        for uid in uids {
            if main_of.contains_key(uid) || out.contains_key(uid) {
                continue;
            }
            if by_uid[uid].1.session_type == "bash" {
                if let Some(member) = ws_to.get(&by_uid[uid].0) {
                    out.insert(uid.to_owned(), (Attach::Member((*member).to_owned()), Via::Workspace));
                }
                continue;
            }
            // The spawner chain up from the session: [uid, its spawner, …].
            // It ends at a stamped session (the stamp wins, checked before
            // its spawner), a member's main, a session already placed, or
            // the first session whose spawner is unknown.
            let mut chain = vec![uid];
            let mut top: Option<(Attach, Via)> = None;
            loop {
                let cur = *chain.last().unwrap();
                if let Some(m) = stamped(by_uid[cur].1) {
                    top = Some((Attach::Member(m.to_owned()), Via::Stamp));
                    break;
                }
                let Some(sp) = by_uid[cur].1.managed_by_uid.as_deref().filter(|sp| !chain.contains(sp)) else { break };
                if let Some(member) = main_of.get(sp) {
                    top = Some((Attach::Member((*member).to_owned()), Via::Spawned(sp.to_owned())));
                    break;
                }
                if let Some((to, _)) = out.get(sp).filter(|_| by_uid.get(sp).is_some_and(|(_, s)| s.session_type != "bash")) {
                    top = Some((to.clone(), Via::Spawned(sp.to_owned())));
                    break;
                }
                if !by_uid.contains_key(sp) || chain.len() >= 32 {
                    break;
                }
                chain.push(sp);
            }
            let from = chain.len() - 1;
            let Some((to, via)) = top else { continue };
            out.insert(chain[from].to_owned(), (to.clone(), via));
            for k in (0..from).rev() {
                out.insert(chain[k].to_owned(), (to.clone(), Via::Spawned(chain[k + 1].to_owned())));
            }
        }
        out
    }

    /// The folded-assistants line: `+3 assistants ●●◐`.
    pub(super) fn assistants_line(&self, folded: &[(usize, usize)], now: Instant) -> Vec<(String, Style)> {
        let mut out = vec![(format!("+{} assistant{} ", folded.len(), if folded.len() == 1 { "" } else { "s" }), Style::default().fg(theme::MUTED))];
        for &(wi, si) in folded {
            if let Some(ts) = self.workspaces.get(wi).and_then(|w| w.sessions.get(si)) {
                let (g, st) = self.chart_glyph(ts, now);
                out.push((g.to_owned(), st));
            }
        }
        out
    }

    /// The info pane's org lines for a team or member box.
    pub(super) fn org_card_info(&self, node: &ChartNode, card: &OrgCard, width: usize) -> Vec<Line<'static>> {
        let Some(snap) = self.org_live() else { return Vec::new() };
        let label = |s: &str| Span::styled(format!("{s:<9}"), Style::default().fg(theme::DIM));
        let text = |s: String| {
            let safe = projection_text(&Value::String(s)).unwrap_or_default();
            Span::styled(crate::planning::truncate_with_ellipsis(&safe, width.saturating_sub(9)), Style::default().fg(theme::TEXT))
        };
        let mut lines = Vec::new();
        if let Some(t) = card.team_id.as_deref().and_then(|t| snap.team(t)).filter(|_| node.kind == NodeKind::Team) {
            lines.push(Line::styled(projection_text(&Value::String(t.name.clone())).unwrap_or_default(), Style::default().fg(theme::HEADER).add_modifier(Modifier::BOLD)));
            lines.push(Line::from(vec![label("kind"), text(format!("{} \u{00b7} {}", t.kind, if t.status.is_empty() { "active" } else { &t.status }))]));
            let lead = t.lead_member_id.as_deref().map_or_else(|| "none".to_owned(), |l| snap.handle(l));
            lines.push(Line::from(vec![label("lead"), text(lead)]));
            if let Some(p) = t.parent_team_id.as_deref() {
                lines.push(Line::from(vec![label("parent"), text(snap.team(p).map_or_else(|| p.to_owned(), |p| p.name.clone()))]));
            }
            let count = |role: &str| t.members.iter().filter(|x| x.role == role).count();
            lines.push(Line::from(vec![label("members"), text(format!("{} primary \u{00b7} {} guest \u{00b7} {} deputy", count("primary"), count("guest"), count("deputy")))]));
            if let Some(b) = &t.board {
                lines.push(Line::from(vec![label("board"), text(b.clone())]));
            }
            if let Some(c) = &t.channel {
                lines.push(Line::from(vec![label("channel"), text(c.clone())]));
            }
            for (board, g) in self.orgchart.boards.epics_of(&t.id) {
                lines.push(Line::from(vec![label("epic"), Span::styled(format!("{} ", symbols::EPIC), Style::default().fg(theme::HEADER)), text(format!("{} ({board})", g["name"].as_str().unwrap_or("")))]));
            }
            lines.push(Line::from(""));
        }
        let Some(x) = card.member_id.as_deref().and_then(|id| snap.member(id)) else { return lines };
        lines.push(Line::styled(projection_text(&Value::String(member_line(x))).unwrap_or_default(), Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)));
        lines.push(Line::from(vec![label("member"), text(format!("{} \u{00b7} {}", x.kind, if x.status.is_empty() { "active" } else { &x.status }))]));
        let team = x.primary_team_id.as_deref().map_or_else(|| "none".to_owned(), |t| snap.team(t).map_or_else(|| t.to_owned(), |t| t.name.clone()));
        lines.push(Line::from(vec![label("team"), text(team)]));
        if let Some(mg) = x.manager_member_id.as_deref() {
            let matrix = if card.matrix.is_some() { "  (matrix)" } else { "" };
            lines.push(Line::from(vec![label("manager"), text(format!("{}{matrix}", snap.handle(mg)))]));
        }
        let guest_of: Vec<String> = snap.teams.iter().filter(|t| t.role_of(&x.id) == Some("guest")).map(|t| t.name.clone()).collect();
        if !guest_of.is_empty() {
            lines.push(Line::from(vec![label("guest in"), text(guest_of.join(", "))]));
        }
        if x.vacant() {
            lines.push(Line::from(vec![label("vacant"), text(self.vacant_line(snap, x))]));
        }
        let detail = self.org.member_details.get(&x.id);
        let detail_string = |key: &str| detail.and_then(|v| v.get(key)).and_then(projection_text);
        let mandate = detail.and_then(|v| v.get("member")).and_then(|v| v.get("mandate")).and_then(projection_text)
            .or_else(|| x.mandate.as_ref().and_then(|s| projection_text(&Value::String(s.clone()))));
        if let Some(md) = mandate {
            let stale = detail.and_then(|v| v.get("mandate_stale")).and_then(Value::as_bool).unwrap_or(x.mandate_stale);
            let suffix = if stale { " (stale)" } else { "" };
            lines.push(Line::from(vec![label("mandate"), text(format!("{md}{suffix}"))]));
        }
        let focus = detail_string("focus")
            .or_else(|| detail_string("focus_pinned"))
            .or_else(|| detail_string("focus_note"))
            .or_else(|| x.focus_text().and_then(|s| projection_text(&Value::String(s.to_owned()))))
            .unwrap_or_else(|| "—".into());
        lines.push(Line::from(vec![label("focus"), text(focus)]));
        let fact_text = |v: &Value| {
            ["title", "job", "gate", "name", "text"].iter()
                .filter_map(|key| v.get(key).and_then(projection_text))
                .collect::<Vec<_>>().join(" · ")
        };
        // The compact snapshot keeps old-daemon compatibility. When F6 has
        // fetched the Owner-visible org.member detail, prefer its four facts
        // while preserving snapshot fields that older APIs already provide.
        for (label_name, key, fallback) in [
            ("worked on", "worked_on", &x.worked_on),
            ("reviewed", "reviewed", &x.reviewed),
            ("owns now", "owns_now", &x.owns_now),
            ("may decide", "may_decide", &x.may_decide),
        ] {
            let values = detail.and_then(|v| v.get(key)).and_then(Value::as_array).filter(|v| !v.is_empty()).unwrap_or(fallback);
            if !values.is_empty() {
                lines.push(Line::from(vec![label(label_name), text(values.iter().map(fact_text).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("; "))]));
            }
        }
        let uids: Vec<&str> = node.sessions.iter().map(|s| s.uid.as_str()).chain(card.folded.iter().filter_map(|&(wi, si)| self.workspaces.get(wi)?.sessions.get(si).map(|t| t.uid.as_str()))).collect();
        let held = self.orgchart.boards.held_by_member(&x.id, &uids);
        lines.push(Line::styled(format!("Current items ({})", held.len()), Style::default().fg(theme::HEADER)));
        let unix = board::now_unix();
        for h in held {
            let (mark, mark_style) = symbols::board_status(h.item["status"].as_str().unwrap_or(""));
            let (badge, badge_style) = board::status_badge(&h.item, unix);
            lines.push(Line::from(vec![
                Span::styled(format!("{mark} "), mark_style),
                Span::styled(format!("{} #{} ", h.board, h.item["n"]), Style::default().fg(theme::MUTED)),
                Span::styled(format!("{badge} "), badge_style),
                Span::styled(crate::planning::truncate_with_ellipsis(&projection_text(&h.item["title"]).unwrap_or_default(), width.saturating_sub(20)), Style::default().fg(theme::TEXT)),
            ]));
        }
        lines.push(Line::from(""));
        lines
    }
}

/// Spawn order for a `ts-<nanos hex>-<counter hex>` uid (unparseable last).
pub(super) fn spawn_order(uid: &str) -> (u8, u128, u64) {
    let parsed = uid.strip_prefix("ts-").and_then(|r| {
        let (n, c) = r.split_once('-')?;
        Some((u128::from_str_radix(n, 16).ok()?, u64::from_str_radix(c, 16).ok()?))
    });
    parsed.map_or((1, 0, 0), |(n, c)| (0, n, c))
}

#[cfg(test)]
mod tests {
    use super::super::org_model::fixtures::{member, owner, snapshot, team};
    use super::super::org_model::{RpcFail, Support};
    use super::super::orgchart::{layout, Zoom};
    use super::super::roster::{Row, OTHER_GROUP};
    use super::*;
    use crate::app::lifecycle::revive_session_tests::dummy_ts;
    use cm_daemon::host_id::HostId;
    use crossterm::event::KeyEvent;
    use serde_json::json;

    fn test_app() -> App {
        let tmp = tempfile::tempdir().unwrap();
        let _g = crate::test_support::home_lock();
        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", tmp.path()) };
        let app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        match prev {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        app
    }

    fn ws(id: &str) -> Workspace {
        Workspace {
            org: None,
            color: None,
            pinned: false,
            id: id.into(),
            name: id.into(),
            is_closed: false,
            is_cloud: false,
            repo_url: None,
            worktree_path: Some(format!("/wt/{id}").into()),
            main_repo_path: None,
            worker_vm: None,
            worker_zone: None,
            host_id: HostId::local(),
            sessions: vec![],
            tombstones: vec![],
        }
    }

    fn session(app: &mut App, wi: usize, n: u32, label: &str, task: Option<&str>) {
        let mut ts = dummy_ts(&format!("ts-{n:x}-0"), false, HostId::local());
        ts.label = label.into();
        ts.session_type = "claude".into();
        ts.task_id = task.map(str::to_owned);
        app.workspaces[wi].sessions.push(ts);
    }

    fn key(c: KeyCode) -> CrosstermEvent {
        CrosstermEvent::Key(KeyEvent::new(c, KeyModifiers::NONE))
    }

    fn screen(app: &mut App, w: u16, h: u16) -> String {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn f6_and_team_attach_duplicate_uids_by_daemon_identity() {
        let mut app = test_app();
        app.workspaces = vec![ws("main-a"), ws("main-b"), ws("helper-a"), ws("helper-b")];
        for (wi, n, host) in [(0, 0x10, "h1"), (1, 0x10, "h2"), (2, 0x20, "h1"), (3, 0x20, "h2")] {
            session(&mut app, wi, n, &format!("row-{wi}"), None);
            app.workspaces[wi].sessions[0].host_id = HostId::new(host);
        }
        let mut a = member("a", "A", Some("mem-owner"), None, Some("ts-10-0"));
        let mut b = member("b", "B", Some("mem-owner"), None, Some("ts-10-0"));
        b["main"]["daemon_id"] = json!("d2");
        a["assistants"] = json!([{"daemon_id":"d1", "session_uid":"ts-20-0", "acting_as":"assistant"}]);
        b["assistants"] = json!([{"daemon_id":"d2", "session_uid":"ts-20-0", "acting_as":"assistant"}]);
        let mut value = snapshot(1, vec![owner(), a, b], vec![]);
        value["host_daemons"] = json!({"h1":"d1", "h2":"d2"});
        app.org.accept(value);
        let snap = app.org_live().unwrap();
        let attachments = app.session_attachments(snap);
        assert_eq!(attachments.for_session(snap, &app.workspaces[2].sessions[0]).unwrap().0, Attach::Member("a".into()));
        assert_eq!(attachments.for_session(snap, &app.workspaces[3].sessions[0]).unwrap().0, Attach::Member("b".into()));
        let chart = app.org_model(false);
        assert_eq!(node(&chart, "member:a").sessions[0].wi, 0);
        assert_eq!(node(&chart, "member:b").sessions[0].wi, 1);
        assert_eq!(node(&chart, "member:a").card.as_ref().unwrap().folded, vec![(2, 0)]);
        assert_eq!(node(&chart, "member:b").card.as_ref().unwrap().folded, vec![(3, 0)]);
        let rows = app.visual_items_team_unfolded();
        for wi in 0..4 { assert_eq!(rows.iter().filter(|row| **row == VisualItem::Session(wi, 0)).count(), 1); }
    }

    /// Swarm (lead ep, with an assistant) ⊃ Items (lead items); orgchart and
    /// a matrix member on Swarm; a vacant member and orgchart as a guest on
    /// Items; a leadless standby team; one session no member claims.
    fn team_app() -> App {
        let mut app = test_app();
        app.workspaces = vec![ws("w-ep"), ws("w-oc"), ws("w-items"), ws("w-loose")];
        session(&mut app, 0, 0x10, "ep-main", None);
        session(&mut app, 0, 0x11, "ep-helper", None);
        app.workspaces[0].sessions[1].org = json!({"member_id":"m1", "acting_as":"assistant"}).as_object().cloned();
        session(&mut app, 1, 0x20, "orgchart", None);
        session(&mut app, 2, 0x30, "items-lead", None);
        session(&mut app, 3, 0x90, "stray", Some("loose"));
        app.tasks = vec![TaskEntry {
            task_id: Some("loose".into()),
            name: "Loose work".into(),
            api_status: TaskStatus::Running,
            repo_url: None,
            prompt: None,
            wip_branch: None,
            session_id: None,
            blocked_at: None,
            is_cloud: false,
            is_continuous: false,
            workspace_id: None,
            project: None,
            parent_task_id: None,
            worktree_mode: WorktreeMode::Inherit,
            metadata: None,
        }];
        let mut matrix = member("m4", "matrix", Some("m3"), Some("t1"), None);
        matrix["status"] = json!("active");
        let mut vacant = member("m5", "hole", Some("m3"), Some("t2"), None);
        vacant["status"] = json!("vacant");
        let mut oc = member("m2", "orgchart", Some("m1"), Some("t1"), Some("ts-20-0"));
        oc["focus_pinned"] = json!("org model TUI");
        let mut old = team("t3", "Old", None, None, &[]);
        old["status"] = json!("standby");
        app.org.accept(snapshot(
            3,
            vec![owner(), member("m1", "ep", Some("mem-owner"), Some("t1"), Some("ts-10-0")), oc, member("m3", "items", Some("m1"), Some("t2"), Some("ts-30-0")), matrix, vacant],
            vec![
                team("t1", "Swarm", None, Some("m1"), &[("m1", "primary"), ("m2", "primary"), ("m4", "primary")]),
                team("t2", "Items", Some("t1"), Some("m3"), &[("m3", "primary"), ("m5", "primary"), ("m2", "guest")]),
                old,
            ],
        ));
        app
    }

    fn node<'a>(m: &'a ChartModel, key: &str) -> &'a ChartNode {
        &m.nodes[m.find(key).unwrap_or_else(|| panic!("no {key}"))]
    }

    #[test]
    fn teams_and_managers_shape_the_chart() {
        let app = team_app();
        let m = app.org_model(false);
        let keys: Vec<&str> = m.preorder(&HashSet::new()).into_iter().map(|i| m.nodes[i].key.as_str()).collect();
        // Teams sort by title (Old, Swarm); a team's leaf members stack first.
        assert_eq!(keys, ["owner", "team:t3", "team:t1", "member:m4", "member:m2", "team:t2", "member:m5", "guest:t2:m2", "org:owner-sessions", "task:loose"]);
        // The lead sits on top of its team box, with its assistant folded.
        let swarm = node(&m, "team:t1");
        assert_eq!(swarm.sessions.iter().map(|s| s.uid.as_str()).collect::<Vec<_>>(), ["ts-10-0"]);
        assert!(swarm.sessions[0].lead);
        let card = swarm.card.as_ref().unwrap();
        assert_eq!(card.top[0].0, "ep \u{00b7} ep title");
        assert_eq!(card.folded.len(), 1);
        // A manager in another team: a dotted marker.
        let matrix = node(&m, "member:m4").card.clone().unwrap();
        assert_eq!(matrix.matrix.as_deref(), Some("items"));
        assert!(matrix.top.iter().any(|(t, _)| t == "\u{22ef} reports to items"));
        // orgchart's manager is Swarm's lead: no marker.
        assert!(node(&m, "member:m2").card.as_ref().unwrap().matrix.is_none());
        assert_eq!(node(&m, "member:m2").sessions[0].uid, "ts-20-0");
        // Vacant: an empty box naming the stand-in (the manager here).
        let hole = node(&m, "member:m5");
        assert!(hole.sessions.is_empty() && hole.title.starts_with(symbols::VACANT));
        assert!(hole.card.as_ref().unwrap().top.iter().any(|(t, _)| t.contains("stand-in items")));
        // A guest box in the visited team.
        assert!(node(&m, "guest:t2:m2").card.as_ref().unwrap().guest);
        // Standby, leadless: greyed, with Owner standing in.
        let old = node(&m, "team:t3").card.clone().unwrap();
        assert!(old.greyed);
        assert!(old.top.iter().any(|(t, _)| t == "no lead \u{00b7} stand-in Owner"));
        // A session Owner started that reaches no member: Owner's sessions, by task.
        assert_eq!(node(&m, "task:loose").sessions[0].uid, "ts-90-0");
        assert_eq!(node(&m, OWNER_SESSIONS_KEY).title, OWNER_SESSIONS_LABEL);
        assert!(m.find(UNASSIGNED_KEY).is_none());
    }

    /// Real v556 shape: sibling teams led by a manager and report, with
    /// the report's own reports running on a second daemon/host.
    #[test]
    fn cross_host_team_lead_and_reports_are_drawn_and_searchable() {
        let mut app = test_app();
        app.workspaces = vec![ws("old"), ws("f")];
        app.workspaces[1].host_id = HostId("f".into());
        session(&mut app, 0, 0x10, "F-Plan-Lead", Some("shared"));
        let mut people = vec![
            owner(),
            member("ep", "execution-policy", Some("mem-owner"), Some("ep-team"), None),
            member("rp", "relperf-lead", Some("ep"), None, None),
            member("fl", "f-lead", Some("rp"), None, Some("ts-10-0")),
        ];
        for i in 0..11u32 {
            let uid = format!("ts-{:x}-0", 0x20 + i);
            session(&mut app, 1, 0x20 + i, &format!("F-worker-{i}"), Some("shared"));
            app.workspaces[1].sessions[i as usize].host_id = HostId("f".into());
            let mut m = member(&format!("child-{i}"), &format!("cf-{i}"), Some("fl"), None, Some(&uid));
            m["main"]["daemon_id"] = json!("f-daemon");
            people.push(m);
        }
        app.org.accept(snapshot(556, people, vec![
            team("ep-team", "Execution Pipeline", None, Some("ep"), &[]),
            team("reliability", "Prod Reliability & Perf", Some("ep-team"), Some("rp"), &[]),
            team("f-team", "Trader event loop & data plane", Some("ep-team"), Some("fl"), &[]),
        ]));
        let chart = app.org_model(false);
        let f = chart.find("team:f-team").unwrap();
        assert_eq!(chart.nodes[f].parent, chart.find("team:ep-team"));
        let reference = chart.find("report-link:fl").unwrap();
        assert_eq!(chart.nodes[reference].parent, chart.find("team:reliability"));
        assert_eq!(chart.nodes[reference].card.as_ref().unwrap().link_to.as_deref(), Some("team:f-team"));
        assert_eq!(chart.nodes[f].sessions[0].uid, "ts-10-0");
        for i in 0..11u32 {
            let child = chart.find(&format!("member:child-{i}")).unwrap();
            assert_eq!(chart.nodes[child].parent, Some(f));
            assert_eq!(chart.nodes[child].sessions[0].uid, format!("ts-{:x}-0", 0x20+i));
        }
        app.handle_event(&key(KeyCode::F(6)));
        app.orgchart.focus = Some("report-link:fl".into());
        app.handle_event(&key(KeyCode::Enter));
        let chart = app.org_model(false);
        assert_eq!(chart.nodes[app.orgchart_focus(&chart)].key, "team:f-team");
        app.handle_event(&key(KeyCode::Char('/')));
        for c in "f-lead".chars() { app.handle_event(&key(KeyCode::Char(c))); }
        app.handle_event(&key(KeyCode::Enter));
        let chart = app.org_model(false);
        let found = &chart.nodes[app.orgchart_focus(&chart)];
        assert!(found.key == "team:f-team" || found.key == "report-link:fl");
        // Even when the remote host's workspaces have not arrived, the org
        // snapshot itself retains every member box and its reporting line.
        app.workspaces.pop();
        let chart = app.org_model(false);
        for i in 0..11u32 {
            assert!(chart.find(&format!("member:child-{i}")).is_some());
        }
    }

    #[test]
    fn a_vacant_lead_draws_like_a_vacant_member() {
        let mut app = team_app();
        let mut snap = app.org.snapshot.clone().unwrap();
        snap.members.iter_mut().find(|x| x.id == "m3").unwrap().status = "vacant".into();
        app.org.snapshot = Some(snap);
        let m = app.org_model(false);
        let items = node(&m, "team:t2");
        assert!(items.sessions.is_empty(), "{:?}", items.sessions);
        assert!(items.card.as_ref().unwrap().top.iter().any(|(t, _)| t.starts_with(&format!("{} vacant", symbols::VACANT))));
    }

    #[test]
    fn epic_chips_come_from_board_groups() {
        let mut app = team_app();
        app.orgchart.boards.groups.insert(
            "swarm".into(),
            vec![
                json!({"id": "g1", "name": "S3 epics", "kind": "epic", "epic_status": "active", "team_id": "t1", "closed_at": null}),
                json!({"id": "g2", "name": "Done one", "kind": "epic", "epic_status": "done", "team_id": "t1"}),
                json!({"id": "g3", "name": "Heading", "kind": "heading", "team_id": "t1"}),
            ],
        );
        let m = app.org_model(false);
        let bottom = &node(&m, "team:t1").card.as_ref().unwrap().bottom;
        assert_eq!(bottom.len(), 1);
        assert_eq!(bottom[0].0, format!("{} S3 epics", symbols::EPIC));
    }

    #[test]
    fn cards_render_lead_line_assistants_markers_and_greyed_teams() {
        let mut app = team_app();
        app.handle_event(&key(KeyCode::F(6)));
        let s = screen(&mut app, 220, 50);
        for want in ["Swarm", "ep \u{00b7} ep title", "+1 assistant", "\u{22ef} reports to items", "\u{2205} vacant", "\u{22b9} orgchart", "guest \u{00b7} from Swarm", "standby", "Owner's sessions", "a assistants"] {
            assert!(s.contains(want), "missing {want:?}:\n{s}");
        }
    }

    #[test]
    fn a_expands_and_folds_assistants() {
        let mut app = team_app();
        app.cursor = Cursor::Session(0, 0);
        app.handle_event(&key(KeyCode::F(6)));
        let m = app.org_model(false);
        assert_eq!(m.nodes[app.orgchart_focus(&m)].key, "team:t1");
        app.handle_event(&key(KeyCode::Char('a')));
        let m = app.org_model(false);
        let swarm = node(&m, "team:t1");
        assert_eq!(swarm.sessions.len(), 2);
        assert!(swarm.card.as_ref().unwrap().folded.is_empty());
        app.handle_event(&key(KeyCode::Char('a')));
        assert_eq!(node(&app.org_model(false), "team:t1").sessions.len(), 1);
    }

    #[test]
    fn opening_on_a_folded_assistant_expands_its_member() {
        let mut app = team_app();
        app.cursor = Cursor::Session(0, 1); // ep-helper
        app.handle_event(&key(KeyCode::F(6)));
        let m = app.org_model(false);
        assert_eq!(app.orgchart_focused_session(&m).unwrap().uid, "ts-11-0");
    }

    #[test]
    fn info_pane_shows_member_facts_and_items() {
        let mut app = team_app();
        app.cursor = Cursor::Session(1, 0); // orgchart
        app.handle_event(&key(KeyCode::F(6)));
        app.orgchart.boards.items.insert("swarm".into(), vec![json!({"n": 15, "status": "active", "title": "Org model TUI", "holders": [{"session_uid": "ts-20-0"}]})]);
        // This mirrors org_db._detail + org_profiles.projection/evidence_row:
        // authored strings and lists are wrapped in untrusted_text.
        app.org.member_details.insert("m2".into(), json!({
            "member": {"id":"m2", "mandate":"new detail mandate", "focus":{"untrusted_text":["workspace filter"]}},
            "worked_on": [{"kind":"item_event", "title": {"untrusted_text":"workspace filter\u{1b}[31m"}}],
            "reviewed": [{"kind":"review", "title": {"untrusted_text":"F6 pane"}}],
            "owns_now": [{"type":"item", "title": {"untrusted_text":"org model TUI"}, "job":{"untrusted_text":"ship it"}}],
            "may_decide": [{"type":"gate_grant", "gate": {"untrusted_text":"release"}}],
            "mandate_stale": true,
            "focus": {"untrusted_text":["workspace filter", "review"]}
        }));
        let m = app.org_model(false);
        let text: Vec<String> = app.orgchart_info_lines(&m, app.orgchart_focus(&m), 70).iter().map(|l| l.to_string()).collect();
        let joined = text.join("\n");
        for want in ["orgchart \u{00b7} orgchart title", "team     Swarm", "manager  ep", "guest in Items", "mandate  new detail mandate (stale)", "focus    workspace filter", "worked on", "workspace filter", "reviewed", "F6 pane", "owns now", "org model TUI", "ship it", "may decide", "release", "Current items (1)", "swarm #15", "engine"] {
            assert!(joined.contains(want), "missing {want:?}:\n{joined}");
        }
        // The session's own items aren't listed a second time.
        assert!(!joined.contains("Board items"), "{joined}");
        assert!(!joined.contains('\u{1b}'), "control characters must not reach the terminal");
    }

    #[test]
    fn who_results_highlight_matching_member_cards() {
        let mut app = team_app();
        app.org.topic_members.insert("m2".into());
        let chart = app.org_model(false);
        assert!(node(&chart, "member:m2").card.as_ref().is_some_and(|card| card.topic_match));
        assert!(!node(&chart, "member:m4").card.as_ref().is_some_and(|card| card.topic_match));
        app.org.topic_members.clear();
        app.org.topic_members.insert("m1".into());
        let chart = app.org_model(false);
        assert!(node(&chart, "team:t1").card.as_ref().unwrap().topic_match);
        assert!(!node(&chart, "member:m2").card.as_ref().unwrap().topic_match);
    }

    #[test]
    fn projection_text_handles_wrapped_lists_and_bounds_hostile_text() {
        assert_eq!(projection_text(&json!({"untrusted_text":["first\u{1b}X", "second\nline"]})).as_deref(), Some("firstX; secondline"));
        assert_eq!(projection_text(&json!({"untrusted_text":"a".repeat(900)})).unwrap().chars().count(), 400);
    }

    #[test]
    fn closing_chart_clears_topic_and_drops_inflight_search() {
        let mut app = team_app();
        app.handle_event(&key(KeyCode::F(6)));
        app.org.topic_members.insert("m2".into());
        let (tx, rx) = std::sync::mpsc::channel();
        app.org.topic_rx = Some((0, rx));
        app.handle_event(&key(KeyCode::Esc));
        assert!(!app.orgchart.visible && app.org.topic_members.is_empty() && app.org.topic_rx.is_none());
        assert!(tx.send(Ok(json!({"members":[{"member":"m2"}]}))).is_err());
    }

    #[test]
    fn old_daemons_keep_the_task_chart() {
        let mut app = team_app();
        app.org.fail(RpcFail { unsupported: true, message: "unknown method".into() });
        assert_eq!(app.org.support, Support::Off);
        let m = app.org_model(false);
        assert!(m.find("team:t1").is_none());
        assert!(m.find("task:loose").is_some(), "today's chart");
        let s = screen(&mut { app.handle_event(&key(KeyCode::F(6))); app }, 200, 40);
        assert!(!s.contains("R roster"), "{s}");
    }

    #[test]
    fn org_polls_only_while_a_screen_needs_it() {
        let mut app = team_app();
        assert!(!app.org_wanted());
        app.handle_event(&key(KeyCode::F(6)));
        assert!(app.org_wanted());
        app.handle_event(&key(KeyCode::Esc));
        assert!(!app.org_wanted());
    }

    #[test]
    fn manager_cycles_and_missing_teams_terminate_under_owner() {
        let mut app = test_app();
        app.org.accept(snapshot(1, vec![owner(), member("a", "a", Some("b"), None, None), member("b", "b", Some("a"), None, None), member("c", "c", Some("a"), Some("gone"), None)], vec![]));
        let m = app.org_model(false);
        for k in ["member:a", "member:b", "member:c"] {
            assert!(m.find(k).is_some(), "{k}");
        }
    }

    fn task(id: &str, parent: Option<&str>) -> TaskEntry {
        TaskEntry {
            task_id: Some(id.into()),
            name: id.to_owned(),
            api_status: TaskStatus::Running,
            repo_url: None,
            prompt: None,
            wip_branch: None,
            session_id: None,
            blocked_at: None,
            is_cloud: false,
            is_continuous: false,
            workspace_id: None,
            project: None,
            parent_task_id: parent.map(str::to_owned),
            worktree_mode: WorktreeMode::Inherit,
            metadata: None,
        }
    }

    fn spawned_by(app: &mut App, wi: usize, by: &str) {
        app.workspaces[wi].sessions.last_mut().unwrap().managed_by_uid = Some(by.into());
    }

    /// EP leads Swarm (coordinator task `coord`); beta is a member. Each
    /// session sits in a workspace of its own (an ephemeral worktree), so
    /// only the spawner and task chains can place it.
    fn attach_app() -> App {
        let mut app = test_app();
        app.workspaces = ["w-ep", "w-asst", "w-sub", "w-task", "w-coord", "w-own", "w-orph", "w-beta", "w-stamp"].map(ws).into();
        session(&mut app, 0, 0x10, "ep-main", Some("ep-task"));
        session(&mut app, 1, 0x20, "ep-assistant", None);
        spawned_by(&mut app, 1, "ts-10-0");
        session(&mut app, 2, 0x21, "sub-worker", None);
        spawned_by(&mut app, 2, "ts-20-0");
        session(&mut app, 3, 0x30, "via-task", Some("deep"));
        session(&mut app, 4, 0x31, "via-coord", Some("under-coord"));
        for wi in [3, 4] { app.workspaces[wi].sessions[0].org = json!({"member_id":"m1", "acting_as":"assistant"}).as_object().cloned(); }
        session(&mut app, 5, 0x40, "owner-shell", Some("owner-thing"));
        session(&mut app, 6, 0x50, "orphan", None);
        spawned_by(&mut app, 6, "ts-gone-0");
        session(&mut app, 7, 0x70, "beta-main", None);
        session(&mut app, 8, 0x60, "stamped", None);
        app.workspaces[8].sessions[0].org = serde_json::json!({"member_id": "m2", "acting_as": "assistant"}).as_object().cloned();
        app.tasks = vec![task("coord", None), task("ep-task", Some("coord")), task("mid", Some("ep-task")), task("deep", Some("mid")), task("under-coord", Some("coord")), task("owner-thing", None)];
        let mut swarm = team("t1", "Swarm", None, Some("m1"), &[("m1", "primary"), ("m2", "primary")]);
        swarm["coordinator_task_id"] = json!("coord");
        app.org.accept(snapshot(4, vec![owner(), member("m1", "ep", Some("mem-owner"), Some("t1"), Some("ts-10-0")), member("m2", "beta", Some("m1"), Some("t1"), Some("ts-70-0"))], vec![swarm]));
        app
    }

    fn uids(app: &App, folded: &[(usize, usize)]) -> Vec<String> {
        folded.iter().map(|&(wi, si)| app.workspaces[wi].sessions[si].uid.clone()).collect()
    }

    #[test]
    fn sessions_go_under_their_member_by_spawner_task_chain_and_stamp() {
        let app = attach_app();
        let attached = app.session_attachments(app.org_live().unwrap());
        // EP → its assistant → the assistant's sub-worker, each in its own
        // ephemeral worktree: all EP's.
        assert_eq!(attached["ts-20-0"], (Attach::Member("m1".into()), Via::Spawned("ts-10-0".into())));
        assert_eq!(attached["ts-21-0"], (Attach::Member("m1".into()), Via::Spawned("ts-20-0".into())));
        // Through the task chain: deep → mid → ep-task, EP's main's task.
        assert_eq!(attached["ts-30-0"], (Attach::Member("m1".into()), Via::Stamp));
        // Up to the team's coordinator task: the team.
        assert_eq!(attached["ts-31-0"], (Attach::Member("m1".into()), Via::Stamp));
        // The daemon's member stamp wins.
        assert_eq!(attached["ts-60-0"], (Attach::Member("m2".into()), Via::Stamp));
        // Mains, Owner's own and orphans have no attachment.
        for uid in ["ts-10-0", "ts-70-0", "ts-40-0", "ts-50-0"] {
            assert!(!attached.contains_key(uid), "{uid}");
        }

        let m = app.org_model(false);
        let swarm = node(&m, "team:t1");
        let card = swarm.card.as_ref().unwrap();
        assert_eq!(swarm.sessions.iter().map(|s| s.uid.as_str()).collect::<Vec<_>>(), ["ts-10-0"]);
        assert_eq!(uids(&app, &card.folded), ["ts-20-0", "ts-21-0", "ts-30-0", "ts-31-0"]);
        assert_eq!(card.via["ts-21-0"], "spawned by ep-assistant");
        assert_eq!(card.via["ts-30-0"], "member stamp");
        assert_eq!(uids(&app, &node(&m, "member:m2").card.as_ref().unwrap().folded), ["ts-60-0"]);
        // Owner's own session, and the one orphan.
        let own = node(&m, OWNER_SESSIONS_KEY);
        assert_eq!(m.nodes[own.children[0]].sessions[0].uid, "ts-40-0");
        let orphans = node(&m, UNASSIGNED_KEY);
        assert_eq!(m.nodes[orphans.children[0]].sessions[0].uid, "ts-50-0");
    }

    #[test]
    fn the_stamp_wins_over_the_spawner_and_a_main_stamp_is_never_an_assistant() {
        let mut app = attach_app();
        // Spawned by EP's main, but stamped as beta's assistant: beta's.
        app.workspaces.push(ws("w-x"));
        session(&mut app, 9, 0x90, "stamped-beta", None);
        spawned_by(&mut app, 9, "ts-10-0");
        app.workspaces[9].sessions[0].org = json!({"member_id": "m2", "acting_as": "assistant"}).as_object().cloned();
        // Stamped as beta's main (the snapshot names another): a main, and
        // what it spawns is beta's too.
        app.workspaces.push(ws("w-y"));
        session(&mut app, 10, 0x91, "beta-main-2", None);
        spawned_by(&mut app, 10, "ts-10-0");
        app.workspaces[10].sessions[0].org = json!({"member_id": "m2", "acting_as": "main"}).as_object().cloned();
        app.workspaces.push(ws("w-z"));
        session(&mut app, 11, 0x92, "under-beta-main-2", None);
        spawned_by(&mut app, 11, "ts-91-0");
        let attached = app.session_attachments(app.org_live().unwrap());
        assert_eq!(attached["ts-90-0"], (Attach::Member("m2".into()), Via::Stamp));
        assert_eq!(attached["ts-91-0"], (Attach::Member("m2".into()), Via::Main));
        assert_eq!(attached["ts-92-0"], (Attach::Member("m2".into()), Via::Spawned("ts-91-0".into())));
        let m = app.org_model(false);
        let beta = node(&m, "member:m2");
        assert!(beta.sessions.iter().any(|s| s.uid == "ts-91-0"), "drawn as a session line");
        assert_eq!(uids(&app, &beta.card.as_ref().unwrap().folded), ["ts-60-0", "ts-90-0", "ts-92-0"], "never folded as an assistant");
    }

    #[test]
    fn unstamped_agent_does_not_inherit_a_task_or_workspace() {
        let mut app = attach_app();
        app.workspaces[3].sessions[0].org = None;
        session(&mut app, 0, 0x99, "unstamped in home", Some("ep-task"));
        let attached = app.session_attachments(app.org_live().unwrap());
        assert!(!attached.contains_key("ts-30-0"));
        assert!(!attached.contains_key("ts-99-0"));
    }

    #[test]
    fn placement_is_the_same_every_rebuild() {
        let mut app = attach_app();
        // Both mains on one task: the via-task session goes to the more
        // senior member (EP, beta's manager), every time; between peers, the
        // first by handle.
        app.workspaces[7].sessions[0].task_id = Some("ep-task".into());
        let first = app.compute_attachments(app.org_live().unwrap());
        assert_eq!(first["ts-30-0"].0, Attach::Member("m1".into()));
        for _ in 0..50 {
            *app.attach_cache.borrow_mut() = None;
            assert_eq!(*app.session_attachments(app.org_live().unwrap()), first);
        }
    }

    #[test]
    fn peers_sharing_a_task_resolve_by_handle_every_rebuild() {
        let mut app = attach_app();
        let mut snap = app.org.snapshot.clone().unwrap();
        // beta reports to Owner too: peers of EP.
        snap.members.iter_mut().find(|x| x.id == "m2").unwrap().manager_member_id = Some("mem-owner".into());
        app.org.snapshot = Some(snap);
        app.workspaces[7].sessions[0].task_id = Some("ep-task".into());
        for _ in 0..50 {
            *app.attach_cache.borrow_mut() = None;
            assert_eq!(app.session_attachments(app.org_live().unwrap())["ts-30-0"].0, Attach::Member("m1".into()), "stamp is independent of task");
        }
    }

    #[test]
    fn a_closed_spawner_workspace_still_links_the_chain() {
        let mut app = attach_app();
        app.workspaces[1].is_closed = true; // ep-assistant's checkout
        let attached = app.session_attachments(app.org_live().unwrap());
        assert_eq!(attached["ts-21-0"], (Attach::Member("m1".into()), Via::Spawned("ts-20-0".into())));
        let m = app.org_model(false);
        assert_eq!(uids(&app, &node(&m, "team:t1").card.as_ref().unwrap().folded), ["ts-21-0", "ts-30-0", "ts-31-0"], "the closed one isn't drawn");
        // Only the fixture's real orphan is Unassigned.
        let orphans = node(&m, UNASSIGNED_KEY);
        let unassigned: Vec<&str> = orphans.children.iter().flat_map(|&c| m.nodes[c].sessions.iter().map(|s| s.uid.as_str())).collect();
        assert_eq!(unassigned, ["ts-50-0"]);
    }

    #[test]
    fn attachments_are_cached_until_something_they_read_changes() {
        let mut app = attach_app();
        let a = app.session_attachments(app.org_live().unwrap());
        let b = app.session_attachments(app.org_live().unwrap());
        assert!(std::rc::Rc::ptr_eq(&a, &b));
        app.workspaces[3].sessions[0].org = None;
        let c = app.session_attachments(app.org_live().unwrap());
        assert!(!std::rc::Rc::ptr_eq(&a, &c));
        assert!(!c.contains_key("ts-30-0"));
    }

    #[test]
    fn ep_assistant_and_sub_worker_render_under_ep() {
        let mut app = attach_app();
        app.cursor = Cursor::Session(0, 0);
        app.handle_event(&key(KeyCode::F(6)));
        let s = screen(&mut app, 200, 50);
        assert!(s.contains("+4 assistants"), "{s}");
        app.handle_event(&key(KeyCode::Char('a')));
        let m = app.org_model(false);
        let swarm = node(&m, "team:t1");
        let shown: Vec<&str> = swarm.sessions.iter().map(|s| s.uid.as_str()).collect();
        assert_eq!(shown, ["ts-10-0", "ts-20-0", "ts-21-0", "ts-30-0", "ts-31-0"]);
        assert!(swarm.card.as_ref().unwrap().bottom.iter().all(|(t, _)| !t.contains("via the task tree")));
        let s = screen(&mut app, 200, 50);
        for want in ["ep-assistant", "sub-worker", "via-task"] {
            assert!(s.contains(want), "missing {want}:\n{s}");
        }
        // The info pane says how one got there.
        let i = m.find("team:t1").unwrap();
        app.orgchart.session = Some("ts-21-0".into());
        let info = app.orgchart_info_lines(&m, i, 60).iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n");
        assert!(info.contains("attached assistant, spawned by ep-assistant"), "{info}");
    }

    #[test]
    fn a_shown_shell_sits_in_its_members_box_outside_the_count() {
        let mut app = attach_app();
        let mut sh = dummy_ts("ts-80-0", false, HostId::local());
        sh.label = "ep shell".into();
        sh.session_type = "bash".into();
        app.workspaces[0].sessions.push(sh);
        let m = app.org_model(true);
        let swarm = node(&m, "team:t1");
        assert_eq!(swarm.sessions.iter().map(|s| s.uid.as_str()).collect::<Vec<_>>(), ["ts-10-0", "ts-80-0"]);
        assert_eq!(swarm.card.as_ref().unwrap().folded.len(), 4, "the shell isn't an assistant");
        // Hidden by default (no `b`).
        assert!(app.org_model(false).find_session("ts-80-0").is_none());
    }

    #[test]
    fn a_wide_fan_out_stacks_vertically() {
        let mut app = attach_app();
        // Eight more sessions Owner started, each on its own task.
        for n in 0..8u32 {
            let id = format!("own-{n}");
            app.tasks.push(task(&id, None));
            app.workspaces.push(ws(&format!("w-own-{n}")));
            let wi = app.workspaces.len() - 1;
            session(&mut app, wi, 0x100 + n, &format!("own {n}"), Some(&id));
        }
        let m = app.org_model(false);
        let own = m.find(OWNER_SESSIONS_KEY).unwrap();
        assert!(m.nodes[own].leader, "more than {STACK_AT} leaves stack");
        let lay = layout(&m, Zoom::FULL, &HashSet::new());
        let xs: HashSet<i32> = m.nodes[own].children.iter().map(|c| lay.boxes[c].x).collect();
        assert_eq!(xs.len(), 1, "one column");
        // A small fan-out stays side by side.
        let orphans = m.find(UNASSIGNED_KEY).unwrap();
        assert!(!m.nodes[orphans].leader);
    }

    /// Today's shape: 3 teams with leads, 45 members, ~100 live sessions,
    /// each lane with a couple of spawned helpers in their own worktrees.
    fn full_app() -> App {
        let mut app = test_app();
        let mut members = vec![owner()];
        let mut teams = Vec::new();
        let mut n = 0x1000u32;
        for t in 0..3 {
            let tid = format!("t{t}");
            let coord = format!("coord-{t}");
            app.tasks.push(task(&coord, None));
            let mut roles = Vec::new();
            for k in 0..15 {
                let mid = format!("m{t}-{k}");
                let mtask = format!("lane-{t}-{k}");
                app.tasks.push(task(&mtask, Some(&coord)));
                app.workspaces.push(ws(&format!("w-{mid}")));
                let wi = app.workspaces.len() - 1;
                let main = n;
                session(&mut app, wi, main, &format!("{mid} main"), Some(&mtask));
                n += 1;
                for h in 0..1 + (k % 2) {
                    app.workspaces.push(ws(&format!("w-{mid}-h{h}")));
                    let hw = app.workspaces.len() - 1;
                    session(&mut app, hw, n, &format!("{mid} helper {h}"), None);
                    spawned_by(&mut app, hw, &format!("ts-{main:x}-0"));
                    n += 1;
                }
                let manager = if k == 0 { "mem-owner".to_owned() } else { format!("m{t}-0") };
                members.push(member(&mid, &mid, Some(&manager), Some(&tid), Some(&format!("ts-{main:x}-0"))));
                roles.push((mid, "primary"));
            }
            let roles_ref: Vec<(&str, &str)> = roles.iter().map(|(a, b)| (a.as_str(), *b)).collect();
            let mut tm = team(&tid, &format!("Team {t}"), None, Some(&format!("m{t}-0")), &roles_ref);
            tm["coordinator_task_id"] = json!(coord);
            teams.push(tm);
        }
        app.org.accept(snapshot(9, members, teams));
        app
    }

    /// Owner's reported F-Lead scale: 202 planning tasks (168 running), a
    /// depth-three task topology, and 107 live sessions attached to one lead.
    /// This fixture drives the real Team/F6/sidebar draw and input paths.
    fn large_group_app() -> App {
        let mut app = test_app();
        app.workspaces = vec![ws("f-root"), ws("f-aux-a"), ws("f-aux-b")];
        for workspace in &mut app.workspaces {
            workspace.host_id = HostId::new("f-sessions");
        }
        for i in 0..202u32 {
            let id = format!("f-task-{i}");
            let parent = match i {
                0 => None,
                1..=168 => Some("f-task-0".to_owned()),
                _ => Some("f-task-1".to_owned()),
            };
            let mut t = task(&id, parent.as_deref());
            t.api_status = if i < 168 { TaskStatus::Running } else { TaskStatus::Backlog };
            t.workspace_id = Some("f-root".into());
            app.tasks.push(t);
        }
        let main_uid = "ts-500-0";
        for i in 0..107u32 {
            let wi = match i % 3 {
                0 => 0,
                1 => 1,
                _ => 2,
            };
            let task_id = format!("f-task-{}", i % 50);
            session(&mut app, wi, 0x500 + i, &format!("F-Lead session {i:03}"), Some(&task_id));
            if i > 0 {
                spawned_by(&mut app, wi, main_uid);
            }
        }
        let lead = member("f-lead", "F-Lead", Some("mem-owner"), Some("f-team"), Some(main_uid));
        let f_team = team("f-team", "F-Lead", None, Some("f-lead"), &[("f-lead", "primary")]);
        app.org.accept(snapshot(202, vec![owner(), lead], vec![f_team]));
        app
    }

    #[test]
    fn a_full_roster_puts_every_worker_under_its_leader_and_stays_narrow() {
        let mut app = full_app();
        let live = app.workspaces.iter().map(|w| w.sessions.len()).sum::<usize>();
        assert!(live >= 100, "{live}");
        let m = app.org_model(false);
        assert!(m.find(UNASSIGNED_KEY).is_none() && m.find(OWNER_SESSIONS_KEY).is_none(), "every session has a place");
        // Every helper is folded under its lane member.
        let folded: usize = m.nodes.iter().filter_map(|n| n.card.as_ref()).map(|c| c.folded.len()).sum();
        assert_eq!(folded, live - 45);
        let lay = layout(&m, Zoom::FULL, &HashSet::new());
        // Three team columns side by side (and Owner), nothing wider.
        let box_w = lay.boxes.values().map(|p| p.w).max().unwrap();
        assert!(lay.width <= 4 * (box_w + 4), "width {} for boxes {box_w} wide", lay.width);
        if std::env::var_os("CM_ORGCHART_DUMP").is_some() {
            println!("AFTER width={} height={}", lay.width, lay.height);
            app.handle_event(&key(KeyCode::F(6)));
            println!("{}", screen(&mut app, 160, 60));
        }
    }

    #[test]
    fn roster_lists_assistants_by_member_and_only_p_promotes_them() {
        let mut app = attach_app();
        for ws in &mut app.workspaces {
            for ts in &mut ws.sessions {
                ts.host_id = HostId::new("sessions");
            }
        }
        app.open_roster();
        app.roster_accept("load", Ok(json!({"proposals": [], "declined": [], "last_applied_at": null})));
        let rows = app.roster_rows();
        // Folded groups: EP's assistants, beta's, then the two that reach no member.
        assert_eq!(rows, [Row::Group("assistants:m2".into()), Row::Group("assistants:m1".into()), Row::Group(OTHER_GROUP.into())]);
        let len = |k: &str| app.roster_all_rows().iter().filter(|r| matches!(r, Row::Adopt { of, .. } if of.as_deref() == Some(k))).count();
        assert_eq!(len("m1"), 4);
        assert_eq!(len("m2"), 1);
        assert_eq!(app.roster_all_rows().iter().filter(|r| matches!(r, Row::Adopt { of: None, .. })).count(), 2);
        // Open EP's group: y doesn't mark an assistant, p does, and Y
        // (approve all clean proposals) leaves it alone.
        let at = rows.iter().position(|r| *r == Row::Group("assistants:m1".into())).unwrap();
        app.roster.cursor = at;
        app.handle_event(&key(KeyCode::Char(' ')));
        app.roster.cursor = at + 1;
        app.handle_event(&key(KeyCode::Char('y')));
        app.handle_event(&key(KeyCode::Char('Y')));
        assert!(app.roster.edits.values().all(|e| e.approve.is_none()));
        app.handle_event(&key(KeyCode::Char('p')));
        let row = app.roster_rows()[at + 1].clone();
        assert_eq!(app.roster.edits[&format!("adopt:{}", match &row { Row::Adopt { uid, .. } => uid.clone(), _ => unreachable!() })].approve, Some(true));
        // A promoted assistant reports to its member.
        assert_eq!(app.roster_adopt_params(&row, "rid")["manager"], "m1");
    }

    /// Frame cost on the full shape (CM_ORGCHART_BENCH=1 prints it): F6,
    /// the Team sidebar and the roster with every group open.
    #[test]
    fn frame_cost_on_the_full_shape() {
        let mut app = full_app();
        let frames = 20;
        let time = |app: &mut App, what: &str| {
            let t = Instant::now();
            for _ in 0..frames {
                screen(app, 160, 60);
            }
            let ms = t.elapsed().as_secs_f64() * 1000.0 / frames as f64;
            if std::env::var_os("CM_ORGCHART_BENCH").is_some() {
                println!("BENCH {what}: {ms:.2} ms/frame");
            }
        };
        app.handle_event(&key(KeyCode::F(6)));
        time(&mut app, "F6");
        app.handle_event(&key(KeyCode::Esc));
        app.sidebar_view = SidebarView::Team;
        time(&mut app, "team sidebar");
        app.open_roster();
        app.roster_accept("load", Ok(json!({"proposals": [], "declined": [], "last_applied_at": null})));
        let groups: Vec<String> = app.roster_rows().into_iter().filter_map(|r| match r { Row::Group(g) => Some(g), _ => None }).collect();
        assert!(groups.len() >= 45, "{}", groups.len());
        app.roster.open.extend(groups);
        time(&mut app, "roster");
    }

    #[test]
    fn large_group_baseline_real_paths() {
        let mut app = large_group_app();
        let task_count = app.tasks.len();
        let running = app.tasks.iter().filter(|t| t.api_status == TaskStatus::Running).count();
        let sessions = app.workspaces.iter().map(|w| w.sessions.len()).sum::<usize>();
        assert_eq!((task_count, running, sessions), (202, 168, 107));
        let frames = 20;
        let time = |app: &mut App, what: &str| {
            let t = Instant::now();
            for _ in 0..frames {
                screen(app, 160, 60);
            }
            let ms = t.elapsed().as_secs_f64() * 1000.0 / frames as f64;
            println!("BASELINE {what}: {ms:.3} ms/frame");
        };
        app.sidebar_view = SidebarView::Task;
        let cached_tree_ms = {
            let t = Instant::now();
            for _ in 0..frames {
                let _ = app.task_tree();
            }
            t.elapsed().as_secs_f64() * 1000.0 / frames as f64
        };
        let uncached_tree_ms = {
            let t = Instant::now();
            for _ in 0..frames {
                *app.task_tree_cache.borrow_mut() = Default::default();
                let _ = app.task_tree();
            }
            t.elapsed().as_secs_f64() * 1000.0 / frames as f64
        };
        println!("BASELINE task-tree cached: {cached_tree_ms:.3} ms; uncached: {uncached_tree_ms:.3} ms");
        let tree = app.task_tree_shared();
        let t = Instant::now();
        for _ in 0..frames { let _ = app.leader_marks(&tree.org); }
        println!("BASELINE leader-marks: {:.3} ms/frame", t.elapsed().as_secs_f64() * 1000.0 / frames as f64);
        let t = Instant::now();
        for _ in 0..frames { let _ = app.owner_leads(); }
        println!("BASELINE owner-leads: {:.3} ms/frame", t.elapsed().as_secs_f64() * 1000.0 / frames as f64);
        let list_ms = {
            let t = Instant::now();
            for _ in 0..frames {
                let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 60)).unwrap();
                terminal.draw(|frame| app.draw_session_list(frame, frame.area())).unwrap();
            }
            t.elapsed().as_secs_f64() * 1000.0 / frames as f64
        };
        println!("BASELINE session-list-only: {list_ms:.3} ms/frame");
        time(&mut app, "task-expanded");
        app.sidebar_view = SidebarView::Team;
        time(&mut app, "team-expanded");
        let team_items = app.visual_items();
        app.cursor = Cursor::Org("member:f-lead".into());
        let before = app.visual_items().len();
        let t = Instant::now();
        app.handle_event(&key(KeyCode::Char(' ')));
        let toggle_ms = t.elapsed().as_secs_f64() * 1000.0;
        let after = app.visual_items().len();
        println!("BASELINE team-fold-toggle: {toggle_ms:.3} ms; rows {before}->{after}; unfolded_rows={}", team_items.len());
        assert!(after < before, "folding F-Lead must hide its sessions");
        app.handle_event(&key(KeyCode::Char(' ')));
        assert_eq!(app.visual_items().len(), before, "unfold restores all rows");
        app.handle_event(&key(KeyCode::F(6)));
        time(&mut app, "F6-expanded");
    }

    #[test]
    fn large_group_cursor_scroll_fold_and_render_invariants() {
        let mut app = large_group_app();
        app.sidebar_view = SidebarView::Task;
        let expanded = app.visual_items();
        let session_rows = expanded.iter().filter(|v| matches!(v, VisualItem::Session(..))).count();
        let ws_rows: Vec<usize> = expanded.iter().filter_map(|v| match v { VisualItem::WorkspaceHeader(wi) => Some(*wi), _ => None }).collect();
        assert_eq!(session_rows, 107);
        assert_eq!(ws_rows.len(), 3, "one header per workspace, no task subheaders");
        let known_tasks: HashSet<String> = app.tasks.iter().filter_map(|t| t.task_id.clone()).collect();
        assert!(ws_rows.iter().flat_map(|wi| app.workspace_tasks(*wi)).all(|id| known_tasks.contains(&id)), "no phantom task IDs");
        assert!(expanded.windows(2).all(|rows| rows[0] != rows[1]), "no duplicate adjacent visual rows");

        app.cursor = Cursor::Workspace(0);
        let before = app.visual_items().len();
        let root_sessions = app
            .visual_items()
            .iter()
            .filter(|v| matches!(v, VisualItem::Session(wi, si) if *wi == 0 && app.workspaces[*wi].sessions[*si].task_id.as_deref() == Some("f-task-0")))
            .count();
        // Every workspace holds the root task f-task-0 (sessions i % 50 == 0
        // land on all three), so no block nests under another: there are
        // no task subheaders (2026-11-05), and the header has nothing to fold.
        assert!(app.task_tree().foldable.is_empty(), "no nested blocks to fold");
        app.handle_event(&CrosstermEvent::Key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)));
        let folded = app.visual_items();
        assert_eq!(folded.len(), before, "a header with nothing nested does not fold");
        assert_eq!(folded.iter().filter(|v| matches!(v, VisualItem::Session(wi, si) if *wi == 0 && app.workspaces[*wi].sessions[*si].task_id.as_deref() == Some("f-task-0"))).count(), root_sessions, "root sessions stay visible");
        assert!(app.folded_workspaces.is_empty());

        app.page_sidebar(1);
        assert!(matches!(app.cursor, Cursor::Session(..) | Cursor::Workspace(_)));
        app.page_sidebar(-1);
        assert!(app.sidebar_cursor_index(&app.visual_items()).is_some(), "cursor remains visible after paging");
        let narrow = screen(&mut app, 60, 12);
        assert_eq!(narrow.lines().count(), 12);
        assert!(narrow.lines().all(|line| line.chars().count() == 60), "narrow render clips safely");
    }
}
