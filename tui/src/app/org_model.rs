//! The org model as the TUI reads it (doc/org-model.md S2/S3).
//!
//! Members and teams come from the daemon's `org.snapshot` (the Operator
//! caller is Owner), local daemon first, then the other hosts, exactly like
//! `board.read`. The snapshot is polled with `since_version` only while a
//! screen that needs it is open (F6, the roster, the Team sub-view, the place
//! dialog); nothing polls it otherwise (no periodic full polls, CLAUDE.md).
//!
//! Every org and S3 feature sits behind a feature check: an old daemon
//! answers `UnknownMethod`, and a daemon in front of an old planning API
//! answers `unsupported` or a bare route-miss `Not Found`. Either turns the
//! feature off quietly and the screens fall back to today's views; an off
//! feature is asked again after `OFF_RETRY`.
use super::*;
use crate::client_session::DaemonRpcError;
use cm_daemon::control::protocol::ErrorCode;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::sync::{Arc, atomic::{AtomicU64, Ordering}};

/// While an org screen (F6, the roster, a dialog) is open.
const POLL: Duration = Duration::from_secs(5);
/// While only a background view (the Team sub-view, PoC chips) wants it.
const BACKGROUND_POLL: Duration = Duration::from_secs(15);
/// Polls send `since_version` and get `{unchanged}` back. Session links
/// (main, occupancy) can move without the org version, so the whole
/// snapshot is re-read this often, and whenever a screen opens.
pub(super) const FULL_READ: Duration = Duration::from_secs(300);
const ERROR_RETRY: Duration = Duration::from_secs(15);
const DETAIL_TTL: Duration = Duration::from_secs(60);
/// An unsupported feature is asked again this long after it was turned off.
pub(super) const OFF_RETRY: Duration = Duration::from_secs(300);

/// Whether the daemon and API behind it serve a feature.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Support {
    /// Not asked yet: screens draw today's views until the first answer.
    #[default]
    Unknown,
    On,
    Off,
}

/// A failed owner RPC: `unsupported` when every reachable daemon said the
/// method or its API route doesn't exist.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct RpcFail {
    pub unsupported: bool,
    pub message: String,
}

/// Whether `err` says the method (or the API route behind it) doesn't
/// exist, by error code: `UnknownMethod` from an old daemon, or from a new
/// one whose planning API lacks the routes (daemon/src/items/org.rs maps
/// that). Routes the daemon proxies without that mapping (the items lane's)
/// surface FastAPI's route miss as `NotFound` with its bare default detail,
/// which no structured `not_found` carries.
pub(super) fn is_unsupported(err: &anyhow::Error) -> bool {
    err.chain().any(|c| {
        c.downcast_ref::<DaemonRpcError>().is_some_and(|e| {
            e.code == ErrorCode::UnknownMethod || (e.code == ErrorCode::NotFound && e.message.trim() == "Not Found")
        })
    })
}

/// One owner RPC across the reachable daemons, local first; the first answer
/// wins. Blocking: call it on a worker thread.
pub(super) fn owner_rpc(targets: &[(String, PathBuf, String)], method: &str, params: &Value) -> Result<Value, RpcFail> {
    let mut errors = Vec::new();
    let mut unsupported = !targets.is_empty();
    for (host, socket, token) in targets {
        match crate::client_session::rpc_messaging_board(socket, token, method, params.clone()) {
            Ok(v) => return Ok(v),
            Err(e) => {
                unsupported &= is_unsupported(&e);
                errors.push(format!("{host}: {e}"));
            }
        }
    }
    let message = if errors.is_empty() { "No daemon is reachable".to_owned() } else { errors.join("; ") };
    Err(RpcFail { unsupported, message })
}

/// Read `org.snapshot` from every reachable host and merge each host's live
/// continuous projection into the shared static snapshot. The planning API is
/// central, but wake schedules and queues belong to the marker's host daemon.
pub(super) fn owner_org_snapshot(targets: &[(String, PathBuf, String)], params: &Value) -> Result<Value, RpcFail> {
    let mut errors = Vec::new();
    let mut unsupported = !targets.is_empty();
    let mut merged: Option<Value> = None;
    let mut host_daemons = serde_json::Map::new();
    for (host, socket, token) in targets {
        match crate::client_session::rpc_messaging_board(socket, token, "org.snapshot", params.clone()) {
            Ok(value) => {
                if let Some(daemon) = value.get("source_daemon_id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    host_daemons.insert(host.clone(), Value::String(daemon.to_owned()));
                }
                if value["unchanged"] == true {
                    continue;
                }
                if let Some(current) = merged.as_mut() {
                    merge_org_live_teams(current, &value, host);
                } else {
                    merged = Some(value);
                }
            }
            Err(e) => {
                unsupported &= is_unsupported(&e);
                errors.push(format!("{host}: {e}"));
            }
        }
    }
    if let Some(mut value) = merged {
        if let Some(object) = value.as_object_mut() {
            object.insert("host_daemons".into(), Value::Object(host_daemons));
        }
        return Ok(value);
    }
    let message = if errors.is_empty() { "No daemon is reachable".to_owned() } else { errors.join("; ") };
    Err(RpcFail { unsupported, message })
}

fn merge_org_live_teams(base: &mut Value, candidate: &Value, _host: &str) {
    let Some(base_teams) = base.get_mut("teams").and_then(Value::as_array_mut) else { return; };
    let Some(candidate_teams) = candidate.get("teams").and_then(Value::as_array) else { return; };
    for candidate_team in candidate_teams {
        let Some(marker) = candidate_team.get("continuous").filter(|v| v.is_object()) else { continue; };
        let Some(id) = candidate_team.get("id").and_then(Value::as_str) else { continue; };
        if let Some(base_team) = base_teams.iter_mut().find(|team| team.get("id").and_then(Value::as_str) == Some(id)) {
            let current = base_team.get("continuous").filter(|v| v.is_object());
            let candidate_has_lead = marker.get("lead_session_uid").and_then(Value::as_str).is_some_and(|uid| !uid.is_empty());
            let current_has_lead = current.and_then(|v| v.get("lead_session_uid")).and_then(Value::as_str).is_some_and(|uid| !uid.is_empty());
            if candidate_has_lead || !current_has_lead {
                base_team["continuous"] = marker.clone();
            }
        }
    }
}

