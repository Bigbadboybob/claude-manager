//! Sidebar navigation: cursor/visual-items builders, idle-age + attention system, MRU quick-switch, fuzzy palette, detail peek.

use super::*;

/// An idle session stays in "afterglow" (bright warm dot — it probably just
/// finished and wants eyes) for this long after going idle.
const IDLE_AFTERGLOW_WINDOW: Duration = Duration::from_secs(2 * 60);

/// Past this idle age a session is "stale" — dim dot + dimmed label; it's
/// been waiting long enough that it's background noise, not a fresh signal.
const IDLE_STALE_THRESHOLD: Duration = Duration::from_secs(30 * 60);

/// Display bucket for an idle session's age. Ordering of the variants is
/// young → old.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdleAgeBucket {
    /// Went idle < [`IDLE_AFTERGLOW_WINDOW`] ago: warm bright highlight.
    Afterglow,
    /// Between the two thresholds: the normal white idle dot.
    Settled,
    /// Idle > [`IDLE_STALE_THRESHOLD`] — or the age is unknown (`None`,
    /// e.g. the spell started before a TUI restart): dimmed.
    Stale,
}

/// Pure bucket classifier over "how long has this session been idle".
/// `None` = unknown age → treated as old ([`IdleAgeBucket::Stale`]).
pub(super) fn idle_age_bucket(idle_for: Option<Duration>) -> IdleAgeBucket {
    match idle_for {
        Some(d) if d < IDLE_AFTERGLOW_WINDOW => IdleAgeBucket::Afterglow,
        Some(d) if d < IDLE_STALE_THRESHOLD => IdleAgeBucket::Settled,
        _ => IdleAgeBucket::Stale,
    }
}

/// Bucket for a session's `idle_since` stamp as of `now`. Saturates to a
/// zero age if `idle_since` is somehow in the future.
pub(super) fn idle_age_bucket_at(idle_since: Option<Instant>, now: Instant) -> IdleAgeBucket {
    idle_age_bucket(idle_since.map(|t| now.saturating_duration_since(t)))
}

/// Pure candidate picker for the A-g "next needs attention" jump.
///
/// `rows` is every session row in sidebar visual order, projected down to
/// `(has_alert, is_idle, hidden)`. Candidates are, in priority order:
///   1. rows with a pending `notify_user` alert (alerts override hidden,
///      matching the sidebar indicator), in visual order;
///   2. idle, non-hidden rows without an alert, in visual order.
/// `current` is the cursor's position in `rows` (if it's on a session row).
/// Returns the row index to jump to: the candidate after `current` in the
/// priority-ordered ring (wrapping), or the top-priority candidate when the
/// cursor isn't on a candidate. `None` = nothing needs attention.
#[cfg(test)]
fn next_attention_index(
    rows: &[(bool, bool, bool)],
    current: Option<usize>,
) -> Option<usize> {
    let tiers: Vec<Option<u8>> = rows
        .iter()
        .map(|(has_alert, is_idle, hidden)| {
            super::agent_state::attention_tier(*has_alert, *hidden, None, *is_idle)
        })
        .collect();
    next_attention_index_tiered(&tiers, current)
}

/// Tiered A-g picker: each row's priority tier (lower first; None = not a
/// candidate), candidates within a tier in visual order. Tiers come from
/// `agent_state::attention_tier`: alerts, waiting-on-human, errored, idle.
fn next_attention_index_tiered(rows: &[Option<u8>], current: Option<usize>) -> Option<usize> {
    let mut candidates: Vec<(u8, usize)> = rows
        .iter()
        .enumerate()
        .filter_map(|(i, t)| t.map(|t| (t, i)))
        .collect();
    candidates.sort();
    let candidates: Vec<usize> = candidates.into_iter().map(|(_, i)| i).collect();
    if candidates.is_empty() {
        return None;
    }
    let cur_pos = current.and_then(|c| candidates.iter().position(|&i| i == c));
    Some(match cur_pos {
        Some(p) => candidates[(p + 1) % candidates.len()],
        None => candidates[0],
    })
}

/// Most-recently-used session history depth. Enough to alt-tab through a
/// realistic working set without the deque growing unbounded.
const SESSION_MRU_CAP: usize = 16;

/// Record `prev_uid` as the most recent focus in the MRU deque:
/// dedup (an old occurrence moves to the front), push front, cap.
fn mru_record(mru: &mut VecDeque<String>, prev_uid: &str, cap: usize) {
    mru.retain(|u| u != prev_uid);
    mru.push_front(prev_uid.to_string());
    mru.truncate(cap);
}

/// In-progress A-; walk: the MRU ring frozen at the first press plus the
/// current position in it. Slot 0 is the walk's starting focus (or a
/// sentinel that never resolves when the walk started on a non-session
/// row), so wrapping cycles back through the start like classic alt-tab.
/// Cleared by any OTHER key press (see `handle_event`) — the closest a
/// TUI can get to "the modifier was released".
#[derive(Clone, Debug)]
pub(super) struct MruWalk {
    list: Vec<String>,
    pos: usize,
}

/// Pure walk-step picker for the A-; quick-switch. Scans forward from
/// `pos + 1` (wrapping) for the first entry that `resolves` to a live,
/// jumpable session and isn't the currently-focused uid. Returns the new
/// walk position; `None` when nothing else in the ring is reachable.
fn mru_next_walk_target(
    list: &[String],
    pos: usize,
    current: Option<&str>,
    resolves: impl Fn(&str) -> bool,
) -> Option<usize> {
    if list.is_empty() {
        return None;
    }
    let n = list.len();
    let mut p = pos;
    for _ in 0..n {
        p = (p + 1) % n;
        let uid = list[p].as_str();
        if Some(uid) != current && resolves(uid) {
            return Some(p);
        }
    }
    None
}

/// Rows shown in the palette at once ("top ~15 matches").
pub(super) const PALETTE_MAX_RESULTS: usize = 15;

/// What a palette row jumps to. Stored as stable IDs (session uid /
/// workspace id), resolved against the live rows at submit time — a
/// backend reconcile can reorder `App::workspaces` while the modal is
/// open, so indices would misjump (same pattern as `SaveSnapshot`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PaletteTarget {
    Session { uid: String },
    Workspace { ws_id: String },
}

/// One searchable row in the A-p palette, snapshotted at modal open.
#[derive(Clone, Debug)]
pub(crate) struct PaletteCandidate {
    pub target: PaletteTarget,
    pub display: String,
}

/// Pure palette matcher: case-insensitive SUBSTRING filter over
/// `displays`, ranked prefix-matches first, then other substring matches,
/// each group in original (sidebar) order. Empty query = everything in
/// order. Returns indices into `displays`.
pub(super) fn palette_match_indices(query: &str, displays: &[&str]) -> Vec<usize> {
    let q = query.to_lowercase();
    if q.is_empty() {
        return (0..displays.len()).collect();
    }
    rank_prefix_then_substring(displays.len(), |i| {
        let dl = displays[i].to_lowercase();
        if dl.starts_with(&q) {
            Some(true)
        } else if dl.contains(&q) {
            Some(false)
        } else {
            None
        }
    })
}

/// Shared ranking for the type-to-filter pickers (A-p palette, A-O past
/// workspaces): `classify(i)` answers `Some(true)` for a prefix match,
/// `Some(false)` for a plain substring match, `None` for no match. Prefix
/// matches come first, then substring matches, each group keeping the
/// caller's original order.
pub(super) fn rank_prefix_then_substring(
    len: usize,
    mut classify: impl FnMut(usize) -> Option<bool>,
) -> Vec<usize> {
    let mut prefix: Vec<usize> = Vec::new();
    let mut substr: Vec<usize> = Vec::new();
    for i in 0..len {
        match classify(i) {
            Some(true) => prefix.push(i),
            Some(false) => substr.push(i),
            None => {}
        }
    }
    prefix.extend(substr);
    prefix
}

/// One logical line of the A-i info overlay, in plain data so the
/// assembly functions below stay pure/unit-testable. The draw maps each
/// variant to its style (labels DIM, values TEXT, title TEXT+BOLD,
/// status colored by `TaskStatus`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PeekLine {
    /// Headline (task or workspace name): TEXT + BOLD.
    Title(String),
    /// `label: value` — label DIM, value TEXT.
    Field { label: String, value: String },
    /// Task status line — value colored by the status.
    Status { value: String, status: TaskStatus },
    /// Free text (prompt body, session list rows): TEXT.
    Text(String),
    Blank,
}

fn task_status_label(s: &TaskStatus) -> &'static str {
    match s {
        TaskStatus::Running => "running",
        TaskStatus::Blocked => "blocked",
        TaskStatus::Backlog => "backlog",
        TaskStatus::Done => "done",
    }
}

/// Peek body for a bound task: name, status, metadata, and the full
/// brief (the main payload — "what was this agent asked to do").
/// `parent_name` is the resolved parent task's name when the caller
/// could find it; the raw id is shown otherwise.
fn peek_task_lines(task: &TaskEntry, parent_name: Option<&str>) -> Vec<PeekLine> {
    let mut out = vec![
        PeekLine::Title(task.name.clone()),
        PeekLine::Status {
            value: task_status_label(&task.api_status).to_string(),
            status: task.api_status.clone(),
        },
    ];
    if let Some(p) = task.project.as_deref() {
        out.push(PeekLine::Field { label: "Project".into(), value: p.to_string() });
    }
    if let Some(pid) = task.parent_task_id.as_deref() {
        let shown = parent_name.unwrap_or(pid).to_string();
        out.push(PeekLine::Field { label: "Parent".into(), value: shown });
    }
    if let Some(b) = task.wip_branch.as_deref() {
        out.push(PeekLine::Field { label: "Branch".into(), value: b.to_string() });
    }
    out.push(PeekLine::Blank);
    out.push(PeekLine::Field { label: "Brief".into(), value: String::new() });
    match task.prompt.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => {
            for l in p.lines() {
                out.push(PeekLine::Text(l.to_string()));
            }
        }
        None => out.push(PeekLine::Text("(no description)".into())),
    }
    out
}

/// Peek fallback when no task is bound: the workspace's identity plus its
/// session roster. `sessions` rows are `(label, type, status, host)`.
fn peek_workspace_lines(
    name: &str,
    worktree_path: Option<&str>,
    main_repo_path: Option<&str>,
    repo_url: Option<&str>,
    host: &str,
    sessions: &[(String, String, String, String)],
) -> Vec<PeekLine> {
    let mut out = vec![PeekLine::Title(name.to_string())];
    if let Some(p) = worktree_path {
        out.push(PeekLine::Field { label: "Worktree".into(), value: p.to_string() });
    }
    if let Some(p) = main_repo_path {
        out.push(PeekLine::Field { label: "Main repo".into(), value: p.to_string() });
    }
    if let Some(u) = repo_url {
        out.push(PeekLine::Field { label: "Repo".into(), value: u.to_string() });
    }
    out.push(PeekLine::Field { label: "Host".into(), value: host.to_string() });
    out.push(PeekLine::Blank);
    out.push(PeekLine::Field { label: "Sessions".into(), value: String::new() });
    if sessions.is_empty() {
        out.push(PeekLine::Text("(none)".into()));
    } else {
        for (label, stype, status, host) in sessions {
            out.push(PeekLine::Text(format!("{} ({}) \u{2014} {} \u{2014} Host: {}", label, super::symbols::engine_with_name(stype), status, host)));
        }
    }
    out
}

/// Peek header block for a Session cursor: identity + provenance + the
/// last delivered prompt snippet when one is recorded.
fn peek_session_lines(
    label: &str,
    session_type: &str,
    uid: &str,
    host: &str,
    seeded_from: Option<&str>,
    last_delivery: Option<&str>,
) -> Vec<PeekLine> {
    let mut out = vec![
        PeekLine::Field {
            label: if session_type == "bash" { "Shell" } else { "Session" }.into(),
            value: format!("{} ({})", label, super::symbols::engine_with_name(session_type)),
        },
        PeekLine::Field { label: "Uid".into(), value: uid.to_string() },
        PeekLine::Field { label: "Host".into(), value: host.to_string() },
    ];
    if session_type == "bash" { return out; }
    if let Some(s) = seeded_from {
        out.push(PeekLine::Field { label: "Seeded from".into(), value: s.to_string() });
    }
    if let Some(d) = last_delivery {
        out.push(PeekLine::Field { label: "Last prompt".into(), value: d.to_string() });
    }
    out
}

/// Describe the tracked host without substituting the workspace or default host.
fn peek_host(hosts: &crate::hosts::HostsConfig, id: &crate::hosts::HostId) -> String {
    if id.as_str().is_empty() {
        return "unknown".into();
    }
    match hosts.find(id) {
        Some(host) => match &host.transport {
            crate::hosts::HostTransport::SshUnix { ssh_host, .. } if !ssh_host.is_empty() => {
                format!("{} ({})", id, ssh_host)
            }
            _ => id.to_string(),
        },
        None => format!("{} (unknown host; not in hosts.toml)", id),
    }
}

/// One division header row: the division (initiative id) and the section it
/// draws in (`None` = the loose list). A division whose top-level blocks sit
/// in several sections draws a header in each; the section keeps every
/// header its own row, cursor stop and fold.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DivisionKey {
    pub id: String,
    pub section: Option<String>,
}

impl DivisionKey {
    /// The `folded_divisions` key. A loose header keeps the bare initiative
    /// id (the key every header used before headers were per section); a
    /// header in a section uses the JSON pair `[section, id]`.
    pub(crate) fn fold_key(&self) -> String {
        match &self.section {
            None => self.id.clone(),
            Some(sec) => serde_json::to_string(&[sec.as_str(), self.id.as_str()]).unwrap(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Cursor {
    /// Cursor is on a workspace header (by workspace index). In the Task
    /// sub-view it stands for the workspace's task and is a tree row (see
    /// `app/tree.rs`).
    Workspace(usize),
    /// Cursor is on a session within a workspace (workspace index, session index).
    Session(usize, usize),
    /// Cursor is inside the sidebar's `backtests` group (cloud backtest
    /// runs — no workspace, no sessions; see `app/backtests.rs`).
    /// Identified structurally (stem / task_id), not by index, so it
    /// survives rows entering/leaving the group between refreshes.
    Backtest(BacktestCursor),
    /// Cursor is on a sidebar section header (Task sub-view), by section
    /// id — stable across reorders and member churn. Space/Enter fold it,
    /// A-e / A-x / A-J / A-K edit / delete / reorder it, and A-n creates a
    /// workspace inside it. See `app/sections.rs`.
    Section(String),
    /// Cursor is on a division header (Task sub-view).
    /// Space/Enter fold it; no terminal behind it.
    Division(DivisionKey),
    /// Cursor is on a Team sub-view header (`team:<id>`, `member:<id>` or
    /// the unassigned group; app/team_view.rs). Space/Enter fold it.
    Org(String),
}

/// Which row of the `backtests` group the cursor is on. Space/Enter (which
/// have no PTY to go to here) toggle the fold of the group / a fleet.
#[derive(Clone, Debug, PartialEq)]
pub enum BacktestCursor {
    /// The `backtests` group header.
    Group,
    /// A fleet row (runs sharing this label stem).
    Fleet(String),
    /// A single run row, by task id.
    Run(String),
}

/// Which sidebar column the cursor is navigating. `Main` is the only rendered
/// sidebar; `Continuous` remains for compatibility with old cursor state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarColumn {
    Main,
    Continuous,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SidebarView {
    Status,
    /// The work tree (`app/tree.rs`), titled "Workspaces": sections,
    /// divisions, workspaces with their sessions. The name and the persisted
    /// `"task"` value predate the removal of the task level (2026-11-05).
    Task,
    /// Teams and members (app/team_view.rs); the Task tree when the org
    /// model isn't live.
    Team,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ViewMode {
    Sessions,
    Planning,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum VisualItem {
    WorkspaceHeader(usize),
    Session(usize, usize),
    Separator,
    /// Closing boundary of a sidebar section, including the final section.
    SectionEnd,
    /// Header row for a workflow grouping, followed by its participant Sessions.
    WorkflowHeader { ws_idx: usize, run_id: String },
    /// Continuous Tasks: header row for the continuous-session
    /// group, sorted to the bottom of the sidebar. Emitted only
    /// when at least one session carries a `continuous_task_id`.
    /// Sessions tagged continuous follow until the end of the
    /// group. Non-selectable. See
    /// DESIGN_CONTINUOUS_TASKS.md §12.
    ContinuousHeader,
    /// A continuous org-model team block in the Task sidebar.
    ContinuousTeamHeader(String),
    /// A selectable session row inside a continuous org-model team block.
    ContinuousTeamSession(usize, usize),
    /// Cloud-backtests group header, appended at the bottom of the
    /// sidebar when any backtest row is live. SELECTABLE
    /// (unlike `ContinuousHeader`) so Space/Enter can fold the group.
    BacktestHeader,
    /// A fleet row inside the backtests group: ≥2 runs sharing a label
    /// stem, rendered as one line (collapsed by default). Selectable.
    BacktestFleet(String),
    /// One backtest run. `depth` is 1 for fleet members (indented under
    /// their fleet row), 0 for singletons. Selectable (A-i peeks it).
    BacktestRun { task_id: String, depth: u8 },
    /// Sidebar section header (Task sub-view only). Selectable; its member
    /// workspaces follow until the next section header / separator unless
    /// the section is folded. See doc/sidebar-sections.md.
    SectionHeader(String),
    /// A division's header (Task sub-view): groups the top-level blocks of
    /// the division's tree within one section (or the loose list).
    /// Selectable; Space/Enter fold it. See `app/tree.rs`.
    DivisionHeader(DivisionKey),
    /// Team sub-view header (app/team_view.rs): `team:<id>`, `member:<id>`
    /// or the unassigned group. Not a cursor stop.
    OrgHeader { key: String, depth: u8 },
}

/// One row in the legacy continuous grouping helper. A continuous-task orchestrator (`depth == 0`)
/// followed by the subtasks it spawned (`depth == 1`, matched by
/// `managed_by_uid`). Carries `(ws_idx, sess_idx)` exactly like
/// `VisualItem::Session`, so the cursor + `active_session()` resolve a row
/// identically; `depth` only drives render indentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContinuousRow {
    pub ws_idx: usize,
    pub sess_idx: Option<usize>,
    pub depth: u8,
}

impl ContinuousRow {
    pub(super) fn cursor(&self) -> Cursor {
        self.sess_idx.map_or(Cursor::Workspace(self.ws_idx), |si| Cursor::Session(self.ws_idx, si))
    }
    fn visual_item(&self) -> VisualItem {
        self.sess_idx.map_or(VisualItem::WorkspaceHeader(self.ws_idx), |si| VisualItem::Session(self.ws_idx, si))
    }
}

/// Uid of the session the cursor currently selects, if it's on a session row
/// that resolves to a live session. This is the clear-on-focus target for
/// `notify_user` alerts (`reap_and_clear_alerts`). Pure so it can be
/// unit-tested without standing up a full `App`.
pub(super) fn cursor_selected_session_uid<'a>(
    cursor: &Cursor,
    workspaces: &'a [Workspace],
) -> Option<&'a str> {
    match cursor {
        Cursor::Session(wi, si) => workspaces
            .get(*wi)
            .and_then(|ws| ws.sessions.get(*si))
            .map(|ts| ts.uid.as_str()),
        _ => None,
    }
}

/// Per-filter-pass indexes. The board text and attachment cache key used to
/// be rebuilt for every row (and again for every team header's sessions).
struct SidebarFilterMatcher<'a> {
    app: &'a App,
    query: &'a str,
    matching_items: Vec<&'a serde_json::Value>,
    tasks: HashMap<&'a str, &'a TaskEntry>,
    matches: std::cell::RefCell<HashMap<VisualItem, bool>>,
    members: std::cell::RefCell<HashMap<(usize, usize), Option<String>>>,
    attachments: std::cell::OnceCell<std::rc::Rc<super::orgchart_teams::Attachments>>,
    tree: std::cell::OnceCell<std::rc::Rc<super::tree::TaskTree>>,
}

impl<'a> SidebarFilterMatcher<'a> {
    fn new(app: &'a App, query: &'a str) -> Self {
        let matching_items = app.org.filter_items.iter().flat_map(|(board, items)| {
            items.iter().filter(move |item| filter_item_matches(board, item, query))
        }).collect();
        let mut tasks = HashMap::new();
        for task in &app.tasks {
            if let Some(id) = task.task_id.as_deref() { tasks.entry(id).or_insert(task); }
        }
        Self { app, query, matching_items, tasks, matches: Default::default(), members: Default::default(), attachments: Default::default(), tree: Default::default() }
    }

    fn matches(&self, item: &VisualItem) -> bool {
        if let Some(&result) = self.matches.borrow().get(item) { return result; }
        let result = self.app.visual_item_matches_with(item, self.query, self);
        self.matches.borrow_mut().insert(item.clone(), result);
        result
    }

    fn unfolded_tree(&self) -> std::rc::Rc<super::tree::TaskTree> {
        self.tree.get_or_init(|| self.app.task_tree_unfolded()).clone()
    }

    fn session_member_id(&self, wi: usize, si: usize) -> Option<String> {
        if let Some(result) = self.members.borrow().get(&(wi, si)) { return result.clone(); }
        let result = (|| {
            let ts = self.app.workspaces.get(wi)?.sessions.get(si)?;
            let snap = self.app.org_live()?;
            let daemon = snap.host_daemons.get(ts.host_id.as_str())?;
            self.attachments.get_or_init(|| self.app.session_attachments(snap))
                .for_session(snap, ts).and_then(|(attach, _)| match attach {
                    super::orgchart_teams::Attach::Member(id) => Some(id.clone()),
                    super::orgchart_teams::Attach::Team(_) => None,
                }).or_else(|| snap.member_by_session(daemon, &ts.uid).map(|m| m.id.clone()))
        })();
        self.members.borrow_mut().insert((wi, si), result.clone());
        result
    }
}

impl App {
    /// True iff the session with this uid has a pending `notify_user` alert.
    pub(crate) fn session_has_alert(&self, uid: &str, host: &crate::hosts::HostId) -> bool {
        self.owner_alert_rows.contains_key(&(host.clone(), uid.to_string()))
            || (*host == crate::hosts::HostId::local() && self.alerts.contains_key(uid))
    }

    /// Record an attention alert for `uid` and fire the desktop notification.
    /// Called by the `notify_user` control-socket handler. Idempotent on the
    /// uid — a second alert just overwrites the message and re-notifies.
    pub(crate) fn raise_alert(&mut self, uid: &str, label: &str, message: &str) {
        self.alerts.insert(uid.to_string(), message.to_string());
        notify_user_alert(label, message);
        self.needs_redraw = true;
    }

    /// Drive the blink: when any alert is pending, force a redraw on each phase
    /// flip so the indicator keeps pulsing even while the alerting session is
    /// idle. Cheap no-op when `alerts` is empty (the common case). Called once
    /// per main-loop iteration.
    pub fn tick_alerts(&mut self) {
        if self.alerts.is_empty() && self.owner_alert_rows.is_empty() {
            return;
        }
        let frame = self.alert_frame();
        if frame != self.last_alert_frame {
            self.last_alert_frame = frame;
            self.needs_redraw = true;
        }
    }

    /// Repaint when an idle session's AGE BUCKET changes. Idle sessions
    /// emit no PTY events, so without this the afterglow→settled→stale
    /// indicator transitions (and the status-bar rollup color) would only
    /// render on the next unrelated redraw. Throttled to ~1 Hz and only
    /// flips `needs_redraw` when the fingerprint of `(uid, bucket)` pairs
    /// actually changes — bucket boundaries are minutes apart, so this
    /// never becomes a busy-repaint. Called once per main-loop iteration.
    pub fn tick_idle_ages(&mut self) {
        let now = Instant::now();
        if self
            .last_idle_bucket_check
            .is_some_and(|t| now.duration_since(t) < Duration::from_secs(1))
        {
            return;
        }
        self.last_idle_bucket_check = Some(now);
        // FNV-1a over each idle session's uid + bucket discriminant. Any
        // session entering/leaving Idle also perturbs the fingerprint, but
        // those paths already set `needs_redraw` themselves — this only
        // needs to catch pure age progression.
        const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
        let mut fp = FNV_OFFSET;
        let mut mix = |byte: u64| fp = (fp ^ byte).wrapping_mul(FNV_PRIME);
        for ws in self.workspaces.iter().filter(|w| !w.is_closed) {
            for ts in &ws.sessions {
                if ts.status != SessionStatus::Idle || ts.session.exited {
                    continue;
                }
                for b in ts.uid.as_bytes() {
                    mix(*b as u64);
                }
                mix(idle_age_bucket_at(ts.idle_since, now) as u64 + 1);
            }
        }
        drop(mix);
        if fp != self.idle_bucket_fingerprint {
            self.idle_bucket_fingerprint = fp;
            self.needs_redraw = true;
        }
    }

    /// Clear an alert once the user selects its session, and reap alerts whose
    /// session no longer exists (so a dead uid can't keep the blink — and thus
    /// the forced redraws — alive forever). Called once per main-loop iteration;
    /// gated on a non-empty `alerts` map so it's free in the common case.
    pub fn reap_and_clear_alerts(&mut self) {
        self.apply_pending_sidebar_assignments();
        // Bind delayed adoption and replacement continuous ticks to retained alerts.
        if !self.owner_alerts.is_empty() { self.sync_owner_alert_indicators(); }
        if self.alerts.is_empty() && self.owner_alerts.is_empty() {
            return;
        }
        // Clear-on-focus: the chosen semantics are "selecting the session's
        // sidebar row counts as focusing it" (attach selects first, so it's
        // covered too). Resolve the uid first and drop the workspaces borrow
        // before mutating `alerts`.
        let selected = match self.cursor {
            Cursor::Session(wi, si) => self.workspaces.get(wi).and_then(|w| w.sessions.get(si))
                .map(|s| (s.uid.clone(), s.host_id.clone())),
            _ => None,
        };
        if let Some((uid, host)) = selected {
            self.acknowledge_owner_alerts_for_row(&uid, &host);
            if host == crate::hosts::HostId::local() && self.alerts.remove(&uid).is_some() {
                self.needs_redraw = true;
            }
        }
        // Reap alerts for sessions that have since gone away.
        if !self.alerts.is_empty() {
            let live: HashSet<&str> = self
                .workspaces
                .iter()
                .flat_map(|ws| ws.sessions.iter().map(|ts| ts.uid.as_str()))
                .collect();
            let before = self.alerts.len();
            self.alerts.retain(|uid, _| live.contains(uid.as_str()));
            if self.alerts.len() != before {
                self.needs_redraw = true;
            }
        }
    }

    /// Stable re-sort that floats pinned workspaces to the top
    /// immediately after a pin toggle (the full status-ranked sort
    /// re-runs on the next `reconcile_tasks`, which applies the same
    /// pinned-first key). Stability preserves the existing status order
    /// within both the pinned and unpinned groups. The cursor is
    /// re-resolved by workspace id / session uid so it stays on the
    /// same row across the reorder.
    pub(super) fn resort_workspaces_for_pin(&mut self) {
        let (saved_ws_id, saved_uid) = match &self.cursor {
            Cursor::Session(wi, si) => (
                self.workspaces.get(*wi).map(|w| w.id.clone()),
                self.workspaces
                    .get(*wi)
                    .and_then(|w| w.sessions.get(*si))
                    .map(|s| session_key(&s.host_id, &s.uid)),
            ),
            Cursor::Workspace(wi) => (self.workspaces.get(*wi).map(|w| w.id.clone()), None),
            // Backtest rows live outside the workspace list — the reorder
            // can't move them, so the cursor needs no re-resolution.
            Cursor::Backtest(_) | Cursor::Section(_) | Cursor::Division(_) | Cursor::Org(_) => (None, None),
        };
        self.workspaces.sort_by_key(|w| !w.pinned);
        if let Some(id) = saved_ws_id {
            if let Some(wi) = self.workspaces.iter().position(|w| w.id == id) {
                self.cursor = if let Some(key) = saved_uid {
                    match self.workspaces[wi]
                        .sessions
                        .iter()
                        .position(|s| s.host_id == key.0 && s.uid == key.1)
                    {
                        Some(si) => Cursor::Session(wi, si),
                        None => Cursor::Workspace(wi),
                    }
                } else {
                    Cursor::Workspace(wi)
                };
            }
        }
        self.clamp_cursor();
    }

    /// Clamp cursor so it points to a valid item.
    pub(super) fn clamp_cursor(&mut self) {
        // Backtest cursors are validated against the live rows/groups, not
        // the workspace list (their group renders even with zero
        // workspaces). Vanished target → step up: run → its fleet if it
        // still exists → the group header → first workspace.
        if let Cursor::Backtest(bc) = &self.cursor {
            if self.backtest_rows.is_empty() {
                self.cursor = Cursor::Workspace(0);
                self.clamp_cursor();
                return;
            }
            // Validate against the group's VISIBLE rows (fold state counts:
            // a run whose fleet just folded — or formed around it — is no
            // longer a row the cursor can sit on).
            let mut rows = Vec::new();
            self.append_backtest_items(&mut rows);
            let visible = rows.iter().any(|item| match (bc, item) {
                (BacktestCursor::Group, VisualItem::BacktestHeader) => true,
                (BacktestCursor::Fleet(stem), VisualItem::BacktestFleet(s)) => {
                    stem == s
                }
                (
                    BacktestCursor::Run(tid),
                    VisualItem::BacktestRun { task_id, .. },
                ) => tid == task_id,
                _ => false,
            });
            if !visible {
                self.cursor = Cursor::Backtest(BacktestCursor::Group);
            }
            return;
        }
        // A section header is valid regardless of the workspace list (an
        // empty section still renders); a deleted section falls back.
        if let Cursor::Section(id) = &self.cursor {
            if self.section_index(id).is_none() {
                self.cursor = Cursor::Workspace(0);
            }
            return;
        }
        // A division header that no longer draws (its blocks closed, or the
        // initiative is no longer a division) falls back to the first row.
        if let Cursor::Org(key) = &self.cursor {
            if self.tree_view() && key.starts_with("sidebar:") {
                let tree = self.task_tree_shared();
                if !tree.items.iter().any(|item| matches!(item, VisualItem::OrgHeader { key: row, .. } if row == key)) {
                    self.cursor = tree.items.iter().find_map(|item| match item {
                        VisualItem::Session(wi, si) | VisualItem::ContinuousTeamSession(wi, si) => Some(Cursor::Session(*wi, *si)),
                        VisualItem::WorkspaceHeader(wi) => Some(Cursor::Workspace(*wi)),
                        VisualItem::SectionHeader(id) => Some(Cursor::Section(id.clone())),
                        _ => None,
                    }).unwrap_or(Cursor::Workspace(0));
                }
                return;
            }
            self.clamp_org_cursor();
            return;
        }
        if let Cursor::Division(key) = &self.cursor {
            let tree = self.task_tree_shared();
            let items = &tree.items;
            if !items.iter().any(|vi| matches!(vi, VisualItem::DivisionHeader(d) if d == key)) {
                // The same division's header in another section, else the
                // first workspace.
                let same = items.iter().find_map(|vi| match vi {
                    VisualItem::DivisionHeader(d) if d.id == key.id => Some(Cursor::Division(d.clone())),
                    _ => None,
                });
                self.cursor = same
                    .or_else(|| items.iter().find_map(|vi| match vi {
                        VisualItem::WorkspaceHeader(wi) => Some(Cursor::Workspace(*wi)),
                        _ => None,
                    }))
                    .unwrap_or(Cursor::Workspace(0));
                if !matches!(self.cursor, Cursor::Division(_)) {
                    self.clamp_cursor();
                }
            }
            return;
        }
        if self.workspaces.is_empty() {
            self.cursor = Cursor::Workspace(0);
            return;
        }
        let max = self.workspaces.len() - 1;
        match &self.cursor {
            Cursor::Workspace(wi) => {
                if *wi > max {
                    self.cursor = Cursor::Workspace(max);
                }
            }
            Cursor::Session(wi, si) => {
                let wi = *wi;
                let si = *si;
                if wi > max {
                    self.cursor = Cursor::Workspace(max);
                } else if self.workspaces[wi].sessions.is_empty() {
                    self.cursor = Cursor::Workspace(wi);
                } else if si >= self.workspaces[wi].sessions.len() {
                    self.cursor =
                        Cursor::Session(wi, self.workspaces[wi].sessions.len() - 1);
                }
            }
            // Fully handled by the early-returns at the top of this fn.
            Cursor::Backtest(_) | Cursor::Section(_) | Cursor::Division(_) | Cursor::Org(_) => {}
        }
    }

    /// Build visual items for the current main sidebar view, including cloud
    /// backtests.
    pub(super) fn visual_items(&self) -> Vec<VisualItem> {
        let mut items = match self.sidebar_view {
            SidebarView::Status => self.visual_items_status(),
            SidebarView::Task => self.visual_items_task(),
            SidebarView::Team => self.visual_items_team(),
        };
        self.append_backtest_items(&mut items);
        self.filter_visual_items(items)
    }

    /// Apply the sidebar filter (A-/) to a row list.
    pub(super) fn filter_visual_items(&self, mut items: Vec<VisualItem>) -> Vec<VisualItem> {
        if let Some(query) = self.sidebar_filter.as_deref() {
            let query = query.to_lowercase();
            // Workspaces and Team views keep every row visible so a selected
            // item/task dims unrelated work instead of changing the tree's
            // geometry. Status keeps the older hide-only search behavior.
            if self.sidebar_filter_dim && matches!(self.sidebar_view, SidebarView::Task | SidebarView::Team) {
                return items;
            }
            let matcher = SidebarFilterMatcher::new(self, &query);
            items.retain(|item| matcher.matches(item));
            while matches!(items.first(), Some(VisualItem::Separator)) {
                items.remove(0);
            }
            while matches!(items.last(), Some(VisualItem::Separator)) {
                items.pop();
            }
        }
        items
    }

    /// Legacy backtest rows helper retained for compatibility callers.
    pub(super) fn continuous_backtest_items(&self) -> Vec<VisualItem> {
        let mut items = Vec::new();
        self.append_backtest_items(&mut items);
        if let Some(query) = self.sidebar_filter.as_deref() {
            let query = query.to_lowercase();
            items.retain(|item| self.visual_item_matches(item, &query));
            while matches!(items.first(), Some(VisualItem::Separator)) {
                items.remove(0);
            }
            while matches!(items.last(), Some(VisualItem::Separator)) {
                items.pop();
            }
        }
        items
    }

    pub(super) fn visual_item_matches(&self, item: &VisualItem, query: &str) -> bool {
        SidebarFilterMatcher::new(self, query).matches(item)
    }

    fn visual_item_matches_with(&self, item: &VisualItem, query: &str, matcher: &SidebarFilterMatcher<'_>) -> bool {
        let contains = |s: &str| s.to_lowercase().contains(query);
        let task_matches = |id: &str| contains(id)
            || matcher.tasks.get(id).is_some_and(|t| contains(&t.name))
            || self.planning.placements.get(id).is_some_and(|placement| self.placement_matches(placement, query, &contains));
        let session_holds_query = |wi: usize, si: usize| {
            let Some(ts) = self.workspaces.get(wi).and_then(|w| w.sessions.get(si)) else { return false; };
            matcher.matching_items.iter().any(|item| {
                // Include board item links/job metadata as well as the
                // display fields: task placement links are the bridge from
                // a planning task to its board item.
                item["holders"].as_array().into_iter().flatten().any(|h| {
                    let daemon = self.org_live().and_then(|s| s.host_daemons.get(ts.host_id.as_str())).map(String::as_str);
                    holder_session_matches(h, daemon, &ts.uid)
                        || h["member_id"].as_str().is_some_and(|member_id| matcher.session_member_id(wi, si).as_deref() == Some(member_id))
                })
            })
        };
        match item {
            // A workspace row stands for its tasks: their names match too.
            VisualItem::WorkspaceHeader(wi) => self.workspaces.get(*wi).is_some_and(|w| contains(&w.name))
                || (if self.tree_view() {
                    matcher.unfolded_tree().roots.get(wi).is_some_and(|ids| ids.iter().any(|id| task_matches(id)))
                } else {
                    self.workspace_tasks(*wi).iter().any(|id| task_matches(id))
                })
                || self.workspaces.get(*wi).is_some_and(|w| w.sessions.iter().enumerate().any(|(si, _)| session_holds_query(*wi, si))),
            VisualItem::Session(wi, si) | VisualItem::ContinuousTeamSession(wi, si) => self.workspaces.get(*wi).and_then(|w| w.sessions.get(*si)).is_some_and(|s| {
                contains(&s.label)
                    || s.task_id.as_deref().is_some_and(task_matches)
                    || session_holds_query(*wi, *si)
            }),
            VisualItem::WorkflowHeader { run_id, .. } => contains(run_id),
            VisualItem::SectionHeader(id) => self.section_by_id(id).is_some_and(|s| contains(&s.name) || contains(id)),
            VisualItem::DivisionHeader(key) => self.planning.division(&key.id).is_some_and(|d| contains(&d.name)) || contains(&key.id),
            VisualItem::BacktestHeader => contains("backtest") || self.backtest_rows.iter().any(|r| contains(&r.label)),
            VisualItem::BacktestFleet(stem) => contains(stem),
            VisualItem::BacktestRun { task_id, .. } => self.backtest_rows.iter().find(|r| r.task_id == *task_id).is_some_and(|r| contains(&r.label) || contains(task_id)),
            VisualItem::OrgHeader { key, .. } => self.tree_view().then(|| matcher.unfolded_tree())
                .and_then(|tree| tree.org_labels.get(key).cloned())
                .is_some_and(|label| contains(&label)) || contains(&self.org_header_text(key))
                || self.org_header_holds_query(key, &contains, matcher),
            VisualItem::ContinuousHeader | VisualItem::ContinuousTeamHeader(_) | VisualItem::Separator | VisualItem::SectionEnd => false,
        }
    }

    fn placement_matches<F: Fn(&str) -> bool>(&self, placement: &serde_json::Value, query: &str, contains: &F) -> bool {
        let mut values = Vec::new();
        for key in ["board", "group_id", "group", "n", "title", "item_id"] {
            if let Some(value) = placement.get(key) {
                values.push(value.as_str().map(str::to_owned).unwrap_or_else(|| value.to_string()));
            }
        }
        values.iter().any(|value| contains(value)) || placement.to_string().to_lowercase().contains(query)
    }

    fn org_header_holds_query<F: Fn(&str) -> bool>(
        &self,
        key: &str,
        contains: &F,
        matcher: &SidebarFilterMatcher<'_>,
    ) -> bool {
        let Some(snap) = self.org_live() else { return false; };
        let workspace_team = key.strip_prefix("sidebar:team:")
            .and_then(|s| serde_json::from_str::<(String, Option<String>)>(s).ok());
        let (kind, id) = match &workspace_team {
            Some((id, _)) => ("team", id.as_str()),
            None => key.split_once(':').unwrap_or(("", "")),
        };
        if kind == "member" {
            let Some(member) = snap.member(id) else { return false; };
            if contains(&member.id) || contains(&member.handle) || member.aliases.iter().any(|a| contains(a)) { return true; }
            return self.workspaces.iter().enumerate().any(|(wi, ws)| ws.sessions.iter().enumerate().any(|(si, _)| {
                matcher.matches(&VisualItem::Session(wi, si))
                    && matcher.session_member_id(wi, si).as_deref() == Some(member.id.as_str())
            }));
        }
        if kind == "team" {
            let Some(team) = snap.team(id) else { return false; };
            if contains(&team.id) || contains(&team.slug) || contains(&team.name) { return true; }
            return self.workspaces.iter().enumerate().any(|(wi, ws)| ws.sessions.iter().enumerate().any(|(si, _)| {
                matcher.matches(&VisualItem::Session(wi, si))
                    && matcher.session_member_id(wi, si).is_some_and(|member| team.lead_member_id.as_deref() == Some(member.as_str())
                        || team.members.iter().any(|membership| membership.member_id == member))
            }));
        }
        false
    }

    pub(super) fn sidebar_cursor_index(&self, items: &[VisualItem]) -> Option<usize> {
        items.iter().position(|item| match (&self.cursor, item) {
            (Cursor::Workspace(a), VisualItem::WorkspaceHeader(b)) => a == b,
            (Cursor::Session(a, b), VisualItem::Session(c, d) | VisualItem::ContinuousTeamSession(c, d)) => a == c && b == d,
            (Cursor::Section(a), VisualItem::SectionHeader(b)) => a == b,
            (Cursor::Division(a), VisualItem::DivisionHeader(b)) => a == b,
            (Cursor::Org(a), VisualItem::OrgHeader { key: b, .. }) => a == b,
            (Cursor::Backtest(BacktestCursor::Group), VisualItem::BacktestHeader) => true,
            (Cursor::Backtest(BacktestCursor::Fleet(a)), VisualItem::BacktestFleet(b)) => a == b,
            (Cursor::Backtest(BacktestCursor::Run(a)), VisualItem::BacktestRun { task_id: b, .. }) => a == b,
            _ => false,
        })
    }

    /// Append the `backtests` group: a header (with rollup counts when
    /// folded), then — expanded — fleet rows (each folding its members)
    /// and singleton runs. Nothing is appended when no backtest row is
    /// live, so the sidebar is byte-identical to pre-feature.
    fn append_backtest_items(&self, items: &mut Vec<VisualItem>) {
        if self.backtest_rows.is_empty() {
            return;
        }
        if !items.is_empty() {
            items.push(VisualItem::Separator);
        }
        items.push(VisualItem::BacktestHeader);
        if self.backtests_folded {
            return;
        }
        for group in group_backtest_rows(&self.backtest_rows) {
            match group {
                BacktestGroupItem::Single(i) => items.push(VisualItem::BacktestRun {
                    task_id: self.backtest_rows[i].task_id.clone(),
                    depth: 0,
                }),
                BacktestGroupItem::Fleet { stem, members } => {
                    let unfolded = self.backtest_unfolded_fleets.contains(&stem);
                    items.push(VisualItem::BacktestFleet(stem));
                    if unfolded {
                        for i in members {
                            items.push(VisualItem::BacktestRun {
                                task_id: self.backtest_rows[i].task_id.clone(),
                                depth: 1,
                            });
                        }
                    }
                }
            }
        }
    }

    /// Space/Enter while the cursor is inside the backtests group: fold or
    /// unfold what the cursor is on (the group header, or a fleet row). A
    /// run row folds its enclosing fleet — so Space anywhere in an expanded
    /// fleet collapses it without first navigating up. Returns whether
    /// anything toggled (the input path uses this to decide consumption).
    pub(super) fn toggle_backtest_fold(&mut self) -> bool {
        let cursor = match &self.cursor {
            Cursor::Backtest(c) => c.clone(),
            _ => return false,
        };
        match cursor {
            BacktestCursor::Group => {
                self.backtests_folded = !self.backtests_folded;
            }
            BacktestCursor::Fleet(stem) => {
                if !self.backtest_unfolded_fleets.remove(&stem) {
                    self.backtest_unfolded_fleets.insert(stem);
                }
            }
            BacktestCursor::Run(task_id) => {
                let Some(stem) = self
                    .backtest_rows
                    .iter()
                    .find(|r| r.task_id == task_id)
                    .and_then(|row| {
                        group_backtest_rows(&self.backtest_rows)
                            .into_iter()
                            .find_map(|g| match g {
                                BacktestGroupItem::Fleet { stem, members }
                                    if members.iter().any(|&i| {
                                        self.backtest_rows[i].task_id == row.task_id
                                    }) =>
                                {
                                    Some(stem)
                                }
                                _ => None,
                            })
                    })
                else {
                    return false; // singleton run — nothing to fold
                };
                self.backtest_unfolded_fleets.remove(&stem);
                self.cursor = Cursor::Backtest(BacktestCursor::Fleet(stem));
            }
        }
        self.needs_redraw = true;
        true
    }

    /// Status view: flat list of sessions grouped by status.
    /// Running sessions first, then idle, then workspaces with no sessions.
    /// Past workspaces (closed / all-tasks-done) are hidden — open the
    /// A-O picker to reach them.
    ///
    pub(super) fn visual_items_status(&self) -> Vec<VisualItem> {
        let mut running: Vec<VisualItem> = Vec::new();
        let mut idle: Vec<VisualItem> = Vec::new();
        let mut no_session: Vec<VisualItem> = Vec::new();

        for (wi, ws) in self.workspaces.iter().enumerate() {
            if ws.is_closed || self.is_past_workspace(wi) {
                continue;
            }
            if ws.sessions.is_empty() {
                no_session.push(VisualItem::WorkspaceHeader(wi));
            } else {
                for si in 0..ws.sessions.len() {
                    let item = VisualItem::Session(wi, si);
                    match ws.sessions[si].status {
                        SessionStatus::Running => running.push(item),
                        SessionStatus::Idle => idle.push(item),
                    }
                }
            }
        }

        let mut items = Vec::new();
        items.extend(running);
        if !items.is_empty() && (!idle.is_empty() || !no_session.is_empty()) {
            items.push(VisualItem::Separator);
        }
        items.extend(idle);
        if !items.is_empty() && !no_session.is_empty() {
            if !matches!(items.last(), Some(VisualItem::Separator)) {
                items.push(VisualItem::Separator);
            }
        }
        items.extend(no_session);
        items
    }

    /// Task view: workspace headers with sessions indented underneath.
    /// Sessions grouped by workflow run appear contiguously under a workflow
    /// subheader. Standalone sessions render first; each workflow group
    /// follows. Past workspaces are hidden — reachable via the A-O picker.
    /// Task sub-view rows: the nested work tree (`app/tree.rs`).
    pub(super) fn visual_items_task(&self) -> Vec<VisualItem> {
        self.task_tree_shared().items.clone()
    }

    /// `parent_task_id` of any task in the last planning snapshot, whatever
    /// its status. `Some(None)` = top-level; `None` = not in the snapshot.
    pub(crate) fn planning_task_parent(&self, task_id: &str) -> Option<Option<String>> {
        self.sidebar_task_parents.get(task_id).cloned()
    }

    /// `(task, parent)` for every subtask in the last planning snapshot.
    pub(crate) fn planning_task_edges(&self) -> impl Iterator<Item = (&str, &str)> {
        self.sidebar_task_parents
            .iter()
            .filter_map(|(task, parent)| Some((task.as_str(), parent.as_deref()?)))
    }

    /// Map each session task_id to its `parent_task_id`, including Done tasks.
    /// The respawn-robust link a continuous subtask keeps to its orchestrator:
    /// the orchestrator session's uid changes when it respawns (fresh context /
    /// restart), but the TASK tree doesn't, so a subtask's `parent_task_id`
    /// still points at the orchestrator's task.
    pub(super) fn task_parent_map(&self) -> std::collections::HashMap<&str, &str> {
        self.sidebar_task_parents
            .iter()
            .filter_map(|(task, parent)| Some((task.as_str(), parent.as_deref()?)))
            .chain(self.tasks.iter().filter_map(|t| {
                Some((t.task_id.as_deref()?, t.parent_task_id.as_deref()?))
            }))
            .collect()
    }

    /// Older adopted orchestrator rows sometimes lack task_id. The planning
    /// workspace binding is authoritative; labels and old manager UIDs aren't.
    pub(super) fn continuous_planning_task<'a>(&'a self, ws: &'a Workspace, ts: &'a TerminalSession) -> Option<&'a str> {
        ts.task_id.as_deref().or_else(|| self.tasks.iter().find(|t|
            t.is_continuous && t.workspace_id.as_deref() == Some(ws.id.as_str()))
            .and_then(|t| t.task_id.as_deref()))
    }