/// Run `owner_rpc` on a thread; the reply arrives on the returned channel.
pub(super) fn spawn_owner_rpc(targets: Vec<(String, PathBuf, String)>, method: &'static str, params: Value) -> mpsc::Receiver<Result<Value, RpcFail>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(owner_rpc(&targets, method, &params));
    });
    rx
}

pub(super) fn spawn_owner_org_snapshot(targets: Vec<(String, PathBuf, String)>, params: Value) -> mpsc::Receiver<Result<Value, RpcFail>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(owner_org_snapshot(&targets, &params));
    });
    rx
}

pub(super) fn spawn_owner_member_detail(
    targets: Vec<(String, PathBuf, String)>, member: String,
) -> mpsc::Receiver<(String, Result<Value, RpcFail>)> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let params = json!({"member": member.clone()});
        let result = owner_rpc(&targets, "org.member", &params);
        let _ = tx.send((member, result));
    });
    rx
}

pub(super) fn spawn_owner_who(
    targets: Vec<(String, PathBuf, String)>, topic: String,
) -> mpsc::Receiver<Result<Value, RpcFail>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let params = json!({"topic": topic, "scope": "org", "limit": 20});
        let _ = tx.send(owner_rpc(&targets, "org.who", &params));
    });
    rx
}

// ---- shapes (org-tui-shapes, agreed with #13 and #14) ----------------------

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct MainSession {
    pub pid: String,
    pub daemon_id: Option<String>,
    pub session_uid: Option<String>,
    pub occupancy_generation: Option<i64>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct HomeWorkspace {
    pub daemon_id: Option<String>,
    pub workspace_id: Option<String>,
    pub path: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct SessionIdentity {
    pub daemon_id: String,
    pub session_uid: String,
}

/// A host-qualified session placement from the org snapshot.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct MemberSession {
    pub pid: String,
    pub daemon_id: String,
    pub session_uid: String,
    pub acting_as: String,
    pub spawned_by: Option<SessionIdentity>,
    pub workspace_id: Option<String>,
    pub spawned_at: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct Member {
    pub id: String,
    pub org_id: Option<String>,
    pub handle: String,
    pub aliases: Vec<String>,
    /// `agent`, `continuous` or `owner`.
    pub kind: String,
    /// `active`, `vacant`, `suspended` or `retired`.
    pub status: String,
    pub title: Option<String>,
    pub mandate: Option<String>,
    /// Derived focus (S5); null until then.
    pub focus: Option<String>,
    pub focus_note: Option<String>,
    pub focus_pinned: Option<String>,
    pub manager_member_id: Option<String>,
    pub primary_team_id: Option<String>,
    pub main: Option<MainSession>,
    /// Set only while vacant: the deputy, else the manager.
    pub stand_in: Option<String>,
    pub home_workspace: Option<HomeWorkspace>,
    pub assistants: Vec<MemberSession>,
    pub revision: i64,
    /// S5 member facts when a newer snapshot/API includes them. Older
    /// daemons omit these fields and keep the existing compact card.
    pub worked_on: Vec<Value>,
    pub reviewed: Vec<Value>,
    pub owns_now: Vec<Value>,
    pub may_decide: Vec<Value>,
    pub mandate_stale: bool,
}

impl Member {
    pub(super) fn is_owner(&self) -> bool {
        self.kind == "owner"
    }

    pub(super) fn vacant(&self) -> bool {
        self.status == "vacant"
    }

    pub(super) fn retired(&self) -> bool {
        self.status == "retired"
    }

    /// What the member is on now: the derived focus once S5 lands, else the
    /// pinned focus, else the free-text note.
    pub(super) fn focus_text(&self) -> Option<&str> {
        self.focus.as_deref().or(self.focus_pinned.as_deref()).or(self.focus_note.as_deref()).filter(|s| !s.is_empty())
    }

    pub(super) fn main_uid(&self) -> Option<&str> {
        self.main.as_ref()?.session_uid.as_deref()
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct TeamMembership {
    pub member_id: String,
    /// `primary`, `guest` or `deputy`.
    pub role: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct Team {
    pub id: String,
    pub slug: String,
    pub name: String,
    /// `division`, `team` or `initiative`.
    pub kind: String,
    /// `active`, `standby` or `archived`.
    pub status: String,
    pub org_id: Option<String>,
    pub parent_team_id: Option<String>,
    pub lead_member_id: Option<String>,
    pub continuous: Option<ContinuousMarker>,
    /// The team's coordinator (initiative) task; the root of its task tree.
    pub coordinator_task_id: Option<String>,
    pub board: Option<String>,
    pub channel: Option<String>,
    /// What the team is for (Owner edits it in F6, `e` on its box).
    pub charter: Option<String>,
    /// `[{text, source}]`, at most ten one-liners (doc/org-model.md §8.4).
    pub standing_rules: Vec<Value>,
    pub members: Vec<TeamMembership>,
    pub revision: i64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct ContinuousMarker {
    pub lead_member_id: Option<String>,
    pub host_id: Option<String>,
    pub lead_session_uid: Option<String>,
    pub next_run: Option<f64>,
    pub cadence_secs: Option<f64>,
    pub schedule_kind: Option<String>,
    pub last_run: Option<Value>,
    pub missed_count: u64,
    pub health: String,
    pub queues: Vec<Value>,
}

impl Team {
    pub(super) fn standby(&self) -> bool {
        self.status == "standby"
    }

    pub(super) fn archived(&self) -> bool {
        self.status == "archived"
    }

    pub(super) fn role_of(&self, member_id: &str) -> Option<&str> {
        self.members.iter().find(|m| m.member_id == member_id).map(|m| m.role.as_str())
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct OrgSnapshot {
    pub version: i64,
    pub members: Vec<Member>,
    pub teams: Vec<Team>,
    /// Configured viewer host alias → the daemon UUID that answered there.
    pub host_daemons: HashMap<String, String>,
}

impl OrgSnapshot {
    pub(super) fn member(&self, id: &str) -> Option<&Member> {
        self.members.iter().find(|m| m.id == id)
    }

    pub(super) fn team(&self, id: &str) -> Option<&Team> {
        self.teams.iter().find(|t| t.id == id)
    }

    /// A member by id, handle or alias (`owner` names Owner).
    pub(super) fn resolve_member(&self, name: &str) -> Option<&Member> {
        let name = name.trim().trim_start_matches('@');
        if name.eq_ignore_ascii_case("owner") {
            return self.owner();
        }
        self.member(name).or_else(|| {
            self.members.iter().find(|m| m.handle.eq_ignore_ascii_case(name) || m.aliases.iter().any(|a| a.eq_ignore_ascii_case(name)))
        })
    }

    pub(super) fn owner(&self) -> Option<&Member> {
        self.members.iter().find(|m| m.is_owner())
    }

    /// A team by id or slug.
    pub(super) fn resolve_team(&self, name: &str) -> Option<&Team> {
        let name = name.trim();
        self.team(name).or_else(|| self.teams.iter().find(|t| t.slug.eq_ignore_ascii_case(name) || t.name.eq_ignore_ascii_case(name)))
    }

    /// `handle`, or a short id when the member isn't in the snapshot.
    pub(super) fn handle(&self, id: &str) -> String {
        match self.member(id) {
            Some(m) if m.is_owner() => "Owner".into(),
            Some(m) => m.handle.clone(),
            None => id.chars().take(8).collect(),
        }
    }

    /// Whether any member other than Owner exists: until then F6 and the
    /// sidebar keep today's task views.
    pub(super) fn has_members(&self) -> bool {
        self.members.iter().any(|m| !m.is_owner() && !m.retired())
    }

    /// The member whose main session is `uid`.
    pub(super) fn member_by_main(&self, uid: &str) -> Option<&Member> {
        self.members.iter().find(|m| !m.retired() && m.main_uid() == Some(uid))
    }

    /// Resolve only a host-qualified identity. A duplicated fact is
    /// ambiguous; do not silently attach it to whichever member appears first.
    pub(super) fn member_by_session(&self, daemon: &str, uid: &str) -> Option<&Member> {
        let mut matches = self.members.iter().filter(|m| {
            !m.retired() && (m.main.as_ref().is_some_and(|main|
                main.daemon_id.as_deref() == Some(daemon) && main.session_uid.as_deref() == Some(uid))
                || m.assistants.iter().any(|s| s.daemon_id == daemon && s.session_uid == uid))
        });
        let member = matches.next()?;
        matches.next().is_none().then_some(member)
    }

    /// Follow the manager chain, including the member itself. Malformed
    /// cycles terminate without treating unrelated members as descendants.
    pub(super) fn in_member_subtree(&self, member: &str, root: &str) -> bool {
        let mut seen = HashSet::new();
        let mut current = Some(member);
        while let Some(id) = current.filter(|id| seen.insert(*id)) {
            if id == root { return true; }
            current = self.member(id).and_then(|m| m.manager_member_id.as_deref());
        }
        false
    }
}

/// One proposed member on the roster (`org.roster`).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct Proposal {
    /// A stable source key (`continuous:<daemon>:<id>`, `lead:<initiative>`,
    /// `lane:<pid>`), regenerated on every `org.roster`.
    pub proposal_id: String,
    pub handle: String,
    pub kind: String,
    pub title: Option<String>,
    pub team_id: Option<String>,
    /// A member id, handle or `owner`.
    pub manager: Option<String>,
    pub home_workspace: Option<HomeWorkspace>,
    pub pids: Vec<String>,
    /// `continuous`, `lead` or `lane`.
    pub source: String,
    pub conflicts: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct RosterReply {
    pub proposals: Vec<Proposal>,
    pub declined: Vec<String>,
    pub last_applied_at: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub(super) struct RosterRejection {
    pub proposal_id: String,
    /// `stale`, `handle_taken`, `cycle`, `pid_already_member` or
    /// `unknown_manager`.
    pub code: String,
    pub message: String,
}

// ---- state -----------------------------------------------------------------

const FILTER_REFRESH: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq)]
enum FilterKind { Scan, Refresh(Vec<String>) }

#[derive(Clone, Debug)]
struct FilterJob { generation: u64, query: String, kind: FilterKind }

struct FilterReply {
    job: FilterJob,
    boards: Result<Vec<(String, Result<Vec<Value>, ()>)>, ()>,
}

fn run_filter_job(
    job: &FilterJob,
    generation: &AtomicU64,
    list: impl FnOnce() -> Result<Vec<String>, ()>,
    mut read: impl FnMut(&str) -> Result<Vec<Value>, ()>,
) -> Result<Vec<(String, Result<Vec<Value>, ()>)>, ()> {
    let active = || generation.load(Ordering::SeqCst) == job.generation;
    if !active() { return Err(()); }
    let boards = match &job.kind {
        FilterKind::Scan => list()?,
        FilterKind::Refresh(boards) => boards.clone(),
    };
    let mut out = Vec::new();
    for slug in boards {
        if !active() { return Err(()); }
        out.push((slug.clone(), read(&slug)));
    }
    if active() { Ok(out) } else { Err(()) }
}

/// Scheduling is independent of the worker, so the same due/retry logic can
/// be driven with a controlled clock in tests. One worker owns the slot until
/// it returns, even after cancellation.
#[derive(Default)]
struct FilterSchedule {
    query: Option<String>,
    generation: Arc<AtomicU64>,
    in_flight: bool,
    resolved: bool,
    boards: Vec<String>,
    due: Option<Instant>,
    stale: bool,
}

impl FilterSchedule {
    fn next(&mut self, query: Option<String>, now: Instant, items: &mut HashMap<String, Vec<Value>>) -> Option<FilterJob> {
        if self.query != query {
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.query = query;
            self.resolved = false;
            self.boards.clear();
            self.due = None;
            self.stale = false;
            items.clear();
        }
        let query = self.query.clone()?;
        if self.in_flight || self.due.is_some_and(|due| now < due) { return None; }
        let kind = if self.resolved {
            if self.boards.is_empty() { self.due = Some(now + FILTER_REFRESH); return None; }
            FilterKind::Refresh(self.boards.clone())
        } else { FilterKind::Scan };
        self.in_flight = true;
        Some(FilterJob { generation: self.generation.load(Ordering::SeqCst), query, kind })
    }

    fn finish(&mut self, reply: FilterReply, now: Instant, items: &mut HashMap<String, Vec<Value>>) {
        self.in_flight = false;
        if reply.job.generation != self.generation.load(Ordering::SeqCst) { return; }
        let scan = matches!(reply.job.kind, FilterKind::Scan);
        let mut failed = false;
        match reply.boards {
            Err(()) => failed = true,
            Ok(boards) => {
                let mut found = Vec::new();
                for (slug, result) in boards {
                    match result {
                        Ok(rows) => {
                            if !scan || rows.iter().any(|item| super::nav::filter_item_matches(&slug, item, &reply.job.query)) {
                                found.push(slug.clone());
                                items.insert(slug, rows);
                            }
                        }
                        Err(()) => failed = true,
                    }
                }
                if scan && !failed {
                    items.retain(|slug, _| found.contains(slug));
                    self.boards = found;
                    self.resolved = true;
                }
            }
        }
        self.stale = failed;
        self.due = Some(now + if failed { ERROR_RETRY } else { FILTER_REFRESH });
    }
}

#[derive(Default)]
pub(super) struct OrgState {
    pub(super) support: Support,
    pub(super) snapshot: Option<OrgSnapshot>,
    rx: Option<mpsc::Receiver<Result<Value, RpcFail>>>,
    pub(super) detail_rx: Option<mpsc::Receiver<(String, Result<Value, RpcFail>)>>,
    pub(super) member_details: HashMap<String, Value>,
    detail_read_at: HashMap<String, Instant>,
    detail_retry_at: Option<Instant>,
    detail_support: Support,
    detail_next_check: Option<Instant>,
    detail_focus: Option<String>,
    pub(super) topic_rx: Option<(u64, mpsc::Receiver<Result<Value, RpcFail>>)>,
    topic_generation: u64,
    pub(super) filter_items: HashMap<String, Vec<Value>>,
    filter_rx: Option<mpsc::Receiver<FilterReply>>,
    filter_schedule: FilterSchedule,
    pub(super) topic_members: HashSet<String>,
    last_poll: Option<Instant>,
    last_full: Option<Instant>,
    retry_at: Option<Instant>,
    pub(super) error: String,
}

impl OrgState {
    fn detail_check_due(&self, focus: Option<&str>, now: Instant) -> bool {
        self.detail_rx.is_none()
            && self.detail_retry_at.is_none_or(|t| now >= t)
            && (self.detail_focus.as_deref() != focus || self.detail_next_check.is_none_or(|t| now >= t))
    }

    /// The snapshot when the org model is live and has members.
    pub(super) fn live(&self) -> Option<&OrgSnapshot> {
        (self.support == Support::On).then_some(self.snapshot.as_ref()).flatten().filter(|s| s.has_members())
    }

    /// Apply an `org.snapshot` reply: `{unchanged}` keeps the current one.
    pub(super) fn accept(&mut self, v: Value) {
        self.support = Support::On;
        self.error.clear();
        if v["unchanged"] == true && self.snapshot.is_some() {
            return;
        }
        match serde_json::from_value::<OrgSnapshot>(v) {
            Ok(s) => self.snapshot = Some(s),
            Err(e) => self.error = format!("org.snapshot: {e}"),
        }
    }

    pub(super) fn fail(&mut self, f: RpcFail) {
        if f.unsupported {
            self.support = Support::Off;
            self.snapshot = None;
            self.retry_at = Some(Instant::now() + OFF_RETRY);
        } else {
            self.error = f.message;
            self.retry_at = Some(Instant::now() + ERROR_RETRY);
        }
    }
}

impl App {
    /// Whether a screen that draws the org model is open.
    pub(super) fn org_wanted(&self) -> bool {
        self.org_screen_open() || self.org_background_wanted()
    }

    /// A screen that is about the org itself is open.
    fn org_screen_open(&self) -> bool {
        self.orgchart.visible || self.roster.visible || self.planning_place_open()
    }

    /// Views that only label things with members: the Team sub-view, the
    /// board overlay's PoC chips, the On boards strip. Paused while the
    /// viewer is unfocused.
    fn org_background_wanted(&self) -> bool {
        let board_groups = self.board.visible && self.board.groups().is_some_and(|g| !g.is_empty());
        self.focused && ((self.view_mode == ViewMode::Sessions && self.tree_view())
            || self.team_view_shown() || board_groups || self.place_strip_shown())
    }


    /// The live org snapshot (support on, members present), else `None`:
    /// every screen falls back to today's view on `None`.
    pub(super) fn org_live(&self) -> Option<&OrgSnapshot> {
        self.org.live()
    }

    /// The Sessions sidebar falls back to its existing view while the org
    /// service is offline, even if another screen retains a cached snapshot.
    pub(super) fn sidebar_org_live(&self) -> Option<&OrgSnapshot> {
        self.org.error.is_empty().then(|| self.org_live()).flatten()
    }

    /// Ask for the snapshot now (a screen just opened).
    /// Read the whole snapshot on the next tick (a screen opened, or a
    /// write landed).
    pub(super) fn org_refresh_soon(&mut self) {
        self.org.last_poll = None;
        self.org.last_full = None;
        if self.org.support == Support::Off && self.org.retry_at.is_some_and(|t| Instant::now() < t) {
            return;
        }
        self.org.retry_at = None;
    }

    /// Replies, and the visible-only poll.
    pub fn org_tick(&mut self) {
        self.sidebar_filter_tick();
        if let Some((generation, r)) = self.org.topic_rx.as_ref().and_then(|(generation, rx)| rx.try_recv().ok().map(|r| (*generation, r))) {
            self.org.topic_rx = None;
            if generation == self.org.topic_generation && self.orgchart.visible {
              if let Ok(value) = r {
                self.org.topic_members = value["members"].as_array().into_iter().flatten()
                    .filter_map(|row| row["member"].as_str().or_else(|| row["id"].as_str()))
                    .map(str::to_owned).collect();
                self.needs_redraw = true;
              }
            }
        }
        if let Some((member, r)) = self.org.detail_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.org.detail_rx = None;
            match r {
                Ok(value) => {
                    self.org.detail_support = Support::On;
                    let now = Instant::now();
                    self.org.detail_read_at.insert(member.clone(), now);
                    self.org.detail_next_check = Some(now + DETAIL_TTL);
                    self.org.member_details.insert(member, value);
                    self.org.detail_retry_at = None;
                    self.needs_redraw = true;
                }
                Err(f) => {
                    if f.unsupported { self.org.detail_support = Support::Off; }
                    self.org.detail_retry_at = Some(Instant::now() + if f.unsupported { OFF_RETRY } else { ERROR_RETRY });
                    self.org.detail_next_check = self.org.detail_retry_at;
                }
            }
        }
        if let Some(r) = self.org.rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.org.rx = None;
            self.needs_redraw = true;
            match r {
                Ok(v) => self.org.accept(v),
                Err(f) => self.org.fail(f),
            }
        }
        self.member_section_migration_tick();
        if !self.org_wanted() || self.org.rx.is_some() {
            // A member detail read is independent of the snapshot poll.
        } else {
            let every = if self.org_screen_open() { POLL } else { BACKGROUND_POLL };
            if !(self.org.retry_at.is_some_and(|t| Instant::now() < t) || self.org.last_poll.is_some_and(|t| t.elapsed() < every)) {
            let mut params = json!({});
            let full_due = self.org.last_full.is_none_or(|t| t.elapsed() >= FULL_READ);
            match (&self.org.snapshot, full_due) {
                (Some(s), false) => params["since_version"] = json!(s.version),
                _ => self.org.last_full = Some(Instant::now()),
            }
            self.org.last_poll = Some(Instant::now());
            self.org.retry_at = None;
            let targets = self.owner_rpc_targets();
            if targets.is_empty() {
                self.org.retry_at = Some(Instant::now() + ERROR_RETRY);
            } else {
                self.org.rx = Some(spawn_owner_org_snapshot(targets, params));
            }
            }
        }
        if self.orgchart.visible && self.org.detail_check_due(self.orgchart.focus.as_deref(), Instant::now()) {
            self.org.detail_focus = self.orgchart.focus.clone();
            let model = self.org_model(false);
            let focus = self.orgchart_focus(&model);
            let member = model.nodes.get(focus).and_then(|n| n.card.as_ref()).and_then(|c| c.member_id.clone());
            self.org.detail_next_check = Some(Instant::now() + DETAIL_TTL);
            if let Some(member) = member {
                if let Some(last) = self.org.detail_read_at.get(&member).filter(|t| t.elapsed() < DETAIL_TTL) {
                    self.org.detail_next_check = Some(*last + DETAIL_TTL);
                } else {
                    let targets = self.owner_rpc_targets();
                    if !targets.is_empty() {
                        self.org.detail_rx = Some(spawn_owner_member_detail(targets, member));
                    } else {
                        self.org.detail_retry_at = Some(Instant::now() + ERROR_RETRY);
                        self.org.detail_next_check = self.org.detail_retry_at;
                    }
                }
            }
        }
    }

    /// Refresh board holders independently of F6, only while the sidebar
    /// filter is active. Each matched board read uses two API requests
    /// (resolve + GET), or 2M every 30 seconds for M matched boards. All
    /// network work stays off the UI thread.
    pub(super) fn sidebar_filter_tick(&mut self) {
        let query = self.sidebar_filter.as_ref().filter(|_| self.sidebar_filter_dim).map(|s| s.to_lowercase());
        let now = Instant::now();
        // Observe query changes before accepting replies, so an old worker
        // cannot publish to a newly selected filter.
        let mut job = self.org.filter_schedule.next(query.clone(), now, &mut self.org.filter_items);
        if let Some(rx) = self.org.filter_rx.as_ref() {
            match rx.try_recv() {
                Ok(reply) => {
                    self.org.filter_rx = None;
                    self.org.filter_schedule.finish(reply, now, &mut self.org.filter_items);
                    self.needs_redraw = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.org.filter_rx = None;
                    self.org.filter_schedule.in_flight = false;
                    self.org.filter_schedule.stale = true;
                    self.org.filter_schedule.due = Some(now + ERROR_RETRY);
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if job.is_none() && self.org.filter_rx.is_none() {
            job = self.org.filter_schedule.next(query, now, &mut self.org.filter_items);
        }
        let Some(job) = job else { return; };
        let (url, token) = (self.config.api_url.clone(), self.config.api_token.clone());
        let targets = self.owner_rpc_targets();
        if targets.is_empty() {
            self.org.filter_schedule.finish(FilterReply { job, boards: Err(()) }, now, &mut self.org.filter_items);
            return;
        }
        let generation = self.org.filter_schedule.generation.clone();
        let (tx, rx) = mpsc::channel();
        self.org.filter_rx = Some(rx);
        std::thread::spawn(move || {
            let active = || generation.load(Ordering::SeqCst) == job.generation;
            let boards = run_filter_job(&job, &generation,
                || crate::api::list_open_boards(&url, &token)
                    .map(|boards| boards.into_iter().filter_map(|b| b["slug"].as_str().map(str::to_owned)).collect()).map_err(|_| ()),
                |slug| {
                    let mut result = Err(());
                    for (_, socket, token) in &targets {
                        if !active() { break; }
                        if let Ok(value) = crate::client_session::rpc_messaging_board(socket, token, "board.read", json!({"board":slug,"view":"full"})) {
                            result = value["items"].as_array().cloned().ok_or(());
                            break;
                        }
                    }
                    result
                });
            let _ = tx.send(FilterReply { job, boards });
        });
    }

    pub(super) fn org_topic_search(&mut self, topic: &str) {
        self.org_clear_topic();
        let targets = self.owner_rpc_targets();
        if topic.trim().is_empty() || targets.is_empty() { return; }
        self.org.topic_rx = Some((self.org.topic_generation, spawn_owner_who(targets, topic.trim().to_owned())));
    }

    pub(super) fn org_clear_topic(&mut self) {
        self.org.topic_generation = self.org.topic_generation.wrapping_add(1);
        self.org.topic_members.clear();
        self.org.topic_rx = None;
    }

    pub(super) fn sidebar_filter_stale(&self) -> bool { self.org.filter_schedule.stale }
}

#[cfg(test)]
pub(super) mod fixtures {
    //! JSON in the agreed shapes: a shape change is a fixture change.
    use serde_json::{json, Value};

    pub(crate) fn member(id: &str, handle: &str, manager: Option<&str>, team: Option<&str>, main: Option<&str>) -> Value {
        json!({
            "id": id, "org_id": "org-1", "handle": handle, "aliases": [],
            "kind": "agent", "status": "active", "title": format!("{handle} title"),
            "mandate": format!("{handle} mandate"), "focus": null,
            "focus_note": null, "focus_pinned": null,
            "manager_member_id": manager, "primary_team_id": team,
            "main": main.map(|uid| json!({"pid": format!("agent:d1:{uid}"), "daemon_id": "d1", "session_uid": uid, "occupancy_generation": 1})),
            "stand_in": null, "home_workspace": null, "revision": 1,
        })
    }

    pub(crate) fn owner() -> Value {
        let mut o = member("mem-owner", "owner", None, None, None);
        o["kind"] = json!("owner");
        o
    }

    pub(crate) fn team(id: &str, name: &str, parent: Option<&str>, lead: Option<&str>, members: &[(&str, &str)]) -> Value {
        json!({
            "id": id, "slug": name.to_lowercase().replace(' ', "-"), "name": name,
            "kind": "team", "status": "active", "parent_team_id": parent,
            "lead_member_id": lead, "board": null, "channel": null,
            "members": members.iter().map(|(m, r)| json!({"member_id": m, "role": r})).collect::<Vec<_>>(),
            "revision": 1,
        })
    }

    pub(crate) fn snapshot(version: i64, members: Vec<Value>, teams: Vec<Value>) -> Value {
        json!({"version": version, "members": members, "teams": teams})
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    #[test]
    fn filter_scheduler_scans_once_refreshes_matches_and_keeps_stale_data() {
        let now = Instant::now();
        let mut scheduler = FilterSchedule::default();
        let mut items = HashMap::new();
        let query = Some("parser".to_owned());
        let job = scheduler.next(query.clone(), now, &mut items).unwrap();
        assert_eq!(job.kind, FilterKind::Scan);
        assert!(scheduler.next(query.clone(), now, &mut items).is_none());
        scheduler.finish(FilterReply { job, boards: Ok(vec![
            ("a".into(), Ok(vec![json!({"n":7,"title":"Parser","holders":[{"pid":"old"}]})])),
            ("b".into(), Ok(vec![json!({"n":8,"title":"Other"})])),
        ]) }, now, &mut items);
        assert_eq!(scheduler.boards, ["a"]);
        assert!(scheduler.next(query.clone(), now + FILTER_REFRESH - Duration::from_millis(1), &mut items).is_none());
        let job = scheduler.next(query.clone(), now + FILTER_REFRESH, &mut items).unwrap();
        assert_eq!(job.kind, FilterKind::Refresh(vec!["a".into()]));
        scheduler.finish(FilterReply { job, boards: Ok(vec![("a".into(), Err(()))]) }, now + FILTER_REFRESH, &mut items);
        assert!(scheduler.stale);
        assert_eq!(items["a"][0]["holders"][0]["pid"], "old");
        assert!(scheduler.next(query.clone(), now + FILTER_REFRESH + ERROR_RETRY - Duration::from_millis(1), &mut items).is_none());
        let job = scheduler.next(query.clone(), now + FILTER_REFRESH + ERROR_RETRY, &mut items).unwrap();
        scheduler.finish(FilterReply { job, boards: Ok(vec![("a".into(), Ok(vec![json!({"title":"Parser", "holders":[{"pid":"new"}]})]))]) }, now + FILTER_REFRESH + ERROR_RETRY, &mut items);
        assert!(!scheduler.stale);
        assert_eq!(items["a"][0]["holders"][0]["pid"], "new");
    }

    #[test]
    fn filter_scheduler_cancels_and_serializes_scans() {
        let now = Instant::now();
        let mut scheduler = FilterSchedule::default();
        let mut items = HashMap::new();
        let old = scheduler.next(Some("first".into()), now, &mut items).unwrap();
        let token = scheduler.generation.clone();
        assert_eq!(token.load(Ordering::SeqCst), old.generation);
        assert!(scheduler.next(Some("second".into()), now, &mut items).is_none(), "old worker retains the slot");
        assert_ne!(token.load(Ordering::SeqCst), old.generation, "worker sees cancellation between calls");
        scheduler.finish(FilterReply { job: old, boards: Ok(vec![("old".into(), Ok(vec![json!({"title":"first"})]))]) }, now, &mut items);
        assert!(items.is_empty());
        let current = scheduler.next(Some("second".into()), now, &mut items).unwrap();
        assert_eq!(current.kind, FilterKind::Scan);
        assert!(scheduler.next(None, now, &mut items).is_none());
        assert_ne!(token.load(Ordering::SeqCst), current.generation);
        scheduler.finish(FilterReply { job: current, boards: Err(()) }, now, &mut items);
        assert!(scheduler.next(None, now + FILTER_REFRESH, &mut items).is_none());
    }

    #[test]
    fn scan_worker_stops_between_calls_after_cancellation() {
        let now = Instant::now();
        let mut scheduler = FilterSchedule::default();
        let mut items = HashMap::new();
        let job = scheduler.next(Some("parser".into()), now, &mut items).unwrap();
        let generation = scheduler.generation.clone();
        let mut calls = Vec::new();
        let result = run_filter_job(&job, &generation, || Ok(vec!["a".into(), "b".into()]), |slug| {
            calls.push(slug.to_owned());
            generation.fetch_add(1, Ordering::SeqCst);
            Ok(vec![])
        });
        assert!(result.is_err());
        assert_eq!(calls, ["a"], "cancelled scan never calls the next board");
    }

    #[test]
    fn filter_scheduler_backs_off_after_failed_discovery() {
        let now = Instant::now();
        let mut scheduler = FilterSchedule::default();
        let mut items = HashMap::new();
        let q = Some("x".into());
        let job = scheduler.next(q.clone(), now, &mut items).unwrap();
        scheduler.finish(FilterReply { job, boards: Err(()) }, now, &mut items);
        assert!(scheduler.stale && !scheduler.resolved);
        assert!(scheduler.next(q.clone(), now + ERROR_RETRY - Duration::from_millis(1), &mut items).is_none());
        assert_eq!(scheduler.next(q, now + ERROR_RETRY, &mut items).unwrap().kind, FilterKind::Scan);
    }

    #[test]
    fn member_detail_has_ttl_and_unsupported_backoff() {
        let mut app = crate::app::sections::layout_tests::test_app();
        let (tx, rx) = mpsc::channel();
        app.org.detail_rx = Some(rx);
        tx.send(("m1".into(), Ok(json!({"focus":{"untrusted_text":"first"}})))).unwrap();
        app.org_tick();
        assert!(app.org.detail_read_at["m1"].elapsed() < Duration::from_secs(60));
        app.org.detail_read_at.insert("m1".into(), Instant::now() - DETAIL_TTL);
        assert!(app.org.detail_read_at["m1"].elapsed() >= DETAIL_TTL, "cached detail becomes due after 60 seconds");
        let (tx, rx) = mpsc::channel();
        app.org.detail_rx = Some(rx);
        tx.send(("m1".into(), Err(RpcFail { unsupported:true, message:"UnknownMethod".into() }))).unwrap();
        app.org_tick();
        assert_eq!(app.org.detail_support, Support::Off);
        assert!(app.org.detail_retry_at.unwrap() > Instant::now() + ERROR_RETRY);
        assert!(app.org.detail_rx.is_none());
    }

    #[test]
    fn detail_chart_build_is_throttled_until_focus_change_or_ttl() {
        let now = Instant::now();
        let mut org = OrgState::default();
        org.detail_focus = Some("member:m1".into());
        org.detail_next_check = Some(now + DETAIL_TTL);
        assert!(!org.detail_check_due(Some("member:m1"), now));
        assert!(org.detail_check_due(Some("member:m2"), now));
        assert!(org.detail_check_due(Some("member:m1"), now + DETAIL_TTL));
        org.detail_retry_at = Some(now + OFF_RETRY);
        assert!(!org.detail_check_due(Some("member:m2"), now + ERROR_RETRY));
    }

    #[test]
    fn clearing_topic_discards_pending_and_late_results() {
        let mut app = crate::app::sections::layout_tests::test_app();
        app.orgchart.visible = true;
        let (tx, rx) = mpsc::channel();
        app.org.topic_rx = Some((app.org.topic_generation, rx));
        app.org.topic_members.insert("old".into());
        app.org_clear_topic();
        assert!(tx.send(Ok(json!({"members":[{"member":"late"}]}))).is_err());
        app.org_tick();
        assert!(app.org.topic_members.is_empty() && app.org.topic_rx.is_none());
    }

    #[test]
    fn session_identity_and_subtree_are_host_qualified_and_cycle_safe() {
        let mut lead = member("lead", "Lead", Some("mem-owner"), None, Some("same"));
        lead["assistants"] = json!([{"daemon_id":"d1", "session_uid":"helper", "acting_as":"assistant"}]);
        let mut report = member("report", "Report", Some("lead"), None, Some("same"));
        report["main"]["daemon_id"] = json!("d2");
        let leaf = member("leaf", "Leaf", Some("report"), None, None);
        let a = member("a", "A", Some("b"), None, None);
        let b = member("b", "B", Some("a"), None, None);
        let snap: OrgSnapshot = serde_json::from_value(snapshot(1, vec![owner(), lead, report, leaf, a, b], vec![])).unwrap();
        assert_eq!(snap.member_by_session("d1", "same").unwrap().id, "lead");
        assert_eq!(snap.member_by_session("d2", "same").unwrap().id, "report");
        assert_eq!(snap.member_by_session("d1", "helper").unwrap().id, "lead");
        assert!(snap.member_by_session("d3", "same").is_none());
        assert!(snap.in_member_subtree("leaf", "lead"));
        assert!(!snap.in_member_subtree("a", "lead"));
    }

    fn rpc_err(code: ErrorCode, message: &str) -> anyhow::Error {
        anyhow::Error::new(DaemonRpcError { method: "org.snapshot".into(), code, message: message.into() })
    }

    #[test]
    fn old_daemons_and_apis_read_as_unsupported() {
        assert!(is_unsupported(&rpc_err(ErrorCode::UnknownMethod, "unknown method: org.snapshot")));
        assert!(!is_unsupported(&rpc_err(ErrorCode::Internal, "org.snapshot unsupported by this planning API")), "by code, not by wording");
        // A FastAPI route miss, proxied by the daemon.
        assert!(is_unsupported(&rpc_err(ErrorCode::NotFound, "Not Found")));
        // A real not-found (a member or board that isn't there) is not.
        assert!(!is_unsupported(&rpc_err(ErrorCode::NotFound, "not_found: no member mem-9")));
        assert!(!is_unsupported(&rpc_err(ErrorCode::Unauthorized, "operator token does not match")));
        assert!(!is_unsupported(&anyhow::anyhow!("connect: connection refused")));
        // Wrapped in context, as the RPC helpers do.
        assert!(is_unsupported(&rpc_err(ErrorCode::UnknownMethod, "x").context("org.snapshot")));
    }

    #[test]
    fn no_daemon_is_an_error_not_unsupported() {
        let f = owner_rpc(&[], "org.snapshot", &json!({})).unwrap_err();
        assert!(!f.unsupported);
        assert_eq!(f.message, "No daemon is reachable");
    }

    #[test]
    fn snapshot_parses_the_agreed_shape_and_unchanged_keeps_it() {
        let mut st = OrgState::default();
        assert!(st.live().is_none());
        st.accept(snapshot(7, vec![owner(), member("m1", "ep", Some("mem-owner"), Some("t1"), Some("ts-1-0"))], vec![team("t1", "Swarm", None, Some("m1"), &[("m1", "primary")])]));
        assert_eq!(st.support, Support::On);
        let s = st.live().expect("members present");
        assert_eq!(s.version, 7);
        assert_eq!(s.member("m1").unwrap().main_uid(), Some("ts-1-0"));
        assert_eq!(s.member_by_main("ts-1-0").unwrap().handle, "ep");
        assert_eq!(s.resolve_member("@EP").unwrap().id, "m1");
        assert_eq!(s.resolve_member("owner").unwrap().id, "mem-owner");
        assert_eq!(s.resolve_team("swarm").unwrap().id, "t1");
        assert_eq!(s.team("t1").unwrap().role_of("m1"), Some("primary"));
        st.accept(json!({"unchanged": true, "version": 7}));
        assert_eq!(st.live().unwrap().version, 7);
    }

    #[test]
    fn resolved_projection_wins_even_when_marker_host_differs_from_target_name() {
        let mut base = snapshot(7, vec![owner(), member("m1", "ep", Some("mem-owner"), Some("t1"), Some("ts-1-0"))], vec![team("t1", "Swarm", None, Some("m1"), &[("m1", "primary")])]);
        base["teams"][0]["continuous"] = json!({"lead_member_id":"m1", "host_id":"manager", "health":"unknown"});
        let remote = json!({"version":7,"teams":[{"id":"t1","continuous":{"lead_member_id":"m1","host_id":"manager","lead_session_uid":"ts-lead","health":"ok","next_run":123.0}}]});
        merge_org_live_teams(&mut base, &remote, "local");
        assert_eq!(base["teams"][0]["continuous"]["health"], "ok");
        assert_eq!(base["teams"][0]["continuous"]["next_run"], 123.0);
    }

    #[test]
    fn unresolved_projection_does_not_overwrite_a_resolved_one() {
        let mut base = snapshot(7, vec![owner()], vec![team("t1", "Swarm", None, None, &[])]);
        base["teams"][0]["continuous"] = json!({"lead_member_id":"m1", "host_id":"manager","lead_session_uid":"ts-lead","health":"ok"});
        let other = json!({"teams":[{"id":"t1","continuous":{"lead_member_id":"m1","host_id":"manager","health":"unknown"}}]});
        merge_org_live_teams(&mut base, &other, "sessions");
        assert_eq!(base["teams"][0]["continuous"]["health"], "ok");
    }

    #[test]
    fn unknown_fields_and_missing_ones_parse() {
        let mut st = OrgState::default();
        st.accept(json!({"version": 1, "members": [{"id": "m1", "handle": "x", "kind": "agent", "status": "active", "later_field": 3}], "teams": [{"id": "t", "name": "T"}]}));
        let s = st.live().unwrap();
        assert!(s.member("m1").unwrap().main.is_none());
        assert_eq!(s.team("t").unwrap().status, "");
    }

    #[test]
    fn owner_only_snapshot_is_not_live() {
        let mut st = OrgState::default();
        st.accept(snapshot(1, vec![owner()], vec![]));
        assert_eq!(st.support, Support::On);
        assert!(st.live().is_none(), "F6 keeps the task chart until members exist");
    }

    #[test]
    fn unsupported_turns_off_and_drops_the_snapshot() {
        let mut st = OrgState::default();
        st.accept(snapshot(1, vec![owner(), member("m1", "ep", None, None, None)], vec![]));
        st.fail(RpcFail { unsupported: true, message: "old".into() });
        assert_eq!(st.support, Support::Off);
        assert!(st.live().is_none());
        assert!(st.error.is_empty());
        // A transient error keeps support and the last snapshot.
        let mut st = OrgState::default();
        st.accept(snapshot(1, vec![owner(), member("m1", "ep", None, None, None)], vec![]));
        st.fail(RpcFail { unsupported: false, message: "timeout".into() });
        assert!(st.live().is_some());
        assert_eq!(st.error, "timeout");
    }

    #[test]
    fn focus_prefers_derived_then_pinned_then_note() {
        let mut m: Member = serde_json::from_value(member("m", "x", None, None, None)).unwrap();
        assert_eq!(m.focus_text(), None);
        m.focus_note = Some("note".into());
        assert_eq!(m.focus_text(), Some("note"));
        m.focus_pinned = Some("pinned".into());
        assert_eq!(m.focus_text(), Some("pinned"));
        m.focus = Some("derived".into());
        assert_eq!(m.focus_text(), Some("derived"));
    }
}