    /// Sessionless workspaces stay reachable under their owning orchestrator.
    /// Resolve all bound tasks through the planning tree. Ambiguous/shared or
    /// orphaned workspaces remain in main; closed workspaces never reappear.
    pub(super) fn continuous_empty_workspace_owners(&self) -> std::collections::HashMap<usize, (usize, usize)> {
        use std::collections::{HashMap, HashSet};
        let mut anchors = HashMap::new();
        for (wi, ws) in self.workspaces.iter().enumerate().filter(|(_, w)| !w.is_closed) {
            for (si, ts) in ws.sessions.iter().enumerate().filter(|(_, s)| s.continuous_task_id.is_some()) {
                if let Some(task) = self.continuous_planning_task(ws, ts) {
                    let key = (&ws.host_id, task);
                    if !ts.session.exited || !anchors.contains_key(&key) { anchors.insert(key, (wi, si)); }
                }
            }
        }
        let parents = self.task_parent_map();
        let mut bound: HashMap<&str, Vec<&str>> = HashMap::new();
        for t in &self.tasks {
            if let (Some(ws), Some(task)) = (t.workspace_id.as_deref(), t.task_id.as_deref()) {
                bound.entry(ws).or_default().push(task);
            }
        }
        let mut result = HashMap::new();
        for (wi, ws) in self.workspaces.iter().enumerate().filter(|(_, w)| !w.is_closed && w.sessions.is_empty()) {
            let Some(tasks) = bound.get(ws.id.as_str()) else { continue; };
            let mut owner = None;
            let mut ambiguous = false;
            for task in tasks {
                let mut at = *task;
                let mut seen = HashSet::new();
                let found = loop {
                    if !seen.insert(at) { break None; }
                    if let Some(anchor) = anchors.get(&(&ws.host_id, at)) { break Some(*anchor); }
                    let Some(parent) = parents.get(at) else { break None; };
                    at = parent;
                };
                if found.is_none() || (owner.is_some() && owner != found) { ambiguous = true; break; }
                owner = found;
            }
            if !ambiguous { if let Some(owner) = owner { result.insert(wi, owner); } }
        }
        result
    }

    /// The set of `(ws_idx, sess_idx)` that belong to a continuous orchestrator's
    /// tree: an orchestrator itself (`continuous_task_id`), or a subtask of one
    /// — matched by `managed_by_uid == orchestrator.uid` (a direct child of the
    /// CURRENT orchestrator session) OR by task-tree parent
    /// (`parent_task_id == orchestrator.task_id`, which survives a respawn that
    /// minted a new session uid — the latter is why BUG-007/008, spawned by a
    /// prior orchestrator instance, still group under the live orchestrator)
    /// OR an agent-spawned session bound to the orchestrator's OWN task
    /// (`managed_by_uid.is_some() && task_id == orchestrator.task_id` — the
    /// momentum-detective shape: ephemeral workers spawned with no subtask,
    /// so they share the orchestrator's task and worktree). Without that
    /// third rule a worker spawned by a PRIOR orchestrator instance fell
    /// out of the column into the main sidebar the moment the scheduler
    /// respawned its parent (its `managed_by_uid` now names a dead uid,
    /// and there is no `parent_task_id` to fall back on).
    ///
    /// This matching set is retained for the legacy grouping helper. Main
    /// sidebar builders now keep these sessions visible.
    pub(super) fn continuous_members(&self) -> std::collections::HashSet<(usize, usize)> {
        use std::collections::HashSet;
        let mut orch_uids: HashSet<&str> = HashSet::new();
        let mut orch_tasks: HashSet<&str> = HashSet::new();
        for ws in &self.workspaces {
            if ws.is_closed {
                continue;
            }
            for ts in &ws.sessions {
                if ts.continuous_task_id.is_some() {
                    orch_uids.insert(ts.uid.as_str());
                    if let Some(t) = self.continuous_planning_task(ws, ts) {
                        orch_tasks.insert(t);
                    }
                }
            }
        }
        let parent_of = self.task_parent_map();
        let mut keys: HashSet<(usize, usize)> = HashSet::new();
        for (wi, ws) in self.workspaces.iter().enumerate() {
            if ws.is_closed {
                continue;
            }
            for (si, ts) in ws.sessions.iter().enumerate() {
                let by_uid = ts
                    .managed_by_uid
                    .as_deref()
                    .is_some_and(|u| orch_uids.contains(u));
                let by_task = ts
                    .task_id
                    .as_deref()
                    .and_then(|t| parent_of.get(t).copied())
                    .is_some_and(|p| orch_tasks.contains(p));
                let by_same_task = ts.managed_by_uid.is_some()
                    && ts.continuous_task_id.is_none()
                    && ts
                        .task_id
                        .as_deref()
                        .is_some_and(|t| orch_tasks.contains(t));
                if ts.continuous_task_id.is_some() || by_uid || by_task || by_same_task {
                    keys.insert((wi, si));
                }
            }
        }
        keys
    }

    /// Build legacy continuous grouping rows (DESIGN_CONTINUOUS_PANEL.md):
    /// each continuous-task orchestrator (a session tagged `continuous_task_id`)
    /// at `depth 0`, followed by its subtasks nested at `depth 1`. A subtask
    /// nests under an orchestrator when its `managed_by_uid` is that
    /// orchestrator's uid OR its task's `parent_task_id` is the orchestrator's
    /// task_id (the respawn-robust link — see `continuous_members`) OR it is
    /// agent-spawned onto the orchestrator's own task (same-task workers —
    /// each its own depth-1 row, never merged into one task group).
    /// Orchestrators ordered by label (then uid); subtasks by label under each.
    /// Closed workspaces skipped. Pure read — the render + cursor consume this;
    /// it's only drawn/navigated when the column is on.
    pub(super) fn visual_items_continuous(&self) -> Vec<ContinuousRow> {
        let mut rows = self.continuous_rows_unfiltered();
        if let Some(query) = self.sidebar_filter.as_deref() {
            let query = query.to_lowercase();
            rows.retain(|r| self.visual_item_matches(&r.visual_item(), &query));
        }
        rows
    }

    /// Legacy continuous grouping before the sidebar filter (A-/) applies.
    /// The org chart (F6) reuses it for its Continuous org.
    pub(super) fn continuous_rows_unfiltered(&self) -> Vec<ContinuousRow> {
        // Orchestrators: (ws_idx, sess_idx, uid, task_id, label).
        let mut orchestrators: Vec<(usize, usize, &str, Option<&str>, &str)> = Vec::new();
        for (wi, ws) in self.workspaces.iter().enumerate() {
            if ws.is_closed {
                continue;
            }
            for (si, ts) in ws.sessions.iter().enumerate() {
                if ts.continuous_task_id.is_some() {
                    orchestrators.push((
                        wi,
                        si,
                        ts.uid.as_str(),
                        self.continuous_planning_task(ws, ts),
                        ts.label.as_str(),
                    ));
                }
            }
        }
        orchestrators.sort_by(|a, b| a.4.cmp(b.4).then(a.2.cmp(b.2)));
        // ONE anchor per continuous task (per host): a replaced orchestrator
        // leaves an exit record that still carries `continuous_task_id`, and
        // rendering it as a second depth-0 group duplicated every worker that
        // matched by planning parent (the same session on two rows, both
        // highlighted — 2026-09-14 after health-alert-triage's thread was
        // replaced). The live session anchors; failing that the newest uid.
        // Predecessors nest under the anchor as retired rows, and members are
        // matched against every uid the task has had.
        use std::collections::BTreeMap;
        let mut task_groups_by_key: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
        for (idx, &(wi, si, uid, _, _)) in orchestrators.iter().enumerate() {
            let ts = &self.workspaces[wi].sessions[si];
            let key = (
                format!("{:?}", self.workspaces[wi].host_id),
                ts.continuous_task_id.clone().unwrap_or_else(|| uid.to_string()),
            );
            task_groups_by_key.entry(key).or_default().push(idx);
        }
        // (anchor idx, predecessor idxs), ordered like the anchors were.
        let mut anchored: Vec<(usize, Vec<usize>)> = task_groups_by_key
            .into_values()
            .map(|mut idxs| {
                let anchor = idxs
                    .iter()
                    .copied()
                    .filter(|&i| {
                        let (wi, si, ..) = orchestrators[i];
                        !self.workspaces[wi].sessions[si].session.exited
                    })
                    .max_by(|&a, &b| orchestrators[a].2.cmp(orchestrators[b].2))
                    .unwrap_or_else(|| {
                        idxs.iter().copied().max_by(|&a, &b| orchestrators[a].2.cmp(orchestrators[b].2)).unwrap()
                    });
                idxs.retain(|&i| i != anchor);
                (anchor, idxs)
            })
            .collect();
        anchored.sort_by_key(|(a, _)| *a);
        let parent_of = self.task_parent_map();
        let empty_owners = self.continuous_empty_workspace_owners();

        let mut rows = Vec::new();
        for (anchor, predecessors) in &anchored {
            let (owi, osi, ouid, otask, _) = orchestrators[*anchor];
            let group_uids: Vec<&str> = std::iter::once(ouid)
                .chain(predecessors.iter().map(|&i| orchestrators[i].2))
                .collect();
            let group_slots: Vec<(usize, usize)> = std::iter::once((owi, osi))
                .chain(predecessors.iter().map(|&i| (orchestrators[i].0, orchestrators[i].1)))
                .collect();
            rows.push(ContinuousRow {
                ws_idx: owi,
                sess_idx: Some(osi),
                depth: 0,
            });
            // This orchestrator's member sessions (excluding orchestrators
            // themselves — a continuous task nested under another stays
            // top-level). Matched by managed_by_uid OR task-tree parent. A
            // member carries its own task_id so we can regroup below.
            // Re-scan (immutable; small N). (wi, si, task_id, is_bash, label)
            let mut members: Vec<(usize, usize, Option<&str>, bool, &str)> = Vec::new();
            for (wi, ws) in self.workspaces.iter().enumerate() {
                if ws.is_closed {
                    continue;
                }
                for (si, ts) in ws.sessions.iter().enumerate() {
                    if ts.continuous_task_id.is_some() {
                        continue;
                    }
                    let by_uid = ts
                        .managed_by_uid
                        .as_deref()
                        .is_some_and(|u| group_uids.contains(&u));
                    let by_task = otask.is_some()
                        && ts
                            .task_id
                            .as_deref()
                            .and_then(|t| parent_of.get(t).copied())
                            == otask;
                    let by_same_task = otask.is_some()
                        && ts.managed_by_uid.is_some()
                        && ts.task_id.as_deref() == otask;
                    if by_uid || by_task || by_same_task {
                        // Same-task workers carry the ORCHESTRATOR's task_id;
                        // grouping them by it would fold every worker under
                        // one anchor. Treat them as taskless (own group).
                        let group_task = if by_same_task && !by_task {
                            None
                        } else {
                            ts.task_id.as_deref()
                        };
                        members.push((
                            wi,
                            si,
                            group_task,
                            ts.session_type == "bash",
                            ts.label.as_str(),
                        ));
                    }
                }
            }
            // Group members by their subtask (task_id) so multiple sessions in
            // ONE subtask nest together: e.g. a bash the operator adds to a
            // subtask sits UNDER that subtask's agent, not as a flat sibling.
            // The agent (non-bash) is the depth-1 anchor of each group; extra
            // sessions nest at depth 2. A single-session subtask is unchanged
            // (one depth-1 row) — so the common case looks identical.
            // Members sharing a REAL task_id form one group (the extra session
            // nests under the subtask's agent). A member with NO task_id (a
            // managed_by_uid match with no planning task) is its OWN group — a
            // distinct depth-1 entry, never merged with other taskless members.
            let mut task_groups: BTreeMap<&str, Vec<(usize, usize, bool, &str)>> =
                BTreeMap::new();
            let mut session_groups: Vec<Vec<(usize, usize, bool, &str)>> = Vec::new();
            for (wi, si, tid, is_bash, label) in members {
                match tid {
                    Some(t) => task_groups
                        .entry(t)
                        .or_default()
                        .push((wi, si, is_bash, label)),
                    None => session_groups.push(vec![(wi, si, is_bash, label)]),
                }
            }
            session_groups.extend(task_groups.into_values());
            // (anchor_label, group_rows) — ordered by anchor label so the
            // one-session-per-subtask ordering matches the old label sort.
            // (retired?, anchor_label, group_rows): retired predecessor
            // orchestrators sort after the subtasks.
            let mut groups: Vec<(bool, String, Vec<ContinuousRow>)> = Vec::new();
            for mut sessions in session_groups {
                // Anchor first: agents (non-bash) before bash, then by label.
                sessions.sort_by(|a, b| a.2.cmp(&b.2).then(a.3.cmp(b.3)));
                let anchor_label = sessions[0].3.to_string();
                let group_rows = sessions
                    .iter()
                    .enumerate()
                    .map(|(idx, &(wi, si, _, _))| ContinuousRow {
                        ws_idx: wi,
                        sess_idx: Some(si),
                        depth: if idx == 0 { 1 } else { 2 },
                    })
                    .collect();
                groups.push((false, anchor_label, group_rows));
            }
            for (&wi, &owner) in &empty_owners {
                if group_slots.contains(&owner) {
                    groups.push((false, self.workspaces[wi].name.clone(), vec![ContinuousRow { ws_idx: wi, sess_idx: None, depth: 1 }]));
                }
            }
            for &i in predecessors {
                let (pwi, psi, _, _, plabel) = orchestrators[i];
                groups.push((true, plabel.to_string(), vec![ContinuousRow { ws_idx: pwi, sess_idx: Some(psi), depth: 1 }]));
            }
            groups.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
            for (_retired, _label, group_rows) in groups {
                rows.extend(group_rows);
            }
        }
        rows
    }

    /// Compatibility no-op for the retired column navigation.
    /// The stable session UID at the current cursor — used to stash a column
    /// position that survives a manifest reindex (indices shift on a refresh;
    /// UIDs don't). None if the cursor isn't on a live session.
    pub(super) fn cursor_session_uid(&self) -> Option<String> {
        match &self.cursor {
            Cursor::Session(wi, si) => self
                .workspaces
                .get(*wi)
                .and_then(|w| w.sessions.get(*si))
                .map(|s| s.uid.clone()),
            _ => None,
        }
    }

    pub(super) fn step_column(&mut self, dir: i32) {
        // Phase 5 retired the dedicated pane. Keep old callers harmless.
        let _ = dir;
        self.cursor_column = SidebarColumn::Main;
        self.saved_main_cursor = None;
    }

    /// Navigate the cursor up or down. +1 = down, -1 = up.
    /// Skips non-selectable items (Separators, headers with sessions).
    pub(super) fn navigate(&mut self, direction: i32) {
        self.navigate_step(direction, true);
    }

    /// A-u / A-d: move half the focused column's visible rows, like vim's
    /// Ctrl-u / Ctrl-d. Stops at the first or last row instead of wrapping.
    pub(super) fn page_sidebar(&mut self, direction: i32) {
        let rows = if self.cursor_column == SidebarColumn::Continuous && self.continuous_column_on {
            self.continuous_page_rows
        } else {
            self.sidebar_page_rows
        };
        let half = (rows / 2).max(1);
        for _ in 0..half {
            if !self.navigate_step(direction.signum(), false) {
                break;
            }
        }
    }

    /// One cursor step. Returns false when nothing moved; without `wrap` a
    /// step past either end is refused.
    fn navigate_step(&mut self, direction: i32, wrap: bool) -> bool {
        // Compatibility path for the retired continuous-column row list
        // (every row is a selectable session, so just wrap ±1).
        if self.cursor_column == SidebarColumn::Continuous && self.continuous_column_on {
            let rows = self.visual_items_continuous();
            let backtests = self.continuous_backtest_items();
            if rows.is_empty() && backtests.is_empty() {
                // Column emptied out from under us — fall back to main.
                self.cursor = self
                    .saved_main_cursor
                    .take()
                    .unwrap_or(Cursor::Workspace(0));
                self.cursor_column = SidebarColumn::Main;
                return false;
            }
            let cur = match &self.cursor {
                Cursor::Workspace(wi) => rows.iter().position(|r| r.ws_idx == *wi && r.sess_idx.is_none()).unwrap_or(0),
                Cursor::Session(wi, si) => rows
                    .iter()
                    .position(|r| r.ws_idx == *wi && r.sess_idx == Some(*si))
                    .unwrap_or_else(|| (rows.len() + backtests.len()).saturating_sub(1)),
                Cursor::Backtest(BacktestCursor::Group) => rows.len() + backtests.iter().position(|v| matches!(v, VisualItem::BacktestHeader)).unwrap_or(0),
                Cursor::Backtest(BacktestCursor::Fleet(stem)) => rows.len() + backtests.iter().position(|v| matches!(v, VisualItem::BacktestFleet(s) if s == stem)).unwrap_or(0),
                Cursor::Backtest(BacktestCursor::Run(id)) => rows.len() + backtests.iter().position(|v| matches!(v, VisualItem::BacktestRun { task_id, .. } if task_id == id)).unwrap_or(0),
                _ => 0,
            };
            let n = (rows.len() + backtests.len()) as i32;
            let raw = cur as i32 + direction;
            if !wrap && !(0..n).contains(&raw) {
                return false;
            }
            let next = raw.rem_euclid(n) as usize;
            if next < rows.len() {
                let r = rows[next];
                self.cursor = r.cursor();
            } else {
                self.cursor = match &backtests[next - rows.len()] {
                    VisualItem::BacktestHeader => Cursor::Backtest(BacktestCursor::Group),
                    VisualItem::BacktestFleet(stem) => Cursor::Backtest(BacktestCursor::Fleet(stem.clone())),
                    VisualItem::BacktestRun { task_id, .. } => Cursor::Backtest(BacktestCursor::Run(task_id.clone())),
                    _ => Cursor::Backtest(BacktestCursor::Group),
                };
            }
            return true;
        }

        let items = self.visual_items();
        if items.is_empty() {
            return false;
        }

        // In the Task sub-view workspace headers are always selectable: the
        // workspace row stands for its task (A-D / A-e / A-i / fold), as the
        // task header it replaced did. Elsewhere a workspace header is
        // selectable only when the workspace has no sessions (otherwise the
        // cursor lives on a child session).
        let tree_rows = self.tree_view();
        let is_selectable = |item: &VisualItem| match item {
            VisualItem::Session(_, _) | VisualItem::ContinuousTeamSession(_, _) => true,
            VisualItem::WorkspaceHeader(wi) => self
                .workspaces
                .get(*wi)
                .map_or(false, |w| tree_rows || w.sessions.is_empty()),
            VisualItem::Separator | VisualItem::SectionEnd => false,
            VisualItem::WorkflowHeader { .. } => false,
            // 12e: host headers are presentation-only; skip
            // them in cursor navigation.
            // Continuous header is presentation-only, like
            // other decorative headers; skip it in cursor navigation.
            VisualItem::ContinuousHeader => false,
            VisualItem::ContinuousTeamHeader(_) => false,
            // Team sub-view headers fold on Space/Enter.
            VisualItem::OrgHeader { .. } => true,
            // Backtest rows are all selectable — the header and fleet rows
            // for the Space/Enter fold toggle, run rows for the A-i peek.
            VisualItem::BacktestHeader => true,
            VisualItem::BacktestFleet(_) => true,
            VisualItem::BacktestRun { .. } => true,
            // Section headers fold on Space/Enter and take A-e/A-x/A-n.
            VisualItem::SectionHeader(_) => true,
            // Division headers fold on Space/Enter.
            VisualItem::DivisionHeader(_) => true,
        };

        if !items.iter().any(is_selectable) {
            return false;
        }

        let cur_pos = items
            .iter()
            .position(|item| match (&self.cursor, item) {
                (Cursor::Workspace(wi), VisualItem::WorkspaceHeader(vwi)) => wi == vwi,
                (Cursor::Session(wi, si), VisualItem::Session(vwi, vsi) | VisualItem::ContinuousTeamSession(vwi, vsi)) => {
                    wi == vwi && si == vsi
                }
                (
                    Cursor::Backtest(BacktestCursor::Group),
                    VisualItem::BacktestHeader,
                ) => true,
                (
                    Cursor::Backtest(BacktestCursor::Fleet(stem)),
                    VisualItem::BacktestFleet(vstem),
                ) => stem == vstem,
                (
                    Cursor::Backtest(BacktestCursor::Run(tid)),
                    VisualItem::BacktestRun { task_id: vtid, .. },
                ) => tid == vtid,
                (Cursor::Section(id), VisualItem::SectionHeader(vid)) => id == vid,
                (Cursor::Division(id), VisualItem::DivisionHeader(vid)) => id == vid,
                (Cursor::Org(key), VisualItem::OrgHeader { key: vkey, .. }) => key == vkey,
                _ => false,
            })
            .map(|p| p as i32)
            .unwrap_or(-1);

        let len = items.len() as i32;
        let mut next = cur_pos;
        let mut found = false;
        for _ in 0..items.len() {
            let raw = next + direction;
            if !wrap && !(0..len).contains(&raw) {
                return false;
            }
            next = raw.rem_euclid(len);
            if is_selectable(&items[next as usize]) {
                found = true;
                break;
            }
        }
        if !found {
            return false;
        }

        match &items[next as usize] {
            VisualItem::Session(wi, si) | VisualItem::ContinuousTeamSession(wi, si) => self.cursor = Cursor::Session(*wi, *si),
            VisualItem::WorkspaceHeader(wi) => self.cursor = Cursor::Workspace(*wi),
            VisualItem::BacktestHeader => {
                self.cursor = Cursor::Backtest(BacktestCursor::Group);
            }
            VisualItem::BacktestFleet(stem) => {
                self.cursor = Cursor::Backtest(BacktestCursor::Fleet(stem.clone()));
            }
            VisualItem::BacktestRun { task_id, .. } => {
                self.cursor = Cursor::Backtest(BacktestCursor::Run(task_id.clone()));
            }
            VisualItem::SectionHeader(id) => {
                self.cursor = Cursor::Section(id.clone());
            }
            VisualItem::DivisionHeader(id) => {
                self.cursor = Cursor::Division(id.clone());
            }
            VisualItem::OrgHeader { key, .. } => {
                self.cursor = Cursor::Org(key.clone());
            }
            _ => {}
        }
        true
    }

    /// A-g: jump the cursor to the next session that needs a human, in
    /// priority order — pending `notify_user` alerts first, then idle
    /// sessions (any age) — cycling in the single sidebar's visual order.
    /// Hidden sessions are skipped unless they hold an alert (alerts
    /// override hidden, matching the sidebar indicator). Uses the same
    /// cursor assignment navigation uses, so the attached terminal
    /// follows; column bookkeeping mirrors `step_column` so a later
    /// A-h/A-l lands back where you were.
    pub(super) fn jump_to_next_attention(&mut self) {
        // (ws_idx, sess_idx, is_continuous_row) in sidebar visual order.
        let mut rows: Vec<(usize, usize)> = Vec::new();
        // Folded sessions count: an alert inside a fold must still be
        // reachable (the jump unfolds it).
        let main = if self.tree_view() {
            self.filter_visual_items(self.task_tree_unfolded().items.clone())
        } else if self.sidebar_view == SidebarView::Team {
            self.filter_visual_items(self.visual_items_team_unfolded())
        } else {
            self.visual_items()
        };
        for vi in main {
            if let VisualItem::Session(wi, si) | VisualItem::ContinuousTeamSession(wi, si) = vi {
                rows.push((wi, si));
            }
        }
        let tiers: Vec<Option<u8>> = rows
            .iter()
            .map(|(wi, si)| {
                let ts = &self.workspaces[*wi].sessions[*si];
                super::agent_state::attention_tier(
                    self.session_has_alert(&ts.uid, &ts.host_id),
                    ts.hidden,
                    (!ts.session.exited).then(|| self.agent_activity(ts)).flatten(),
                    ts.status == SessionStatus::Idle && !ts.session.exited,
                )
            })
            .collect();
        let current = match &self.cursor {
            Cursor::Session(cwi, csi) => rows
                .iter()
                .position(|(wi, si)| wi == cwi && si == csi),
            _ => None,
        };
        let Some(next) = next_attention_index_tiered(&tiers, current) else {
            self.set_status_msg("No sessions need attention");
            return;
        };
        let (wi, si) = rows[next];
        self.cursor_column = SidebarColumn::Main;
        self.cursor = Cursor::Session(wi, si);
        self.reveal_cursor();
        self.needs_redraw = true;
    }

    /// uid → `(ws_idx, sess_idx)` among non-closed workspaces. `None`
    /// when the session is gone for good (workspace closed or session
    /// removed) — MRU jumps DROP such uids from the deque.
    pub(super) fn find_session_by_uid(&self, uid: &str) -> Option<(usize, usize)> {
        for (wi, ws) in self.workspaces.iter().enumerate() {
            if ws.is_closed {
                continue;
            }
            if let Some(si) = ws.sessions.iter().position(|s| s.uid == uid) {
                return Some((wi, si));
            }
        }
        None
    }

    /// Resolve a uid to a jumpable cursor target. Legacy continuous members
    /// are ordinary main-sidebar sessions now.
    fn resolve_session_target(&self, uid: &str) -> Option<(usize, usize)> {
        let (wi, si) = self.find_session_by_uid(uid)?;
        Some((wi, si))
    }

    /// Move the cursor onto session `uid`. The terminal pane follows because
    /// it renders the cursor's session.
    /// Returns false when the uid doesn't resolve to a visible row.
    pub(super) fn jump_cursor_to_session_uid(&mut self, uid: &str) -> bool {
        let Some((wi, si)) = self.resolve_session_target(uid) else {
            return false;
        };
        self.cursor_column = SidebarColumn::Main;
        self.cursor = Cursor::Session(wi, si);
        self.reveal_cursor();
        self.needs_redraw = true;
        true
    }

    /// MRU recording funnel. Every USER-driven cursor move (A-j/k, A-g,
    /// A-h/l, the A-p palette jump, A-; itself) captures the focused
    /// session uid BEFORE the move and calls this after: if focus landed
    /// somewhere else, the previous session is pushed onto the MRU deque.
    /// Reconcile-driven cursor shuffles never come through here — they
    /// aren't user intent and must not pollute the history.
    pub(super) fn note_session_focus_change(&mut self, prev_uid: Option<String>) {
        if self.cursor_session_uid() == prev_uid {
            return;
        }
        if let Some(p) = prev_uid {
            mru_record(&mut self.session_mru, &p, SESSION_MRU_CAP);
        }
    }

    /// A-;: jump to the most recent OTHER session. Repeated presses walk
    /// deeper into the MRU ring (classic alt-tab): the ring is frozen at
    /// the first press of a walk and any other key resets the walk, so
    /// press-press-press goes current → B → C → … and wraps back through
    /// the start. Only the walk's STARTING focus is recorded into the
    /// deque — sessions passed through mid-walk are transient and don't
    /// reorder the history (matching classic alt-tab semantics), which is
    /// also what makes a single press ping-pong A↔B.
    pub(super) fn mru_jump(&mut self) {
        // Prune uids that are gone for good. Continuous-hidden sessions
        // are NOT dead (resolve_session_target skips them instead).
        let dead: Vec<String> = self
            .session_mru
            .iter()
            .filter(|u| self.find_session_by_uid(u).is_none())
            .cloned()
            .collect();
        if !dead.is_empty() {
            self.session_mru.retain(|u| !dead.contains(u));
        }

        let current = self.cursor_session_uid();
        let fresh_walk = self.mru_walk.is_none();
        if fresh_walk {
            // Freeze the ring: slot 0 = the walk's start (an empty
            // sentinel when the cursor isn't on a session — it never
            // resolves, so wrap-around skips it), then the MRU deque.
            let mut list: Vec<String> = vec![current.clone().unwrap_or_default()];
            for uid in &self.session_mru {
                if !list.iter().any(|u| u == uid) {
                    list.push(uid.clone());
                }
            }
            self.mru_walk = Some(MruWalk { list, pos: 0 });
        }
        let picked = {
            let walk = self.mru_walk.as_ref().expect("walk ensured above");
            mru_next_walk_target(&walk.list, walk.pos, current.as_deref(), |u| {
                self.resolve_session_target(u).is_some()
            })
            .map(|p| (p, walk.list[p].clone()))
        };
        let Some((pos, uid)) = picked else {
            self.mru_walk = None;
            self.set_status_msg("No recent session to switch to");
            return;
        };
        if let Some(w) = self.mru_walk.as_mut() {
            w.pos = pos;
        }
        if self.jump_cursor_to_session_uid(&uid) && fresh_walk {
            if let Some(prev) = current {
                mru_record(&mut self.session_mru, &prev, SESSION_MRU_CAP);
            }
        }
    }

    /// Open the A-p palette over a snapshot of the current rows.
    pub(super) fn open_session_palette(&mut self) {
        self.input_mode = InputMode::SessionPalette {
            candidates: self.build_palette_candidates(),
            query: String::new(),
            selected: 0,
        };
    }

    /// Candidate rows for the palette: every non-closed workspace (header
    /// row) and its sessions, in `self.workspaces` order (the stable
    /// backbone of sidebar order). Session rows show
    /// "workspace / label", plus "[role]" for workflow participants and
    /// the bound task's name.
    fn build_palette_candidates(&self) -> Vec<PaletteCandidate> {
        let mut out: Vec<PaletteCandidate> = Vec::new();
        for (_wi, ws) in self.workspaces.iter().enumerate() {
            if ws.is_closed {
                continue;
            }
            out.push(PaletteCandidate {
                target: PaletteTarget::Workspace { ws_id: ws.id.clone() },
                display: ws.name.clone(),
            });
            for ts in &ws.sessions {
                let mut display = format!("{} / {}", ws.name, ts.label);
                if let Some(role) = ts.workflow_role.as_deref() {
                    display.push_str(&format!(" [{}]", role));
                }
                if let Some(task) = ts
                    .task_id
                    .as_deref()
                    .and_then(|tid| self.find_task_entry(tid))
                {
                    display.push_str(&format!(" \u{00b7} {}", task.name));
                }
                out.push(PaletteCandidate {
                    target: PaletteTarget::Session { uid: ts.uid.clone() },
                    display,
                });
            }
        }
        out
    }

    /// Apply an A-p palette pick: resolve the stable id against the live
    /// rows and move the cursor (recording the hop in the MRU history).
    pub(super) fn apply_palette_jump(&mut self, target: PaletteTarget) {
        let prev = self.cursor_session_uid();
        match target {
            PaletteTarget::Session { uid } => {
                if self.jump_cursor_to_session_uid(&uid) {
                    self.note_session_focus_change(prev);
                } else {
                    self.set_status_msg("Session is gone");
                }
            }
            PaletteTarget::Workspace { ws_id } => {
                let Some(wi) = resolve_workspace_by_id(&self.workspaces, &ws_id) else {
                    self.set_status_msg("Workspace is gone");
                    return;
                };
                // Headers are selectable only when the workspace has no
                // sessions (navigate()'s rule); otherwise land on the
                // first session that resolves to a visible row.
                let first_uid = self.workspaces[wi]
                    .sessions
                    .iter()
                    .map(|s| s.uid.clone())
                    .find(|u| self.resolve_session_target(u).is_some());
                match first_uid {
                    Some(uid) => {
                        if self.jump_cursor_to_session_uid(&uid) {
                            self.note_session_focus_change(prev);
                        }
                    }
                    None if self.workspaces[wi].sessions.is_empty() => {
                        if self.cursor_column == SidebarColumn::Continuous {
                            self.saved_continuous_uid = self.cursor_session_uid();
                        }
                        self.cursor_column = SidebarColumn::Main;
                        self.cursor = Cursor::Workspace(wi);
                        self.note_session_focus_change(prev);
                        self.needs_redraw = true;
                    }
                    None => self.set_status_msg("Workspace has no visible session"),
                }
            }
        }
    }

    pub(super) fn find_task_entry(&self, task_id: &str) -> Option<&TaskEntry> {
        self.tasks
            .iter()
            .find(|t| t.task_id.as_deref() == Some(task_id))
    }

    /// Open the A-i info overlay for the focused row. Content is
    /// assembled once at open (a read-only snapshot); `max_scroll` starts
    /// at 0 and is written back by the first draw.
    pub(super) fn open_task_peek(&mut self) {
        self.input_mode = InputMode::TaskPeek {
            lines: self.build_peek_lines(),
            scroll: 0,
            max_scroll: 0,
        };
    }

    /// Workspace-fallback peek body (no bound task): identity + roster.
    fn workspace_peek_lines(&self, ws: &Workspace) -> Vec<PeekLine> {
        let wt = ws.worktree_path.as_ref().map(|p| p.display().to_string());
        let main = ws.main_repo_path.as_ref().map(|p| p.display().to_string());
        let sessions: Vec<(String, String, String, String)> = ws
            .sessions
            .iter()
            .map(|ts| {
                let status = if ts.session.exited {
                    super::model::exit_note(ts.preserved_last_exit.as_ref())
                        .unwrap_or("exited")
                        .to_string()
                } else {
                    match ts.status {
                        SessionStatus::Running => "running".to_string(),
                        SessionStatus::Idle => "idle".to_string(),
                    }
                };
                (ts.label.clone(), ts.session_type.clone(), status, peek_host(&self.hosts, &ts.host_id))
            })
            .collect();
        peek_workspace_lines(
            &ws.name,
            wt.as_deref(),
            main.as_deref(),
            ws.repo_url.as_deref(),
            &peek_host(&self.hosts, &ws.host_id),
            &sessions,
        )
    }

    /// `claude: X (task) · codex: Y (inherited)` for the peek: each
    /// engine's default as a spawn on this task would resolve it.
    pub(crate) fn task_models_summary(&self, task_id: &str, setting: cm_daemon::models::Setting) -> String {
        use cm_daemon::models::Setting;
        let own = self.planning.task_own(task_id, setting);
        ["claude", "codex"]
            .into_iter()
            .map(|engine| {
                let fallback = match setting {
                    Setting::Model => cm_daemon::models::default_model(engine),
                    Setting::Effort => cm_daemon::models::default_effort(engine),
                };
                let (model, from) = match (own.get(engine), self.task_default(task_id, engine, setting)) {
                    (Some(m), _) => (m.clone(), "task"),
                    (None, Some(m)) => (m, "inherited"),
                    (None, None) => (fallback.unwrap_or_default(), "default"),
                };
                format!("{engine}: {model} ({from})")
            })
            .collect::<Vec<_>>()
            .join(" \u{00b7} ")
    }

    /// Assemble the peek content for the focused row: bound-task detail
    /// when a task resolves (the session's `task_id`, or the workspace
    /// row's tasks), the workspace otherwise; Session cursors get an
    /// identity header block on top either way.
    pub(crate) fn build_peek_lines(&self) -> Vec<PeekLine> {
        let mut out: Vec<PeekLine> = Vec::new();
        match &self.cursor {
            Cursor::Session(wi, si) => {
                let Some(ws) = self.workspaces.get(*wi) else {
                    return vec![PeekLine::Text("Nothing focused.".into())];
                };
                let Some(ts) = ws.sessions.get(*si) else {
                    return vec![PeekLine::Text("Nothing focused.".into())];
                };
                out.extend(peek_session_lines(
                    &ts.label,
                    &ts.session_type,
                    &ts.uid,
                    &peek_host(&self.hosts, &ts.host_id),
                    ts.seeded_from_snapshot.as_deref(),
                    ts.last_delivery.as_ref().map(|(s, _)| s.as_str()),
                ));
                if ts.session_type == "bash" {
                    out.push(PeekLine::Text("Shell terminal; no agent turns, transcript or work-item assignment.".into()));
                    out.push(PeekLine::Field { label: "Workspace".into(), value: ws.name.clone() });
                    if let Some(path) = &ws.worktree_path {
                        out.push(PeekLine::Field { label: "Directory".into(), value: path.display().to_string() });
                    }
                    return out;
                }
                if let Some(model) = ts.model.as_deref() {
                    out.push(PeekLine::Field {
                        label: "Model".into(),
                        value: super::model_field::with_source(model, ts.model_source.as_deref()),
                    });
                }
                if let Some(effort) = ts.effort.as_deref() {
                    out.push(PeekLine::Field {
                        label: "Effort".into(),
                        value: super::model_field::with_source(effort, ts.effort_source.as_deref()),
                    });
                }
                // #24: the transcript's size, flagged past the rotation
                // threshold.
                if let Some(bytes) = self.transcript_bytes(ts) {
                    let size = super::agent_state::short_size(bytes);
                    let value = if bytes >= super::agent_state::HEAVY_TRANSCRIPT_BYTES {
                        format!("{size} \u{29c9} past the rotation threshold: CM moves it to a fresh transcript at an idle point")
                    } else {
                        size
                    };
                    out.push(PeekLine::Field { label: "Transcript".into(), value });
                }
                if let Some(note) = super::model::exit_note(ts.preserved_last_exit.as_ref()) {
                    out.push(PeekLine::Field { label: "Status".into(), value: note.to_string() });
                }
                // The activity badge in full (job labels, the waiting tool,
                // the error kind), F9 toggle or not.
                if let Some(b) = self.session_badge(ts) {
                    let (mark, _) = super::symbols::doing(b.kind);
                    out.push(PeekLine::Field { label: "Doing".into(), value: format!("{mark} {}", b.full) });
                }
                out.push(PeekLine::Blank);
                match ts.task_id.as_deref().and_then(|t| self.find_task_entry(t)) {
                    Some(task) => {
                        let parent = task
                            .parent_task_id
                            .as_deref()
                            .and_then(|p| self.find_task_entry(p))
                            .map(|t| t.name.as_str());
                        out.extend(peek_task_lines(task, parent));
                    }
                    None => out.extend(self.workspace_peek_lines(ws)),
                }
            }
            // The workspace row stands for its task (the task header it
            // replaced showed this): the task first, with its default
            // models, then the workspace.
            Cursor::Workspace(wi) => {
                if let Some(ws) = self.workspaces.get(*wi) {
                    let tasks = self.workspace_tasks(*wi);
                    let known: Vec<&TaskEntry> = tasks.iter().filter_map(|t| self.find_task_entry(t)).collect();
                    if let Some(task) = known.first() {
                        let task_id = task.task_id.as_deref().unwrap_or_default();
                        let parent = task
                            .parent_task_id
                            .as_deref()
                            .and_then(|p| self.find_task_entry(p))
                            .map(|t| t.name.as_str());
                        let mut lines = peek_task_lines(task, parent);
                        // Default models sit with the task's fields, before the prompt.
                        let at = lines.iter().position(|l| *l == PeekLine::Blank).unwrap_or(lines.len());
                        use cm_daemon::models::Setting;
                        let mut fields = vec![
                            PeekLine::Field { label: "Host".into(), value: peek_host(&self.hosts, &ws.host_id) },
                            PeekLine::Field { label: "Models".into(), value: self.task_models_summary(task_id, Setting::Model) },
                            PeekLine::Field { label: "Efforts".into(), value: self.task_models_summary(task_id, Setting::Effort) },
                        ];
                        // Other tasks sharing the checkout: A-e edits them too.
                        if known.len() > 1 {
                            let names: Vec<&str> = known[1..].iter().map(|t| t.name.as_str()).collect();
                            fields.push(PeekLine::Field { label: "Also here".into(), value: names.join(", ") });
                        }
                        lines.splice(at..at, fields);
                        out.extend(lines);
                        out.push(PeekLine::Blank);
                    }
                    out.extend(self.workspace_peek_lines(ws));
                }
            }
            Cursor::Backtest(bc) => out.extend(self.backtest_peek_lines(bc)),
            Cursor::Section(id) => {
                if let Some(sec) = self.section_by_id(id) {
                    let (n, running, idle) = self.section_rollup(id);
                    out.push(PeekLine::Title(format!("Section: {}", sec.name)));
                    out.push(PeekLine::Field {
                        label: "Workspaces".into(),
                        value: n.to_string(),
                    });
                    out.push(PeekLine::Field {
                        label: "Sessions".into(),
                        value: format!("{} running, {} idle", running, idle),
                    });
                    out.push(PeekLine::Blank);
                    for wi in self.section_members(id) {
                        let explicit = self
                            .workspace_sections
                            .get(&self.workspaces[wi].id)
                            .is_some();
                        out.push(PeekLine::Text(format!(
                            "  {} \u{2014} Host: {}{}",
                            self.workspaces[wi].name,
                            peek_host(&self.hosts, &self.workspaces[wi].host_id),
                            if explicit { "" } else { "  (inherited)" }
                        )));
                    }
                    out.push(PeekLine::Blank);
                    out.push(PeekLine::Text(
                        "Space fold · A-e edit · A-x delete · A-J/K reorder · A-n new ws here".into(),
                    ));
                }
            }
            Cursor::Division(key) => {
                let id = &key.id;
                let name = self.planning.division(id).map_or_else(|| id.clone(), |d| d.name);
                out.push(PeekLine::Title(format!("Division: {name}")));
                out.push(PeekLine::Field { label: "Initiative".into(), value: id.clone() });
                out.push(PeekLine::Blank);
                out.push(PeekLine::Text("Space/Enter fold · keys don't reach a terminal here".into()));
            }
            Cursor::Org(key) => {
                if let Some(ws) = super::tree::checkout_key_workspace(key)
                    .and_then(|id| self.workspaces.iter().find(|ws| ws.id == id)) {
                    return self.workspace_peek_lines(ws);
                }
                out.push(PeekLine::Title(self.org_header_text(key)));
                out.push(PeekLine::Field { label: "Row".into(), value: key.clone() });
                out.push(PeekLine::Blank);
                out.push(PeekLine::Text("Space/Enter fold · F6 shows the member's facts · keys don't reach a terminal here".into()));
            }
        }
        if out.is_empty() {
            out.push(PeekLine::Text("Nothing focused.".into()));
        }
        out
    }

    /// A-i peek body for the backtests group: per-run detail on a run row
    /// (status, VM, runtime, result pointer), a member roster on a fleet
    /// row, a rollup on the header.
    fn backtest_peek_lines(&self, bc: &BacktestCursor) -> Vec<PeekLine> {
        let now = Instant::now();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let state_label = |row: &BacktestRow| -> String {
            match &row.state {
                BacktestState::Queued => "queued".into(),
                BacktestState::Running { vm: Some(vm) } => {
                    format!("running on {}", vm)
                }
                BacktestState::Running { vm: None } => "dispatching".into(),
                BacktestState::Done => "complete".into(),
                BacktestState::Failed => "failed".into(),
            }
        };
        let run_lines = |row: &BacktestRow| -> Vec<PeekLine> {
            let mut out = vec![
                PeekLine::Title(format!("backtest: {}", row.label)),
                PeekLine::Field {
                    label: "Status".into(),
                    value: state_label(row),
                },
                PeekLine::Field {
                    label: "Branch".into(),
                    value: row.branch.clone(),
                },
                PeekLine::Field {
                    label: "Workspaces".into(),
                    value: row.task_id.clone(),
                },
            ];
            if let Some(filer) = &row.filer {
                out.push(PeekLine::Blank);
                for (label, value) in filer.display_fields() {
                    out.push(PeekLine::Field {
                        label: label.into(),
                        value,
                    });
                }
            }
            if let Some(secs) = runtime_secs(row, now, now_ms) {
                out.push(PeekLine::Field {
                    label: "Runtime".into(),
                    value: fmt_runtime(secs),
                });
            }
            if let Some(rk) = &row.run_key {
                out.push(PeekLine::Field {
                    label: "Results".into(),
                    value: format!(
                        "get_backtest_result({}) · GCS backtests/{}/",
                        &row.task_id[..8.min(row.task_id.len())],
                        rk
                    ),
                });
            }
            out
        };
        match bc {
            BacktestCursor::Run(tid) => self
                .backtest_rows
                .iter()
                .find(|r| &r.task_id == tid)
                .map(run_lines)
                .unwrap_or_default(),
            BacktestCursor::Fleet(stem) => {
                let mut out =
                    vec![PeekLine::Title(format!("backtest fleet: {}", stem))];
                for row in self
                    .backtest_rows
                    .iter()
                    .filter(|r| fleet_stem(&r.label) == Some(stem.as_str()))
                {
                    let runtime = runtime_secs(row, now, now_ms)
                        .map(|s| format!(" · {}", fmt_runtime(s)))
                        .unwrap_or_default();
                    out.push(PeekLine::Field {
                        label: row.label.clone(),
                        value: format!("{}{}", state_label(row), runtime),
                    });
                }
                out
            }
            BacktestCursor::Group => {
                let mut out = vec![PeekLine::Title("cloud backtests".into())];
                for row in &self.backtest_rows {
                    let runtime = runtime_secs(row, now, now_ms)
                        .map(|s| format!(" · {}", fmt_runtime(s)))
                        .unwrap_or_default();
                    out.push(PeekLine::Field {
                        label: row.label.clone(),
                        value: format!("{}{}", state_label(row), runtime),
                    });
                }
                out.push(PeekLine::Blank);
                out.push(PeekLine::Text(
                    "Space/Enter folds the group; results stay readable via \
                     get_backtest_result."
                        .into(),
                ));
                out
            }
        }
    }
}

fn holder_session_matches(holder: &serde_json::Value, daemon: Option<&str>, uid: &str) -> bool {
    let Some(daemon) = daemon else { return false; };
    (holder["daemon_id"].as_str() == Some(daemon) && holder["session_uid"].as_str() == Some(uid))
        || holder["pid"].as_str() == Some(format!("agent:{daemon}:{uid}").as_str())
}

pub(super) fn filter_item_matches(board: &str, item: &serde_json::Value, query: &str) -> bool {
    format!("{} #{} {} {} {} {}", board, item["n"].as_i64().unwrap_or_default(), item["title"].as_str().unwrap_or(""), item["job"], item["links"], item["task_id"]).to_lowercase().contains(query)
}

#[cfg(test)]
mod filter_identity_tests {
    use super::*;
    #[test]
    fn filter_matcher_indexes_board_items_once_per_pass_and_refreshes() {
        let mut app = crate::app::sections::layout_tests::test_app();
        app.org.filter_items.insert("board".into(), vec![
            serde_json::json!({"title":"Parser"}),
            serde_json::json!({"title":"Other"}),
        ]);
        let matcher = SidebarFilterMatcher::new(&app, "parser");
        assert_eq!(matcher.matching_items.len(), 1);
        let row = VisualItem::SectionEnd;
        assert!(!matcher.matches(&row));
        assert!(!matcher.matches(&row));
        assert_eq!(matcher.matches.borrow().len(), 1);
        drop(matcher);
        app.org.filter_items.get_mut("board").unwrap().push(serde_json::json!({"title":"Parser two"}));
        assert_eq!(SidebarFilterMatcher::new(&app, "parser").matching_items.len(), 2);
    }

    #[test]
    fn holder_requires_full_host_and_session_identity() {
        let holder = serde_json::json!({"pid":"agent:d1:same", "daemon_id":"d1", "session_uid":"same"});
        assert!(holder_session_matches(&holder, Some("d1"), "same"));
        assert!(!holder_session_matches(&holder, Some("d2"), "same"));
        assert!(!holder_session_matches(&holder, None, "same"));
        assert!(!holder_session_matches(&serde_json::json!({"session_uid":"same"}), Some("d1"), "same"));
    }
}

#[cfg(test)]
mod idle_attention_tests {
    use super::*;

    // ── idle_age_bucket: the pure age → display-bucket classifier ──

    #[test]
    fn unknown_idle_age_is_stale() {
        // None = "we don't know when it went idle" (e.g. the spell started
        // before a TUI restart) — must land in the OLDEST bucket, never in
        // afterglow, so a restart can't light up every idle row.
        assert_eq!(idle_age_bucket(None), IdleAgeBucket::Stale);
    }

    #[test]
    fn bucket_boundaries() {
        let cases = [
            (Duration::ZERO, IdleAgeBucket::Afterglow),
            (IDLE_AFTERGLOW_WINDOW - Duration::from_secs(1), IdleAgeBucket::Afterglow),
            // Boundary is exclusive on the young side: exactly 2 min = settled.
            (IDLE_AFTERGLOW_WINDOW, IdleAgeBucket::Settled),
            (IDLE_STALE_THRESHOLD - Duration::from_secs(1), IdleAgeBucket::Settled),
            // Exactly 30 min = stale.
            (IDLE_STALE_THRESHOLD, IdleAgeBucket::Stale),
            (Duration::from_secs(24 * 3600), IdleAgeBucket::Stale),
        ];
        for (age, want) in cases {
            assert_eq!(
                idle_age_bucket(Some(age)),
                want,
                "idle age {:?} must classify as {:?}",
                age,
                want,
            );
        }
    }

    #[test]
    fn future_idle_since_saturates_to_afterglow() {
        // A (clock-skew-ish) idle_since in the future saturates to zero age
        // rather than panicking or wrapping to a huge duration.
        let now = Instant::now();
        let future = now + Duration::from_secs(60);
        assert_eq!(
            idle_age_bucket_at(Some(future), now),
            IdleAgeBucket::Afterglow,
        );
    }

    // ── next_attention_index: the A-g candidate picker ──
    // Row tuples are (has_alert, is_idle, hidden) in sidebar visual order.

    const RUNNING: (bool, bool, bool) = (false, false, false);
    const IDLE: (bool, bool, bool) = (false, true, false);
    const IDLE_HIDDEN: (bool, bool, bool) = (false, true, true);
    const ALERT: (bool, bool, bool) = (true, false, false);
    const ALERT_HIDDEN: (bool, bool, bool) = (true, true, true);

    #[test]
    fn tiered_picker_orders_alert_waiting_errored_idle_then_cycles() {
        // Visual order: idle, errored, waiting, alert, running.
        let rows = [Some(3), Some(2), Some(1), Some(0), None];
        assert_eq!(next_attention_index_tiered(&rows, None), Some(3));
        assert_eq!(next_attention_index_tiered(&rows, Some(3)), Some(2));
        assert_eq!(next_attention_index_tiered(&rows, Some(2)), Some(1));
        assert_eq!(next_attention_index_tiered(&rows, Some(1)), Some(0));
        assert_eq!(next_attention_index_tiered(&rows, Some(0)), Some(3), "wraps");
        assert_eq!(next_attention_index_tiered(&rows, Some(4)), Some(3), "off-candidate starts at the top");
        assert_eq!(next_attention_index_tiered(&[None, None], None), None);
    }

    #[test]
    fn no_rows_or_no_candidates_yields_none() {
        assert_eq!(next_attention_index(&[], None), None);
        // Running rows and hidden alert-less idle rows are not candidates.
        assert_eq!(
            next_attention_index(&[RUNNING, IDLE_HIDDEN, RUNNING], Some(0)),
            None,
        );
    }

    #[test]
    fn alerts_win_over_idles_regardless_of_visual_position() {
        // Visual order: idle at 0, alert at 2. First jump must go to the
        // ALERT (priority bucket 1) even though the idle row is higher up.
        let rows = [IDLE, RUNNING, ALERT];
        assert_eq!(next_attention_index(&rows, None), Some(2));
        // Cursor parked on a non-candidate row also lands on the alert.
        assert_eq!(next_attention_index(&rows, Some(1)), Some(2));
    }

    #[test]
    fn cycles_through_priority_ring_and_wraps() {
        // Candidate ring: alerts in visual order (2), then idles (0, 3).
        let rows = [IDLE, RUNNING, ALERT, IDLE];
        assert_eq!(next_attention_index(&rows, Some(2)), Some(0));
        assert_eq!(next_attention_index(&rows, Some(0)), Some(3));
        // Wraps back to the head of the ring.
        assert_eq!(next_attention_index(&rows, Some(3)), Some(2));
    }

    #[test]
    fn hidden_is_skipped_unless_alerting() {
        // A hidden idle session is not a candidate, but an alert overrides
        // hidden (matching the sidebar indicator override).
        let rows = [IDLE_HIDDEN, ALERT_HIDDEN, IDLE];
        assert_eq!(next_attention_index(&rows, None), Some(1));
        assert_eq!(next_attention_index(&rows, Some(1)), Some(2));
        // The hidden idle row (0) is never visited: 2 → back to 1.
        assert_eq!(next_attention_index(&rows, Some(2)), Some(1));
    }

    #[test]
    fn single_candidate_self_cycles() {
        let rows = [RUNNING, IDLE];
        assert_eq!(next_attention_index(&rows, Some(1)), Some(1));
    }
}

#[cfg(test)]
mod pinned_sort_tests {
    use super::*;

    fn bare_ws(id: &str, pinned: bool) -> Workspace {
        Workspace {
            org: None,
            id: id.to_string(),
            name: id.to_string(),
            is_closed: false,
            is_cloud: false,
            repo_url: None,
            worktree_path: None,
            main_repo_path: None,
            worker_vm: None,
            worker_zone: None,
            host_id: cm_daemon::host_id::HostId::local(),
            color: None,
            pinned,
            sessions: vec![],
            tombstones: vec![],
        }
    }

    #[test]
    fn resort_floats_pinned_stably_and_preserves_cursor() {
        let _g = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", tmp.path()) };
        let mut app = App::new(crate::config::Config {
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

        app.workspaces = vec![
            bare_ws("a", false),
            bare_ws("b", true),
            bare_ws("c", false),
            bare_ws("d", true),
        ];
        // Cursor on "a" — after the pinned float it should follow "a"
        // to its new index rather than staying on index 0 ("b").
        app.cursor = Cursor::Workspace(0);

        app.resort_workspaces_for_pin();

        let order: Vec<&str> =
            app.workspaces.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(
            order,
            ["b", "d", "a", "c"],
            "pinned float to the top; stable order within each group"
        );
        assert_eq!(
            app.cursor,
            Cursor::Workspace(2),
            "cursor must follow workspace 'a' across the reorder"
        );
    }
}

#[cfg(test)]
mod nav_quickswitch_tests {
    //! Feature tests for the three Sessions-view navigation additions:
    //! A-; MRU quick-switch (deque + walk semantics), the A-p fuzzy-find
    //! palette (pure match/rank + handler), and the A-i peek (pure line
    //! assembly + scroll clamping). All pure logic / free handlers — no
    //! App, no PTY.
    use super::*;
    use crossterm::event::{KeyEvent, KeyEventKind, KeyEventState};

    fn key(code: KeyCode) -> CrosstermEvent {
        CrosstermEvent::Key(KeyEvent::new(code, KeyModifiers::empty()))
    }

    fn key_mod(code: KeyCode, mods: KeyModifiers) -> CrosstermEvent {
        CrosstermEvent::Key(KeyEvent {
            code,
            modifiers: mods,
            kind: KeyEventKind::Press,
            state: KeyEventState::empty(),
        })
    }

    fn ctx<'a>() -> InputCtx<'a> {
        InputCtx { repo_urls: &[], host_ids: &[], section_ids: &[], antigravity: false }
    }

    // ── palette_match_indices ─────────────────────────────────────

    #[test]
    fn palette_empty_query_returns_all_in_order() {
        let displays = ["alpha", "beta", "gamma"];
        assert_eq!(palette_match_indices("", &displays), vec![0, 1, 2]);
    }

    #[test]
    fn palette_prefix_ranks_before_substring() {
        // "ba" is a prefix of "backend" (idx 2) and a substring of
        // "alpha-bar" (idx 0) and "rebase" (idx 3); "zzz" matches nothing.
        let displays = ["alpha-bar", "zzz", "backend", "rebase"];
        assert_eq!(palette_match_indices("ba", &displays), vec![2, 0, 3]);
    }

    #[test]
    fn palette_match_is_case_insensitive() {
        let displays = ["Fix Login", "deploy", "LOGIN page"];
        assert_eq!(palette_match_indices("login", &displays), vec![2, 0]);
    }

    #[test]
    fn palette_no_match_returns_empty() {
        let displays = ["one", "two"];
        assert!(palette_match_indices("xyz", &displays).is_empty());
    }

    #[test]
    fn palette_groups_preserve_sidebar_order() {
        // Two prefix matches keep their relative order; likewise substrings.
        let displays = ["ab-1", "xab", "ab-2", "yab"];
        assert_eq!(palette_match_indices("ab", &displays), vec![0, 2, 1, 3]);
    }

    // ── mru_record ────────────────────────────────────────────────

    #[test]
    fn mru_record_pushes_front_dedups_and_caps() {
        let mut mru: VecDeque<String> = VecDeque::new();
        mru_record(&mut mru, "a", 3);
        mru_record(&mut mru, "b", 3);
        mru_record(&mut mru, "c", 3);
        assert_eq!(mru, ["c", "b", "a"]);
        // Re-recording an existing uid moves it to the front (no dupes).
        mru_record(&mut mru, "a", 3);
        assert_eq!(mru, ["a", "c", "b"]);
        // Cap evicts the oldest.
        mru_record(&mut mru, "d", 3);
        assert_eq!(mru, ["d", "a", "c"]);
    }

    // ── mru_next_walk_target ──────────────────────────────────────

    fn uids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn walk_first_press_picks_most_recent_other() {
        // Ring: [current A, then MRU deque B, C]. First press → B.
        let list = uids(&["A", "B", "C"]);
        let got = mru_next_walk_target(&list, 0, Some("A"), |_| true);
        assert_eq!(got, Some(1));
    }

    #[test]
    fn walk_advances_deeper_on_repeat_and_wraps_through_start() {
        let list = uids(&["A", "B", "C"]);
        // After the first hop (pos 1, focused B), the next press goes
        // deeper to C — not back to A (classic alt-tab).
        assert_eq!(mru_next_walk_target(&list, 1, Some("B"), |_| true), Some(2));
        // And from C the walk wraps back through the start A.
        assert_eq!(mru_next_walk_target(&list, 2, Some("C"), |_| true), Some(0));
    }

    #[test]
    fn walk_skips_unresolvable_uids() {
        let list = uids(&["A", "dead", "C"]);
        let got = mru_next_walk_target(&list, 0, Some("A"), |u| u != "dead");
        assert_eq!(got, Some(2));
    }

    #[test]
    fn walk_skips_sentinel_start_slot() {
        // Walk started on a non-session row: slot 0 is the empty sentinel,
        // which never resolves — first press lands on the deque head.
        let list = uids(&["", "B", "C"]);
        let got = mru_next_walk_target(&list, 0, None, |u| !u.is_empty());
        assert_eq!(got, Some(1));
        // Wrapping from the last entry skips the sentinel too.
        let got = mru_next_walk_target(&list, 2, Some("C"), |u| !u.is_empty());
        assert_eq!(got, Some(1));
    }

    #[test]
    fn walk_none_when_nothing_resolves() {
        let list = uids(&["A", "B"]);
        assert_eq!(mru_next_walk_target(&list, 0, Some("A"), |_| false), None);
        assert_eq!(mru_next_walk_target(&[], 0, None, |_| true), None);
        // Only the current session in the ring → nowhere to go.
        let solo = uids(&["A"]);
        assert_eq!(mru_next_walk_target(&solo, 0, Some("A"), |_| true), None);
    }

    // ── peek line assembly ────────────────────────────────────────

    fn task_fixture(prompt: Option<&str>, parent: Option<&str>) -> TaskEntry {
        TaskEntry {
            task_id: Some("t1".into()),
            name: "Fix the frobnicator".into(),
            api_status: TaskStatus::Blocked,
            repo_url: None,
            prompt: prompt.map(str::to_string),
            wip_branch: Some("cm/frob".into()),
            session_id: None,
            blocked_at: None,
            is_cloud: false,
            is_continuous: false,
            workspace_id: None,
            project: Some("claude-manager".into()),
            parent_task_id: parent.map(str::to_string),
            worktree_mode: WorktreeMode::Inherit,
            metadata: None,
        }
    }

    #[test]
    fn peek_task_lines_has_title_status_and_full_prompt() {
        let task = task_fixture(Some("line one\nline two"), None);
        let lines = peek_task_lines(&task, None);
        assert_eq!(lines[0], PeekLine::Title("Fix the frobnicator".into()));
        assert_eq!(
            lines[1],
            PeekLine::Status { value: "blocked".into(), status: TaskStatus::Blocked }
        );
        // Full prompt payload, one Text line per prompt line.
        assert!(lines.contains(&PeekLine::Text("line one".into())));
        assert!(lines.contains(&PeekLine::Text("line two".into())));
        // Branch + project fields present.
        assert!(lines.contains(&PeekLine::Field {
            label: "Branch".into(),
            value: "cm/frob".into()
        }));
        assert!(lines.contains(&PeekLine::Field {
            label: "Project".into(),
            value: "claude-manager".into()
        }));
        // No parent → no Parent field.
        assert!(!lines
            .iter()
            .any(|l| matches!(l, PeekLine::Field { label, .. } if label == "Parent")));
    }

    #[test]
    fn peek_task_lines_parent_prefers_name_falls_back_to_id() {
        let task = task_fixture(None, Some("t0"));
        let with_name = peek_task_lines(&task, Some("Parent task"));
        assert!(with_name.contains(&PeekLine::Field {
            label: "Parent".into(),
            value: "Parent task".into()
        }));
        let without = peek_task_lines(&task, None);
        assert!(without.contains(&PeekLine::Field {
            label: "Parent".into(),
            value: "t0".into()
        }));
        // Missing prompt renders the placeholder rather than nothing.
        assert!(without.contains(&PeekLine::Text("(no description)".into())));
    }

    #[test]
    fn peek_workspace_lines_lists_identity_and_sessions() {
        let sessions = vec![
            ("worker".to_string(), "claude".to_string(), "running".to_string(), "sessions (cm-sessions)".to_string()),
            ("shell".to_string(), "bash".to_string(), "idle".to_string(), "local".to_string()),
        ];
        let lines = peek_workspace_lines(
            "my-ws",
            Some("/tmp/wt"),
            Some("/tmp/main"),
            Some("git@github.com:a/b.git"),
            "local",
            &sessions,
        );
        assert_eq!(lines[0], PeekLine::Title("my-ws".into()));
        assert!(lines.contains(&PeekLine::Field {
            label: "Worktree".into(),
            value: "/tmp/wt".into()
        }));
        assert!(lines.contains(&PeekLine::Field { label: "Host".into(), value: "local".into() }));
        assert!(lines.contains(&PeekLine::Text("worker (\u{273b} claude) \u{2014} running \u{2014} Host: sessions (cm-sessions)".into())));
        assert!(lines.contains(&PeekLine::Text("shell ($ shell) \u{2014} idle \u{2014} Host: local".into())));
        // Empty roster shows the placeholder.
        let empty = peek_workspace_lines("ws", None, None, None, "local", &[]);
        assert!(empty.contains(&PeekLine::Text("(none)".into())));
    }

    #[test]
    fn shell_peek_labels_the_terminal_and_omits_agent_prompt_provenance() {
        let lines = peek_session_lines("terminal", "bash", "uid-shell", "local", Some("old-snapshot"), Some("agent instructions"));
        assert_eq!(lines, vec![
            PeekLine::Field { label: "Shell".into(), value: "terminal ($ shell)".into() },
            PeekLine::Field { label: "Uid".into(), value: "uid-shell".into() },
            PeekLine::Field { label: "Host".into(), value: "local".into() },
        ]);
    }

    #[test]
    fn peek_session_lines_include_provenance_when_present() {
        let lines = peek_session_lines(
            "worker",
            "claude",
            "uid-1",
            "sessions (cm-sessions)",
            Some("snap-a"),
            Some("do the thing"),
        );
        assert!(lines.contains(&PeekLine::Field {
            label: "Session".into(),
            value: "worker (\u{273b} claude)".into()
        }));
        assert!(lines.contains(&PeekLine::Field {
            label: "Seeded from".into(),
            value: "snap-a".into()
        }));
        assert!(lines.contains(&PeekLine::Field {
            label: "Last prompt".into(),
            value: "do the thing".into()
        }));
        // Absent provenance → the fields are omitted entirely.
        let bare = peek_session_lines("worker", "claude", "uid-1", "unknown", None, None);
        assert_eq!(bare.len(), 3);
    }

    #[test]
    fn peek_host_renders_configured_and_unknown_hosts() {
        use crate::hosts::{HostConfig, HostId, HostsConfig, HostTransport};
        let mut hosts = HostsConfig::synthesized_local_default();
        hosts.hosts.push(HostConfig {
            id: HostId::new("sessions"),
            transport: HostTransport::SshUnix {
                ssh_host: "cm-sessions".into(), ssh_user: None, remote_socket: "/tmp/daemon.sock".into(),
            },
            default: false, operator_token: None, operator_token_file: None,
        });
        for (id, expected) in [
            ("local", "local"),
            ("sessions", "sessions (cm-sessions)"),
            ("", "unknown"),
            ("gone", "gone (unknown host; not in hosts.toml)"),
        ] {
            let host = peek_host(&hosts, &HostId::new(id));
            let lines = peek_session_lines("worker", "claude", "uid-1", &host, None, None);
            assert_eq!(lines[2], PeekLine::Field { label: "Host".into(), value: expected.into() });
        }
    }

    // ── handle_session_palette ────────────────────────────────────

    fn palette_candidates() -> Vec<PaletteCandidate> {
        vec![
            PaletteCandidate {
                target: PaletteTarget::Workspace { ws_id: "ws-1".into() },
                display: "alpha".into(),
            },
            PaletteCandidate {
                target: PaletteTarget::Session { uid: "u-beta".into() },
                display: "alpha / beta".into(),
            },
            PaletteCandidate {
                target: PaletteTarget::Session { uid: "u-gamma".into() },
                display: "alpha / gamma".into(),
            },
        ]
    }

    #[test]
    fn palette_typing_edits_query_and_resets_selection() {
        let cands = palette_candidates();
        let mut query = String::new();
        let mut selected = 2usize;
        // Plain 'g' types into the query (it must NOT move the selection).
        let o = handle_session_palette(
            &cands,
            &mut query,
            &mut selected,
            ctx(),
            &key(KeyCode::Char('g')),
        );
        assert!(matches!(o, InputOutcome::Consumed));
        assert_eq!(query, "g");
        assert_eq!(selected, 0);
        // Backspace pops.
        handle_session_palette(
            &cands,
            &mut query,
            &mut selected,
            ctx(),
            &key(KeyCode::Backspace),
        );
        assert_eq!(query, "");
    }

    #[test]
    fn palette_enter_submits_selected_filtered_row() {
        let cands = palette_candidates();
        let mut query = "gamma".to_string();
        let mut selected = 0usize;
        let o = handle_session_palette(
            &cands,
            &mut query,
            &mut selected,
            ctx(),
            &key(KeyCode::Enter),
        );
        match o {
            InputOutcome::Submit(SubmitAction::PaletteJump {
                target: PaletteTarget::Session { uid },
            }) => assert_eq!(uid, "u-gamma"),
            other => panic!("expected PaletteJump for u-gamma, got {:?}", other),
        }
    }

    #[test]
    fn palette_selection_moves_on_down_tab_not_plain_j() {
        let cands = palette_candidates();
        let mut query = String::new();
        let mut selected = 0usize;
        handle_session_palette(&cands, &mut query, &mut selected, ctx(), &key(KeyCode::Down));
        assert_eq!(selected, 1);
        handle_session_palette(&cands, &mut query, &mut selected, ctx(), &key(KeyCode::Tab));
        assert_eq!(selected, 2);
        // Wraps.
        handle_session_palette(&cands, &mut query, &mut selected, ctx(), &key(KeyCode::Down));
        assert_eq!(selected, 0);
        // Ctrl-k moves up (wrapping); plain 'j' types instead.
        handle_session_palette(
            &cands,
            &mut query,
            &mut selected,
            ctx(),
            &key_mod(KeyCode::Char('k'), KeyModifiers::CONTROL),
        );
        assert_eq!(selected, 2);
        assert_eq!(query, "");
        handle_session_palette(&cands, &mut query, &mut selected, ctx(), &key(KeyCode::Char('j')));
        assert_eq!(query, "j");
    }

    #[test]
    fn palette_esc_and_alt_p_cancel_enter_on_no_match_cancels() {
        let cands = palette_candidates();
        let mut query = String::new();
        let mut selected = 0usize;
        let o = handle_session_palette(&cands, &mut query, &mut selected, ctx(), &key(KeyCode::Esc));
        assert!(matches!(o, InputOutcome::Cancel));
        let o = handle_session_palette(
            &cands,
            &mut query,
            &mut selected,
            ctx(),
            &key_mod(KeyCode::Char('p'), KeyModifiers::ALT),
        );
        assert!(matches!(o, InputOutcome::Cancel));
        let mut no_match = "zzzz".to_string();
        let o = handle_session_palette(
            &cands,
            &mut no_match,
            &mut selected,
            ctx(),
            &key(KeyCode::Enter),
        );
        assert!(matches!(o, InputOutcome::Cancel));
    }

    // ── handle_task_peek ──────────────────────────────────────────

    #[test]
    fn task_peek_scroll_clamps_both_ends() {
        let mut scroll = 0u16;
        // Down past the max clamps at max.
        for _ in 0..5 {
            handle_task_peek(&mut scroll, 3, &key(KeyCode::Char('j')));
        }
        assert_eq!(scroll, 3);
        handle_task_peek(&mut scroll, 3, &key(KeyCode::PageDown));
        assert_eq!(scroll, 3);
        // Up past zero saturates.
        handle_task_peek(&mut scroll, 3, &key(KeyCode::PageUp));
        assert_eq!(scroll, 0);
        handle_task_peek(&mut scroll, 3, &key(KeyCode::Char('k')));
        assert_eq!(scroll, 0);
        // PgDn respects the max mid-flight.
        handle_task_peek(&mut scroll, 25, &key(KeyCode::PageDown));
        assert_eq!(scroll, 10);
    }

    #[test]
    fn task_peek_esc_and_alt_i_close() {
        let mut scroll = 0u16;
        let o = handle_task_peek(&mut scroll, 0, &key(KeyCode::Esc));
        assert!(matches!(o, InputOutcome::Cancel));
        let o = handle_task_peek(&mut scroll, 0, &key_mod(KeyCode::Char('i'), KeyModifiers::ALT));
        assert!(matches!(o, InputOutcome::Cancel));
        let o = handle_task_peek(&mut scroll, 0, &key(KeyCode::Char('q')));
        assert!(matches!(o, InputOutcome::Cancel));
    }
}

#[cfg(test)]
mod task_scope_tests {
    //! The TUI-served descendant check reads the full planning ancestry, so
    //! a done subtask (left out of the sidebar's running/blocked `tasks`)
    //! stays in its parent's scope. Mirrors the daemon's planning fallback.
    use crate::control::methods::task_is_self_or_descendant_of;

    #[test]
    fn done_subtasks_stay_in_scope_through_the_planning_ancestry() {
        let mut app = crate::app::sections::layout_tests::test_app();
        for (task, parent) in [
            ("sub-done", Some("orch")),
            ("sub-grand", Some("sub-done")),
            ("unrelated", Some("other-root")),
            ("other-root", None),
            ("cyc-a", Some("cyc-b")),
            ("cyc-b", Some("cyc-a")),
        ] {
            app.sidebar_task_parents.insert(task.into(), parent.map(str::to_string));
        }
        assert!(task_is_self_or_descendant_of(&app, "sub-done", "orch"));
        assert!(task_is_self_or_descendant_of(&app, "sub-grand", "orch"));
        assert!(!task_is_self_or_descendant_of(&app, "unrelated", "orch"));
        assert!(!task_is_self_or_descendant_of(&app, "cyc-a", "orch"));
        assert!(!task_is_self_or_descendant_of(&app, "never-seen", "orch"));
        // Without the snapshot the old answer stands.
        app.sidebar_task_parents.clear();
        assert!(!task_is_self_or_descendant_of(&app, "sub-done", "orch"));
    }

    /// The daemon's `task.update_tree` carries every subtask edge from the
    /// planning snapshot, not just the sidebar's running/blocked rows, so a
    /// done subtask stays in its parent's scope on the daemon too.
    #[test]
    fn the_tree_push_carries_every_subtask_edge() {
        let mut app = crate::app::sections::layout_tests::test_app();
        for (task, parent) in [
            ("sub-done", Some("orch")),
            ("sub-backlog", Some("sub-done")),
            ("orch", None),
            ("old-root", None),
        ] {
            app.sidebar_task_parents.insert(task.into(), parent.map(str::to_string));
        }
        let rows = app.task_tree_push_entries();
        assert_eq!(
            rows,
            vec![
                ("sub-backlog".to_string(), Some("sub-done".to_string()), None),
                ("sub-done".to_string(), Some("orch".to_string()), None),
            ],
            "subtask edges only; a top-level task the tree lacks already reads as top-level",
        );
    }
}
