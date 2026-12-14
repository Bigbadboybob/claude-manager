//! Input layer: InputMode state machine, per-mode handle_* functions, SubmitAction dispatch, form Mut bags, yank/clipboard.

use super::*;

/// Modal input state.
pub(super) enum InputMode {
    /// Normal operation — keys go to terminal or app navigation.
    Normal,
    ContinuousControl(super::continuous_control::Menu),
    /// A-F: fork the focused session's conversation into a new task.
    ForkSession(super::fork::ForkForm),
    /// Alt+Shift+E (#25): hand the session over to another engine/model.
    Handoff(super::handoff::HandoffForm),
    WorktreeCleanup(super::worktree_cleanup::Menu),
    /// Configuring a new workspace and its initial agent session.
    NewSession {
        engine: LaunchEngine,
        label_text: String,
        branch_text: String,
        idle_timeout_text: String,
        repo_url: String,
        /// `Some(snapshot_name)` when the session should be cloned from
        /// that agent-memory snapshot. Filled in via the picker invoked
        /// from field 4. See chunk 5 in DESIGN_AGENT_MEMORIES.md.
        seed_from: Option<String>,
        /// Host the new workspace is created on. Seeded from `active_host`
        /// at form-open so an operator who doesn't touch the field gets
        /// today's behavior; cycled with ←/→ on field 5. Host is fixed at
        /// creation — this picker makes the per-A-n choice explicit instead
        /// of forcing an `A-H` to pre-aim the global `active_host`.
        host_id: cm_daemon::host_id::HostId,
        /// 0 = repo (←/→ to cycle), 1 = name, 2 = branch, 3 = idle timeout,
        /// 4 = seed-from (Enter opens snapshot picker, Esc clears),
        /// 5 = host (←/→ to cycle the configured hosts),
        /// 6 = engine (←/→ cycles; changing engine clears seed-from)
        active_field: u8,
    },
    /// Picking a session type to add to a workspace.
    ///
    /// Target identified by stable `workspace_id` (NOT positional index).
    /// Backend events can fire `reconcile_tasks` while the form is open,
    /// which sorts `self.workspaces`. A stored index would silently point
    /// at the wrong workspace by submit time — the seeded clone could
    /// land in the wrong worktree. See chunk-3's SaveSnapshot fix for
    /// the same pattern.
    NewTerminalSession {
        workspace_id: String,
        session_type: String,
        /// Task scope inherited from the cursor when A-s was pressed (a
        /// session's task, or the workspace row's task). None = no task.
        task_id: Option<String>,
        /// `Some(snapshot_name)` when the session should be cloned from
        /// that agent-memory snapshot. Cleared whenever `session_type`
        /// changes — the picker filtered to a specific engine, and we
        /// can't carry a Codex snapshot across to a Claude session.
        seed_from: Option<String>,
        /// proper-resume: `Some(transcript_id)` when the session should
        /// RESUME an existing conversation of this worktree (`claude
        /// --resume <id>` / `codex resume <id>`), with the row bound to
        /// it from the start. Mutually exclusive with `seed_from` (a
        /// seed is itself a resume of a cloned snapshot); picking one
        /// clears the other, and a `session_type` change clears both.
        resume_from: Option<String>,
        /// 0 = session type (j/k cycles), 1 = seed-from (Enter picks),
        /// 2 = resume-from (Enter picks a transcript, Esc clears).
        active_field: u8,
    },
    /// Editing session settings.
    SessionSettings {
        /// Positions are re-resolved from `session_uid` before every key
        /// (see `refresh_session_settings_indices`): the sidebar re-sorts
        /// `workspaces` on each task-feed update, so positions captured at
        /// open can name a different session by the time the form saves.
        ws_index: usize,
        session_index: usize,
        session_uid: String,
        session_host: cm_daemon::host_id::HostId,
        name: String,
        idle_timeout: String,
        burst_threshold: String,
        hidden: bool,
        notify_on_idle: bool,
        /// Global-permissions grant. When on, this session's MCP agent
        /// can prompt/read/control ANY session, not just descendants.
        global_perms: bool,
        /// Accent color for this session's sidebar row — a `USER_COLORS`
        /// name, picked in the color grid. `None` = inherit workspace color.
        color: Option<String>,
        /// Read-only provenance: name of the agent-memory snapshot this
        /// session was cloned from, if any. Surfaced at the bottom of the
        /// dialog when `Some`. Not editable from settings.
        seeded_from_snapshot: Option<String>,
        /// proper-resume: the row's current transcript binding (display
        /// only — Enter on the Transcript field opens the picker, which
        /// applies the bind itself).
        transcript_id: Option<String>,
        /// The row's engine, so the Transcript field can read `[N/A]`
        /// for bash.
        session_type: String,
        member_section: Option<MemberSectionForm>,
        /// 0 = name, 1 = idle timeout, 2 = burst threshold, 3 = hidden,
        /// 4 = notify on idle, 5 = global perms, 6 = color,
        /// 7 = transcript (Enter opens the picker)
        active_field: u8,
    },
    /// proper-resume: pick a transcript of the target's worktree —
    /// either to BIND an existing row to it (A-e → Transcript) or to
    /// RESUME a new session from it (A-s → Resume). Candidates are
    /// listed once at open (newest first); `target` says where the pick
    /// lands.
    TranscriptPicker {
        candidates: Vec<TranscriptCandidate>,
        selected: usize,
        target: TranscriptPickTarget,
    },
    /// Workspace settings: display label (branch and worktree path stay
    /// the same), accent color, the pinned flag, the sidebar section and,
    /// when tasks are bound, the workspace's task: its name, lead and
    /// default models (the task header whose form had them is gone,
    /// 2026-11-05).
    WorkspaceSettings {
        workspace_id: String,
        name: String,
        /// Accent color (`USER_COLORS` name); cascades to the workspace's
        /// sessions unless they set their own.
        color: Option<String>,
        /// Pinned workspaces sort to the top of the sidebar.
        pinned: bool,
        /// Sidebar section choice (see `cycle_section_choice`): `None` =
        /// auto (follow the display root), `Some("")` = loose when top-level,
        /// `Some(id)` = that section.
        section: Option<String>,
        /// The tasks the workspace row stands for (`App::workspace_tasks`);
        /// empty for a taskless workspace.
        tasks: Vec<WorkspaceTaskEdit>,
        anchor: Option<String>,
        anchor_choices: Vec<(String, String)>,
        /// Which of `tasks` the task fields show (←/→ on the Task field).
        task_at: usize,
        /// 0 = name, 1 = color, 2 = pinned, 3 = section; with a task also
        /// 4 = task name, 5 = lead, 6/7 = default claude/codex model;
        /// 8 = display anchor (also available without a task).
        active_field: u8,
    },
    /// Create (`section_id == None`) or edit a sidebar section: name and
    /// accent color. Opened via A-N (new) or A-e on a section header.
    SectionSettings {
        section_id: Option<String>,
        name: String,
        color: Option<String>,
        /// 0 = name, 1 = color
        active_field: u8,
    },
    /// Save the focused session as a named agent-memory snapshot. Opened
    /// via A-b in Sessions view; see `DESIGN_AGENT_MEMORIES.md` (chunk 3).
    ///
    /// Target identified by stable IDs (workspace id + session uid) — NOT
    /// by indices. Backend events can reorder `App.workspaces` while the
    /// modal is open, so indices would silently point at the wrong session
    /// (or fall out of bounds) by submit time.
    ///
    /// `error` is set when a submit fails so the modal can stay open and
    /// surface the reason inline (e.g. name conflict, no transcript yet).
    SaveSnapshot {
        workspace_id: String,
        session_uid: String,
        name_text: String,
        description_text: String,
        /// 0 = name, 1 = description.
        active_field: u8,
        error: Option<String>,
    },
    /// Browse / detail / rename / delete the agent-memory snapshot catalog.
    /// Opened via A-z in Sessions view. `mode` tracks the active sub-view
    /// (the catalog modal stays one InputMode variant rather than a family
    /// of variants, so the snapshots list is loaded once on open and shared
    /// across all sub-modes — list re-reads only happen after a rename or
    /// delete commits).
    ///
    /// `is_picker` toggles select-and-return semantics for chunk 5's
    /// seed-from-snapshot field: when true, Enter on a row would return
    /// the snapshot name to the caller instead of opening Detail, and
    /// rename / delete are disabled. Currently unused — chunk 4 only opens
    /// the catalog in browse mode (`is_picker = false`).
    SnapshotCatalog {
        snapshots: Vec<agent_memory::Snapshot>,
        selected: usize,
        mode: CatalogMode,
        /// `Some` when the catalog was opened in picker mode from a parent
        /// form — Enter on a row submits `SnapshotPicked` and the dispatch
        /// returns to that form with `seed_from` set. `None` for the
        /// stand-alone catalog opened via A-z.
        picker_target: Option<PickerTarget>,
        /// Transient error/status string surfaced at the bottom of the
        /// catalog (e.g. "Delete failed: …"). Cleared on the next user
        /// input so it doesn't linger across mode transitions.
        status_msg: Option<String>,
    },
    /// Picking which workflow to launch when more than one is defined.
    WorkflowPicker {
        // Stable workspace id captured at modal-open. Re-resolved to a current
        // index at use time (`resolve_workspace_by_id`) — a backend tick can
        // reorder/remove `workspaces` while the modal is open, so a frozen raw
        // index would target the wrong workspace.
        ws_id: String,
        focused_si: Option<usize>,
        names: Vec<String>,
        selected: usize,
        /// migrate-tui-local Issue I: the task scope the launch
        /// descends from, captured at A-f time from the cursor's
        /// row (a session's task, or the workspace row's task).
        /// Threaded through to
        /// `LaunchWorkflow` so the controller's
        /// `spawn_workflow_session` records the daemon-side
        /// `DaemonSession.task_id` at spawn time. `None` for
        /// workspace-scope launches (cursor wasn't on a task);
        /// the existing-slot inheritance fallback still applies.
        cursor_task_id: Option<String>,
    },
    /// Confirming launch of a workflow on a workspace.
    WorkflowLaunchConfirm {
        // Stable workspace id (see `WorkflowPicker::ws_id`) — re-resolved to a
        // current index at draw + launch time.
        ws_id: String,
        workflow_name: String,
        /// One slot per role, in presentation order.
        slots: Vec<WorkflowSlotChoice>,
        /// Index of the slot whose option can currently be cycled. When equal
        /// to `slots.len()`, focus is on the goal text field.
        active_slot: usize,
        /// Optional run-level goal typed by the user. Persists on the run so
        /// templates' `{{ goal }}` expands to it across restarts.
        goal: String,
        /// migrate-tui-local Issue I: launching task scope, see
        /// `WorkflowPicker::cursor_task_id`.
        cursor_task_id: Option<String>,
    },
    /// Showing a workflow run's history.
    WorkflowHistory {
        run_id: String,
    },
    /// Picker over past workspaces (closed or all-tasks-done) so the user
    /// can reopen one without cluttering the sidebar. Opened via A-O from
    /// Sessions view. Carries the candidate list up-front instead of
    /// recomputing on every input event. `query` is the type-to-filter
    /// text; `selected` indexes the FILTERED view
    /// ([`past_workspace_match_indices`]), not `candidates`.
    PastWorkspacePicker {
        candidates: Vec<PastCandidate>,
        query: String,
        selected: usize,
    },
    /// Fuzzy-find palette over sessions + workspace headers (A-p,
    /// Sessions view). Candidate rows are snapshotted at open; each
    /// carries a stable id (`PaletteTarget`) resolved against the live
    /// rows at submit time, so a mid-modal reconcile can't misjump.
    SessionPalette {
        candidates: Vec<PaletteCandidate>,
        query: String,
        selected: usize,
    },
    /// Persistent sidebar filter edited by A-/. Enter applies it; pressing
    /// A-/ again while the filter is active clears it.
    SidebarSearch {
        query: String,
    },
    /// Read-only info overlay for the focused row (A-i, Sessions view):
    /// bound-task detail (name/status/prompt) or the workspace fallback.
    /// `lines` are assembled once at open. `max_scroll` is written back
    /// by the draw each frame (the only place the final wrap width is
    /// known) and clamps `scroll` in the handler.
    TaskPeek {
        lines: Vec<PeekLine>,
        scroll: u16,
        max_scroll: u16,
    },
    /// Generic y/N confirmation overlay. The action runs only on `y`/`Y`/Enter;
    /// `n`/`N`/Esc cancels. Used to gate destructive keys (A-D, A-x).
    Confirm {
        prompt: String,
        action: ConfirmAction,
    },
}

/// Snapshot of a past workspace surfaced in the A-O picker. Local paths
/// are checked at modal-open time; remote existence remains unknown so
/// cloud workspaces are not labelled gone based on the laptop filesystem.
#[derive(Clone, Debug)]
pub struct PastCandidate {
    pub ws_id: String,
    pub display: String,
    pub worktree_path: Option<std::path::PathBuf>,
    pub worktree_exists: Option<bool>,
    /// Latest tombstone `exited_at` if any — used to sort most-recent first.
    pub last_exited_at: f64,
    /// Lowercased search fields, computed once at modal open so filtering
    /// 2,700+ rows per keystroke is a pure in-memory scan: workspace name,
    /// bound task names + wip branches, worktree path, session/tombstone
    /// labels, host.
    pub search_fields: Vec<String>,
    /// Why the workspace's last session closed, when that explains it
    /// ("closed: task done"); shown beside the name.
    pub note: Option<&'static str>,
}

impl PastCandidate {
    /// Builds `search_fields` from raw (non-lowercased) values, dropping
    /// empties.
    pub fn search_fields_from<'a>(fields: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        fields
            .into_iter()
            .filter(|f| !f.is_empty())
            .map(|f| f.to_lowercase())
            .collect()
    }
}

/// A-O picker filter: case-insensitive substring over each candidate's
/// `search_fields`. Same ranking as the A-p palette (prefix matches —
/// any field STARTING with the query — first, then substring matches),
/// each group keeping the candidates' newest-first order. Empty query =
/// everything. Returns indices into `candidates`.
pub(crate) fn past_workspace_match_indices(query: &str, candidates: &[PastCandidate]) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return (0..candidates.len()).collect();
    }
    rank_prefix_then_substring(candidates.len(), |i| {
        let fields = &candidates[i].search_fields;
        if fields.iter().any(|f| f.starts_with(&q)) {
            Some(true)
        } else if fields.iter().any(|f| f.contains(&q)) {
            Some(false)
        } else {
            None
        }
    })
}

#[derive(Clone, Debug)]
pub enum ConfirmAction {
    MarkDone,
    Delete,
    /// A-x on a section header: remove the section (members become loose).
    DeleteSection { section_id: String },
    StopWorkflow { run_id: String },
    /// Y/n prompt that follows A-O reopen when the workspace had any
    /// tombstoned sessions. Y respawns one session per tombstone (claude
    /// /codex resume via `--resume`, bash starts fresh in the worktree).
    RestoreTombstones { ws_id: String },
    /// Y/n after A-w closed a workspace's last agent: close the workspace
    /// too (its idle bash panes with it; a busy one keeps it open).
    CloseAfterLastAgent { ws_id: String },
    /// The one-time startup offer (`maybe_offer_bash_only_sweep`).
    CloseBashOnlyWorkspaces { ws_ids: Vec<String> },
    /// Alt+T (#24): move this session's conversation to a fresh transcript.
    RotateTranscript { uid: String, host: cm_daemon::host_id::HostId },
    /// Explicit operator authorization for this exact background identity.
    BackgroundRecovery { uid: String, host: crate::hosts::HostId, identity: serde_json::Value, prompt: String },
    ReconcileBackground { uid: String, host: crate::hosts::HostId, identity: serde_json::Value, prompt: String },
}

/// Per-role slot in the launch modal. The user cycles through `options` with
/// left/right; `option_index` points at the currently-selected one.
#[derive(Clone, Debug)]
pub struct WorkflowSlotChoice {
    pub role: String,
    pub options: Vec<WorkflowSlotSource>,
    pub option_index: usize,
}

impl WorkflowSlotChoice {
    pub fn source(&self) -> &WorkflowSlotSource {
        &self.options[self.option_index]
    }
    pub fn cycle(&mut self, delta: i32) {
        if self.options.is_empty() {
            return;
        }
        let len = self.options.len() as i32;
        let next = ((self.option_index as i32 + delta).rem_euclid(len)) as usize;
        self.option_index = next;
    }
}

#[derive(Clone, Debug)]
pub enum WorkflowSlotSource {
    /// Use an existing session on the workspace, by index within `ws.sessions`.
    Existing(usize),
    /// Spawn a new session with the given engine.
    New(Engine),
}

/// Phase 3 (doc/existing-session-binding.md): map a launch modal's slots to the
/// `role -> daemon_session_uid` bindings forwarded to `start_workflow`. A slot
/// whose selected source is `Existing(si)` contributes `role -> uid` when
/// `session_uids[si]` is `Some` (a daemon-owned session); `New` slots — and any
/// `Existing(si)` pointing at a session that has no daemon uid or no longer
/// exists (out-of-range after a mid-modal reconcile) — contribute nothing, so
/// the daemon fresh-spawns those roles. `session_uids[i]` is
/// `ws.sessions[i].session.daemon_session_uid`: the DAEMON session uid, never
/// the local `TerminalSession` UI handle.
pub(crate) fn slots_to_role_sessions(
    slots: &[WorkflowSlotChoice],
    session_uids: &[Option<String>],
) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for slot in slots {
        if let WorkflowSlotSource::Existing(si) = slot.source() {
            if let Some(uid) = session_uids.get(*si).and_then(|u| u.clone()) {
                map.insert(slot.role.clone(), uid);
            }
        }
    }
    map
}

/// Map a launch modal's slots to the `role -> engine` overrides forwarded to
/// `start_workflow`. A slot whose selected source is `New(engine)` contributes
/// `role -> "claude-code"|"codex"` ONLY when the chosen engine differs from the
/// role's TOML default (always `options[0]`, the Enter default) — so a launch
/// where every fresh slot keeps its default is byte-identical on the wire to the
/// pre-engine-choice call (the daemon's `role_engines` param is
/// `#[serde(default)]`). `Existing` slots contribute nothing: a bound session
/// keeps its own engine, which the daemon never overrides.
pub(crate) fn slots_to_role_engines(
    slots: &[WorkflowSlotChoice],
) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for slot in slots {
        if let WorkflowSlotSource::New(engine) = slot.source() {
            let default_engine = match slot.options.first() {
                Some(WorkflowSlotSource::New(e)) => Some(e),
                _ => None,
            };
            if default_engine != Some(engine) {
                let wire = match engine {
                    Engine::ClaudeCode => "claude-code",
                    Engine::Codex => "codex",
                };
                map.insert(slot.role.clone(), wire.to_string());
            }
        }
    }
    map
}

/// Read-only context handlers may need to make decisions. The whole-App
/// reference is too coarse — only fields actually needed by some handler
/// land here. The dispatcher builds this fresh per call.
pub(crate) struct InputCtx<'a> {
    /// Current form host advertised daemon-composed Antigravity launches.
    pub antigravity: bool,
    /// Repo URLs in the user's config, sorted by repo name. Used by
    /// `handle_new_session` to cycle the repo picker (←/→).
    pub repo_urls: &'a [String],
    /// Configured host ids (local + any `~/.cm/hosts.toml` entries), in
    /// config order. Used by `handle_new_session` to cycle the host picker
    /// (←/→) on field 5. Empty in contexts where host selection doesn't
    /// apply — cycling is then a no-op.
    pub host_ids: &'a [cm_daemon::host_id::HostId],
    /// Sidebar section ids in display order, for the ←/→ section picker
    /// on the workspace settings form (`cycle_section_choice`).
    pub section_ids: &'a [String],
}

/// Post-condition signal from a per-mode handler back to the dispatcher.
/// Handlers stay pure-ish: they mutate their own mode payload in place
/// (typing characters, cycling fields) and surface app-level transitions
/// through this enum.
#[derive(Debug, Clone)]
pub(crate) enum InputOutcome {
    /// Event handled by the modal; no app-level state change.
    Consumed,
    /// Event was not for any modal — fall through to terminal/app keys.
    /// Only `InputMode::Normal` returns this.
    Ignored,
    /// Reset `input_mode` to `Normal`. Used by Esc / explicit cancels.
    Cancel,
    /// Reset `input_mode` to `Normal` AND fire a side effect.
    Submit(SubmitAction),
    /// Keep the modal OPEN but surface a status message — inline validation
    /// feedback (e.g. a required field left empty) so a rejected keystroke
    /// isn't a silent no-op.
    Status(String),
}

/// Side effects requested by a `Submit` outcome. The dispatcher matches
/// on this and invokes the relevant `App` method; the handlers
/// themselves never see `&mut App`.
#[derive(Debug, Clone)]
pub(crate) enum SubmitAction {
    /// A-F form submitted; the form itself rides in the replaced input mode.
    ForkSession,
    /// Alt+T confirmed: rotate `uid`'s transcript now.
    RotateTranscript { uid: String, host: cm_daemon::host_id::HostId },
    BackgroundRecovery { uid: String, host: crate::hosts::HostId, identity: serde_json::Value, prompt: String },
    ReconcileBackground { uid: String, host: crate::hosts::HostId, identity: serde_json::Value, prompt: String },
    /// Alt+Shift+E form submitted (the form rides in the replaced mode).
    Handoff,
    /// Submit attempted but the inputs produced no work to do (e.g.
    /// empty workspace name, no workflow selected). Modal still closes.
    None,
    /// A-n with "Reports to" set: create the workspace's task under
    /// `parent`, then launch it task-bound (see
    /// `App::create_reporting_workspace`).
    CreateReportingWorkspace {
        engine: LaunchEngine,
        repo_url: String,
        label: String,
        branch: Option<String>,
        in_place: bool,
        host_id: cm_daemon::host_id::HostId,
        parent: crate::task_picker::TaskChoice,
        /// Explicit Model field value; `None` = task default, else engine default.
        model: Option<String>,
        effort: Option<String>,
    },
    CreateLocalSession {
        engine: LaunchEngine,
        repo_url: String,
        label: String,
        branch: Option<String>,
        idle_timeout_secs: u16,
        seed_from: Option<String>,
        /// `true` when the branch field held the `.` sentinel: launch
        /// in-place in the main repo (no worktree, no branch). `branch`
        /// is `None` in that case.
        in_place: bool,
        /// Host chosen on the A-n form (defaults to `active_host`). The
        /// create path pins the new workspace to THIS host — local →
        /// existing local create path, remote → `create_remote_session`.
        host_id: cm_daemon::host_id::HostId,
        /// Explicit Model field value; `None` = engine default.
        model: Option<String>,
        effort: Option<String>,
    },
    SpawnSessionOnWorkspace {
        workspace_id: String,
        session_type: String,
        task_id: Option<String>,
        seed_from: Option<String>,
        /// proper-resume: resume this transcript instead of starting a
        /// fresh conversation (see `InputMode::NewTerminalSession`).
        resume_from: Option<String>,
        /// Explicit Model field value; `None` = the recorded model of a
        /// resumed row, else the task default, else the engine default.
        model: Option<String>,
        effort: Option<String>,
    },
    /// Open the snapshot catalog in picker mode from the A-n form. Carries
    /// the form state so the catalog can re-open the form (with seed_from
    /// set on pick or unchanged on cancel) on submit / cancel.
    OpenSnapshotPickerForNewSession {
        engine: LaunchEngine,
        label_text: String,
        branch_text: String,
        idle_timeout_text: String,
        repo_url: String,
        existing_seed_from: Option<String>,
        /// Carried through the picker round-trip so the chosen host
        /// survives a snapshot pick/cancel (same rationale as the typed
        /// text fields above).
        host_id: cm_daemon::host_id::HostId,
    },
    /// Open the snapshot catalog in picker mode from the A-s form.
    OpenSnapshotPickerForNewTerminalSession {
        workspace_id: String,
        session_type: String,
        task_id: Option<String>,
        existing_seed_from: Option<String>,
        existing_resume_from: Option<String>,
    },
    /// proper-resume: open the transcript picker from the A-s form's
    /// Resume field.
    OpenTranscriptPickerForNewTerminalSession {
        workspace_id: String,
        session_type: String,
        task_id: Option<String>,
        existing_seed_from: Option<String>,
        existing_resume_from: Option<String>,
    },
    /// proper-resume: open the transcript picker from the A-e form's
    /// Transcript field, to rebind the focused row. Indices are the
    /// form's own (resolved to stable ids at open, like every other
    /// A-e submit).
    OpenTranscriptPickerForSession {
        ws_index: usize,
        session_index: usize,
    },
    /// proper-resume: Enter on a `TranscriptPicker` row. The dispatch
    /// pairs it with the picker's `target` (bind the row / return to the
    /// A-s form); reaching `apply_submit_action` without one is a no-op.
    TranscriptPicked {
        id: String,
    },
    SaveSessionSettings {
        ws_index: usize,
        session_index: usize,
        name: String,
        idle_timeout: u16,
        burst_threshold: u16,
        hidden: bool,
        notify_on_idle: bool,
        global_perms: bool,
        color: Option<String>,
        member_section: Option<(String, Option<String>)>,
    },
    SaveWorkspaceSettings {
        workspace_id: String,
        name: String,
        color: Option<String>,
        pinned: bool,
        section: Option<String>,
        anchor: Option<String>,
        /// Changes to the workspace's tasks (only those that changed).
        tasks: Vec<TaskSettingsSave>,
    },
    /// Create (`section_id == None`) or update a sidebar section.
    SaveSection {
        section_id: Option<String>,
        name: String,
        color: Option<String>,
    },
    DeleteSection {
        section_id: String,
    },
    SaveSnapshot {
        workspace_id: String,
        session_uid: String,
        name: String,
        description: String,
    },
    /// Emitted when the catalog is opened in picker mode and the user
    /// presses Enter on a row. Chunk 4 doesn't open the catalog in picker
    /// mode anywhere — chunk 5's seed-from-snapshot field will. The arm
    /// in `apply_submit_action` is a no-op today so the variant exists
    /// to be wired up later.
    SnapshotPicked {
        name: String,
    },
    EnterWorkflowLaunchConfirm {
        ws_id: String,
        focused_si: Option<usize>,
        workflow_name: String,
        /// migrate-tui-local Issue I: launching task scope. See
        /// `InputMode::WorkflowPicker::cursor_task_id`.
        cursor_task_id: Option<String>,
    },
    LaunchWorkflow {
        ws_id: String,
        workflow_name: String,
        slots: Vec<WorkflowSlotChoice>,
        goal: Option<String>,
        /// migrate-tui-local Issue I: launching task scope —
        /// forwarded into `App::launch_workflow` so the daemon
        /// records `DaemonSession.task_id` for fresh workflow
        /// participants. `None` for workspace-scope launches.
        cursor_task_id: Option<String>,
    },
    MarkActiveDone,
    CompleteWithCleanup,
    DeleteActive,
    StopWorkflow {
        run_id: String,
    },
    /// Picker chose a past workspace to reopen.
    ReopenPastWorkspace {
        ws_id: String,
    },
    /// A-p palette chose a row to jump the cursor to. Resolved against
    /// the live workspaces/sessions at apply time.
    PaletteJump {
        target: PaletteTarget,
    },
    SetSidebarFilter { query: String },
    /// Confirmed Y on the "Restore N closed sessions?" prompt.
    RestoreTombstones {
        ws_id: String,
    },
    /// Confirmed Y on "Close workspace … too?" after A-w.
    CloseAfterLastAgent {
        ws_id: String,
    },
    /// Confirmed Y on the one-time bash-only sweep.
    CloseBashOnlyWorkspaces {
        ws_ids: Vec<String>,
    },
}

pub(crate) struct NewSessionMut<'a> {
    pub engine: &'a mut LaunchEngine,
    pub label_text: &'a mut String,
    pub branch_text: &'a mut String,
    pub idle_timeout_text: &'a mut String,
    pub repo_url: &'a mut String,
    pub seed_from: &'a mut Option<String>,
    pub host_id: &'a mut cm_daemon::host_id::HostId,
    pub active_field: &'a mut u8,
    /// Field 7. `report_tasks` are the picker's candidates.
    pub reports_to: &'a mut crate::task_picker::ReportsTo,
    pub picker: &'a mut Option<crate::task_picker::TaskPicker>,
    pub report_tasks: &'a [crate::task_picker::TaskChoice],
    /// Field 8 (`App::form_model`).
    pub model: &'a mut super::model_field::ModelField,
}

pub(crate) struct NewTerminalSessionMut<'a> {
    pub workspace_id: &'a str,
    pub session_type: &'a mut String,
    pub task_id: &'a Option<String>,
    pub seed_from: &'a mut Option<String>,
    pub resume_from: &'a mut Option<String>,
    pub active_field: &'a mut u8,
    /// Field 3 (`App::form_model`).
    pub model: &'a mut super::model_field::ModelField,
}

pub(crate) struct SessionSettingsMut<'a> {
    pub is_shell: bool,
    pub ws_index: usize,
    pub session_index: usize,
    pub name: &'a mut String,
    pub idle_timeout: &'a mut String,
    pub burst_threshold: &'a mut String,
    pub hidden: &'a mut bool,
    pub notify_on_idle: &'a mut bool,
    pub global_perms: &'a mut bool,
    pub color: &'a mut Option<String>,
    pub active_field: &'a mut u8,
}

#[derive(Clone, Debug)]
pub(super) struct MemberSectionForm {
    pub(super) member_id: String,
    pub(super) choice: Option<String>,
    pub(super) effective_label: String,
    pub(super) editable: bool,
}

pub(crate) struct WorkspaceSettingsMut<'a> {
    pub workspace_id: &'a str,
    pub name: &'a mut String,
    pub color: &'a mut Option<String>,
    pub pinned: &'a mut bool,
    pub section: &'a mut Option<String>,
    pub anchor: &'a mut Option<String>,
    pub anchor_choices: &'a [(String, String)],
    pub tasks: &'a mut Vec<WorkspaceTaskEdit>,
    pub task_at: &'a mut usize,
    pub active_field: &'a mut u8,
}

/// The A-e workspace form's fields for one task the workspace row stands
/// for (they were the task header's form until 2026-11-05).
#[derive(Debug, Clone)]
pub(crate) struct WorkspaceTaskEdit {
    pub task_id: String,
    /// The task's name as edited, and as it was when the form opened.
    pub name: String,
    pub orig_name: String,
    /// Lead session pin: None = the rule's choice (`app/tree.rs`).
    pub lead: Option<String>,
    /// `(uid, label)` of the sessions that can be pinned.
    pub lead_choices: Vec<(String, String)>,
    /// The pin when the form opened; a save changes it only if it moved.
    pub lead_pinned: Option<String>,
    /// The task's own default models and efforts.
    pub models: super::model_field::TaskModelsEdit,
}

/// One task's changes from the A-e workspace form.
#[derive(Debug, Clone)]
pub(crate) struct TaskSettingsSave {
    pub task_id: String,
    /// The new name, when it changed (an emptied name keeps the old one).
    pub name: Option<String>,
    /// `Some(pin)` when the lead pin changed (`Some(None)` clears it).
    pub lead: Option<Option<String>>,
    /// Changed default models, `(engine, Some(model) | None = clear)`.
    pub models: Vec<(String, Option<String>)>,
    /// Changed default efforts, the same shape.
    pub efforts: Vec<(String, Option<String>)>,
}

pub(crate) struct SectionSettingsMut<'a> {
    pub section_id: Option<&'a str>,
    pub name: &'a mut String,
    pub color: &'a mut Option<String>,
    pub active_field: &'a mut u8,
}

pub(crate) struct SaveSnapshotMut<'a> {
    pub workspace_id: &'a str,
    pub session_uid: &'a str,
    pub name_text: &'a mut String,
    pub description_text: &'a mut String,
    pub active_field: &'a mut u8,
    /// Cleared on the next user input so the previous error doesn't
    /// linger after the user starts correcting the form.
    pub error: &'a mut Option<String>,
}

/// What to return to after the catalog is opened in picker mode. Carries
/// the form state captured at picker-open time so that Esc (cancel) and
/// Enter (select) can both re-open the parent form with the user's typed
/// input intact. See chunk 5 in DESIGN_AGENT_MEMORIES.md.
///
/// `existing_seed_from` is the form's `seed_from` value at the moment the
/// picker was opened. Picker-cancel restores it (don't silently wipe a
/// previously-picked snapshot just because the user opened the picker to
/// look); picker-select overwrites it with the chosen name.
#[derive(Debug, Clone)]
pub enum PickerTarget {
    NewSession {
        engine: LaunchEngine,
        label_text: String,
        branch_text: String,
        idle_timeout_text: String,
        repo_url: String,
        existing_seed_from: Option<String>,
        /// The host chosen on the form when the picker was opened —
        /// preserved verbatim so a pick/cancel round-trip doesn't reset
        /// the operator's host choice back to the default.
        host_id: cm_daemon::host_id::HostId,
    },
    NewTerminalSession {
        workspace_id: String,
        session_type: String,
        task_id: Option<String>,
        existing_seed_from: Option<String>,
        /// proper-resume: preserved across the snapshot-picker round
        /// trip on cancel; a PICKED snapshot clears it (the two are
        /// mutually exclusive).
        existing_resume_from: Option<String>,
    },
}

/// proper-resume: where a `TranscriptPicker` pick lands.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TranscriptPickTarget {
    /// A-e → Transcript: rebind the identified row. Stable ids, not
    /// indices — the sidebar can reorder while the picker is open.
    BindSession {
        workspace_id: String,
        session_uid: String,
        host: cm_daemon::host_id::HostId,
    },
    /// A-s → Resume: return to the Add Session form with `resume_from`
    /// set. Carries the form's other state so a pick/cancel round-trip
    /// preserves it (same shape as `PickerTarget::NewTerminalSession`).
    NewTerminalSession {
        workspace_id: String,
        session_type: String,
        task_id: Option<String>,
        existing_seed_from: Option<String>,
        existing_resume_from: Option<String>,
    },
}

/// Rebuild the A-s form after a transcript-picker round-trip.
/// `id = Some(picked)` sets `resume_from` and clears any snapshot seed
/// (mutually exclusive); `None` (cancel) restores both as captured.
/// Pure so the round-trip is unit-testable without an `App`.
pub(crate) fn rebuild_form_from_transcript_pick(
    target: TranscriptPickTarget,
    id: Option<String>,
) -> InputMode {
    match target {
        TranscriptPickTarget::NewTerminalSession {
            workspace_id,
            session_type,
            task_id,
            existing_seed_from,
            existing_resume_from,
        } => InputMode::NewTerminalSession {
            workspace_id,
            session_type,
            task_id,
            seed_from: if id.is_some() { None } else { existing_seed_from },
            resume_from: id.or(existing_resume_from),
            active_field: 2,
        },
        // A bind target has no form to return to.
        TranscriptPickTarget::BindSession { .. } => InputMode::Normal,
    }
}

/// Compute the next `InputMode` and optional status toast for an
/// `open_snapshot_catalog` call given the result of
/// `agent_memory::list()`. Pure function so the failure path —
/// especially the recovery that re-opens the parent form when called
/// from a picker — is unit-testable without standing up an `App`.
///
/// - `Ok(snapshots)`: filter by the picker target's engine (if any),
///   build the `SnapshotCatalog` input mode. No status message.
/// - `Err(e)` with `picker_target = Some(t)`: re-open the parent form
///   via `rebuild_form_from_picker` so the user's typed input survives
///   the list failure. Status message describes the error.
/// - `Err(e)` with `picker_target = None`: drop back to `Normal` and
///   surface the error.
fn catalog_open_outcome(
    list_result: Result<Vec<agent_memory::Snapshot>, agent_memory::SnapshotError>,
    picker_target: Option<PickerTarget>,
) -> (InputMode, Option<String>) {
    match list_result {
        Ok(snapshots) => {
            let filtered = match &picker_target {
                Some(t) => {
                    let want = picker_target_engine(t);
                    snapshots
                        .into_iter()
                        .filter(|s| Some(&s.manifest.engine) == want.as_ref())
                        .collect()
                }
                None => snapshots,
            };
            (
                InputMode::SnapshotCatalog {
                    snapshots: filtered,
                    selected: 0,
                    mode: CatalogMode::Browse,
                    picker_target,
                    status_msg: None,
                },
                None,
            )
        }
        Err(e) => {
            let msg = format!("Could not list snapshots: {e}");
            let mode = match picker_target {
                Some(t) => rebuild_form_from_picker(t, None),
                None => InputMode::Normal,
            };
            (mode, Some(msg))
        }
    }
}

/// Rebuild the parent input form after a snapshot picker round-trip.
///
/// - `name = Some(picked)`: overwrite `seed_from` with the picked
///   snapshot (used by `SubmitAction::SnapshotPicked`).
/// - `name = None`: preserve `existing_seed_from` from the target so
///   picker-cancel doesn't silently wipe a previously-picked snapshot
///   (the user opening the picker to look at options should be a no-op
///   if they bail).
///
/// Extracted as a free function so the round-trip is unit-testable
/// without constructing an `App`.
fn rebuild_form_from_picker(target: PickerTarget, name: Option<String>) -> InputMode {
    match target {
        PickerTarget::NewSession {
            engine,
            label_text,
            branch_text,
            idle_timeout_text,
            repo_url,
            existing_seed_from,
            host_id,
        } => InputMode::NewSession {
            engine,
            label_text,
            branch_text,
            idle_timeout_text,
            repo_url,
            seed_from: name.or(existing_seed_from),
            host_id,
            // Keep the picker field selected so the user sees the
            // result of their pick (or non-pick) land in context.
            active_field: 4,
        },
        PickerTarget::NewTerminalSession {
            workspace_id,
            session_type,
            task_id,
            existing_seed_from,
            existing_resume_from,
        } => InputMode::NewTerminalSession {
            workspace_id,
            session_type,
            task_id,
            // A picked snapshot supersedes a resume-from (mutually
            // exclusive); a cancel keeps both as they were.
            resume_from: if name.is_some() { None } else { existing_resume_from },
            seed_from: name.or(existing_seed_from),
            active_field: 1,
        },
    }
}

/// Engine constraint the catalog enforces when opened in picker mode.
/// Both forms filter to the selected engine (no filter for bash — that
/// path doesn't reach the picker).
fn picker_target_engine(t: &PickerTarget) -> Option<Engine> {
    match t {
        PickerTarget::NewSession { engine, .. } => Some(match engine {
            LaunchEngine::Claude => Engine::ClaudeCode,
            LaunchEngine::Codex => Engine::Codex,
            LaunchEngine::Antigravity => return None,
        }),
        PickerTarget::NewTerminalSession { session_type, .. } => {
            match session_type.as_str() {
                "claude" => Some(Engine::ClaudeCode),
                "codex" => Some(Engine::Codex),
                _ => None,
            }
        }
    }
}

/// Cheap pre-flight check that the named snapshot loads cleanly. Used
/// by `create_local_session` to fail-fast BEFORE creating a git worktree
/// — otherwise a seeded A-n with a bad snapshot name would leave an
/// orphan worktree + branch on disk and block retries on the same label.
///
/// The later `clone_snapshot_for_spawn` re-loads the snapshot to do the
/// actual materialization; this just rejects names that would never
/// succeed. Free function so tests can drive it against an isolated
/// HOME without standing up an `App`.
pub(super) fn validate_seed_loadable(name: &str) -> std::result::Result<(), String> {
    agent_memory::load(name).map(|_| ()).map_err(|e| format!("Snapshot load failed: {e}"))
}

/// Resolve a stable `workspace_id` to its current position in
/// `App.workspaces`. Returns `None` if the workspace has been removed
/// since the id was captured (e.g. user deleted it, or reconcile_tasks
/// dropped a cloud workspace). Free function so it's unit-testable
/// against a hand-rolled `&[Workspace]`.
pub(super) fn resolve_workspace_by_id(workspaces: &[Workspace], workspace_id: &str) -> Option<usize> {
    workspaces.iter().position(|w| w.id == workspace_id)
}

/// Snapshot-catalog sub-mode. Tracks what the user is currently doing
/// inside the catalog modal — all sub-modes share the same list of
/// snapshots and selection cursor.
#[derive(Debug, Clone)]
pub enum CatalogMode {
    /// Default list view. j/k navigate, Enter→Detail, r→Rename, d→ConfirmDelete.
    Browse,
    /// Read-only manifest + transcript head/tail preview. Esc/Enter→Browse.
    /// `head` and `tail` are loaded once on transition and cached so
    /// rendering doesn't hit disk every frame.
    Detail {
        head: Vec<String>,
        tail: Vec<String>,
    },
    /// In-line rename of the selected snapshot. Enter commits via
    /// `agent_memory::rename`; Esc returns to Browse without changes.
    Rename {
        text: String,
        error: Option<String>,
    },
    /// "Delete snapshot `<name>`? (y/n)" confirm prompt. y/Enter commits
    /// via `agent_memory::delete`; n/Esc returns to Browse.
    ConfirmDelete,
}

pub(crate) struct SnapshotCatalogMut<'a> {
    pub store: &'a agent_memory::SnapshotStore,
    pub snapshots: &'a mut Vec<agent_memory::Snapshot>,
    pub selected: &'a mut usize,
    pub mode: &'a mut CatalogMode,
    pub picker_target: Option<&'a PickerTarget>,
    pub status_msg: &'a mut Option<String>,
}

impl SnapshotCatalogMut<'_> {
    fn is_picker(&self) -> bool {
        self.picker_target.is_some()
    }
}

pub(crate) struct WorkflowLaunchConfirmMut<'a> {
    pub ws_id: &'a str,
    pub workflow_name: &'a str,
    pub slots: &'a mut Vec<WorkflowSlotChoice>,
    pub active_slot: &'a mut usize,
    pub goal: &'a mut String,
    /// migrate-tui-local Issue I: launching task scope captured
    /// at `open_workflow_launch` time. Forwarded into the
    /// `LaunchWorkflow` submit action so `App::launch_workflow`
    /// can thread it through to the daemon.
    pub cursor_task_id: Option<&'a str>,
}

pub(crate) struct WorkflowPickerMut<'a> {
    pub ws_id: &'a str,
    pub focused_si: Option<usize>,
    pub names: &'a [String],
    pub selected: &'a mut usize,
    /// migrate-tui-local Issue I: launching task scope. See
    /// `WorkflowLaunchConfirmMut::cursor_task_id`.
    pub cursor_task_id: Option<&'a str>,
}

pub(crate) fn handle_new_session(
    state: NewSessionMut<'_>,
    ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    const FIELD_COUNT: u8 = 9; // repo, label, branch, idle, seed-from, host, engine, reports-to, model
    use crate::task_picker::{PickerKey, ReportsTo, TaskPicker};
    if let Some(picker) = state.picker.as_mut() {
        match picker.key(*key) {
            PickerKey::Open => {}
            PickerKey::Cancelled => *state.picker = None,
            PickerKey::Picked(choice) => {
                *state.reports_to = ReportsTo::Task(choice);
                *state.picker = None;
            }
        }
        return InputOutcome::Consumed;
    }
    if *state.active_field == 8 && state.model.key(*key) {
        return InputOutcome::Consumed;
    }
    if *state.active_field == 7 {
        let plain = !key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => {
                *state.picker =
                    Some(TaskPicker::new(" Reports to ", state.report_tasks.to_vec(), String::new()));
                return InputOutcome::Consumed;
            }
            KeyCode::Char(c) if plain => {
                *state.picker =
                    Some(TaskPicker::new(" Reports to ", state.report_tasks.to_vec(), c.to_string()));
                return InputOutcome::Consumed;
            }
            KeyCode::Backspace | KeyCode::Delete => {
                *state.reports_to = ReportsTo::Standalone;
                return InputOutcome::Consumed;
            }
            KeyCode::Esc if *state.reports_to != ReportsTo::Standalone => {
                *state.reports_to = ReportsTo::Standalone;
                return InputOutcome::Consumed;
            }
            _ => {}
        }
    }
    match key.code {
        KeyCode::Esc => {
            // Esc on the seed-from field with a value clears the
            // selection instead of cancelling the whole form — matches
            // the design: "Esc clears the selection back to [none]".
            if *state.active_field == 4 && state.seed_from.is_some() {
                *state.seed_from = None;
                InputOutcome::Consumed
            } else {
                InputOutcome::Cancel
            }
        }
        KeyCode::Tab => {
            *state.active_field = (*state.active_field + 1) % FIELD_COUNT;
            InputOutcome::Consumed
        }
        KeyCode::BackTab => {
            *state.active_field = if *state.active_field == 0 {
                FIELD_COUNT - 1
            } else {
                *state.active_field - 1
            };
            InputOutcome::Consumed
        }
        KeyCode::Left | KeyCode::Right if *state.active_field == 0 => {
            if let Some(cur) = ctx.repo_urls.iter().position(|u| u == state.repo_url) {
                let n = ctx.repo_urls.len();
                let next = if matches!(key.code, KeyCode::Right) {
                    (cur + 1) % n
                } else {
                    (cur + n - 1) % n
                };
                *state.repo_url = ctx.repo_urls[next].clone();
            }
            InputOutcome::Consumed
        }
        KeyCode::Left | KeyCode::Right if *state.active_field == 5 => {
            // Host picker: cycle through the configured hosts (local +
            // any hosts.toml entries). Mirrors the repo picker at field 0.
            // Empty list (no ctx) or an unknown current host falls back to
            // index 0 so a cycle still lands somewhere sensible.
            if !ctx.host_ids.is_empty() {
                let cur = ctx
                    .host_ids
                    .iter()
                    .position(|h| h == state.host_id)
                    .unwrap_or(0);
                let n = ctx.host_ids.len();
                let next = if matches!(key.code, KeyCode::Right) {
                    (cur + 1) % n
                } else {
                    (cur + n - 1) % n
                };
                *state.host_id = ctx.host_ids[next].clone();
                *state.seed_from = None;
            }
            InputOutcome::Consumed
        }
        KeyCode::Left | KeyCode::Right if *state.active_field == 6 => {
            *state.engine = state.engine.cycle(key.code == KeyCode::Right, ctx.antigravity);
            // A snapshot is specific to its engine, as in the A-s form.
            *state.seed_from = None;
            state.model.retarget(state.engine.as_session_type());
            InputOutcome::Consumed
        }
        KeyCode::Enter if *state.engine == LaunchEngine::Antigravity && !ctx.antigravity => {
            InputOutcome::Status("Antigravity is unavailable on this host. Change host or engine.".into())
        }
        KeyCode::Enter if *state.active_field == 4 && *state.engine == LaunchEngine::Antigravity => {
            InputOutcome::Status("Antigravity does not support snapshot seeds.".into())
        }
        KeyCode::Enter if *state.active_field == 4 => {
            // Open the snapshot catalog in picker mode. The dispatcher
            // stashes the form state on the submit action so it can
            // re-open this exact form after the user picks (or cancels).
            // existing_seed_from is captured so picker-cancel doesn't
            // wipe a previously-picked snapshot.
            InputOutcome::Submit(SubmitAction::OpenSnapshotPickerForNewSession {
                engine: *state.engine,
                label_text: state.label_text.clone(),
                branch_text: state.branch_text.clone(),
                idle_timeout_text: state.idle_timeout_text.clone(),
                repo_url: state.repo_url.clone(),
                existing_seed_from: state.seed_from.clone(),
                host_id: state.host_id.clone(),
            })
        }
        KeyCode::Enter => {
            let model = match state.model.value() {
                Ok(m) => m,
                Err(e) => return InputOutcome::Status(e),
            };
            let effort = state.model.effort_value();
            if !state.label_text.trim().is_empty() {
                // Branch field semantics:
                //   "."   → in-place: run in the main repo, no worktree/branch.
                //   ""    → new worktree, branch `cm/<slug>` from HEAD.
                //   other → new worktree from that base branch.
                let trimmed = state.branch_text.trim();
                let in_place = trimmed == ".";
                let branch = if trimmed.is_empty() || in_place {
                    None
                } else {
                    Some(state.branch_text.clone())
                };
                let timeout = state
                    .idle_timeout_text
                    .parse::<u16>()
                    .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS);
                if let ReportsTo::Task(parent) = state.reports_to.clone() {
                    // The reporting workspace launches as a planning task
                    // (task row first, then a task-bound spawn), which has no
                    // snapshot seeding.
                    if state.seed_from.is_some() {
                        return InputOutcome::Status(
                            "Seed from and Reports to can't be combined; clear one (Esc on the field)"
                                .into(),
                        );
                    }
                    return InputOutcome::Submit(SubmitAction::CreateReportingWorkspace {
                        engine: *state.engine,
                        repo_url: state.repo_url.clone(),
                        label: state.label_text.clone(),
                        branch,
                        in_place,
                        host_id: state.host_id.clone(),
                        parent,
                        model, effort,
                    });
                }
                InputOutcome::Submit(SubmitAction::CreateLocalSession {
                    engine: *state.engine,
                    repo_url: state.repo_url.clone(),
                    label: state.label_text.clone(),
                    branch,
                    idle_timeout_secs: timeout,
                    seed_from: state.seed_from.clone(),
                    in_place,
                    host_id: state.host_id.clone(),
                    model, effort,
                })
            } else {
                // Empty Name field: pre-fix this was a silent no-op (Enter did
                // "nothing"). Surface why instead.
                InputOutcome::Status(
                    "Name is required — type a session name (Tab to the Name field), then Enter".into(),
                )
            }
        }
        KeyCode::Backspace => {
            match *state.active_field {
                1 => {
                    state.label_text.pop();
                }
                2 => {
                    state.branch_text.pop();
                }
                3 => {
                    state.idle_timeout_text.pop();
                }
                _ => {}
            }
            InputOutcome::Consumed
        }
        KeyCode::Char(c) => {
            match *state.active_field {
                1 => state.label_text.push(c),
                2 => state.branch_text.push(c),
                3 => {
                    if c.is_ascii_digit() {
                        state.idle_timeout_text.push(c);
                    }
                }
                _ => {}
            }
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

pub(super) fn session_types(antigravity: bool) -> &'static [&'static str] {
    if antigravity { &["claude", "codex", "antigravity", "bash"] }
    else { &["claude", "codex", "bash"] }
}

pub(crate) fn handle_new_terminal_session(
    state: NewTerminalSessionMut<'_>,
    ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    if state.session_type == "antigravity" && !ctx.antigravity && key.code == KeyCode::Enter {
        return InputOutcome::Status("Antigravity is unavailable on this host. Change host or engine.".into());
    }
    let step = match key.code {
        KeyCode::Char('u') if key.modifiers == KeyModifiers::ALT => Some((false, false)),
        KeyCode::Char('d') if key.modifiers == KeyModifiers::ALT => Some((true, false)),
        KeyCode::Char('j') | KeyCode::Down => Some((true, true)),
        KeyCode::Char('k') | KeyCode::Up => Some((false, true)),
        _ => None,
    };
    if let Some((down, wrap)) = step.filter(|_| *state.active_field == 0) {
        let types = session_types(ctx.antigravity);
        let n = types.len();
        let current = types.iter().position(|t| *t == state.session_type.as_str()).unwrap_or(n);
        let next = match (down, wrap) {
            (true, true) => (current + 1).min(n) % n,
            (false, true) => (current + n - 1) % n,
            (true, false) => (current + 1).min(n - 1),
            (false, false) => current.saturating_sub(1),
        };
        if next != current {
            *state.session_type = types[next].to_owned();
            *state.seed_from = None;
            *state.resume_from = None;
            state.model.retarget(state.session_type);
        }
        return InputOutcome::Consumed;
    }
    // Four fields: 0 = session type, 1 = seed-from, 2 = resume-from,
    // 3 = model. Tab/BackTab cycle between them; j/k cycle the session
    // type when field 0 is active (within-field). j/k on the picker
    // fields are no-ops (would conflict with the picker selection later).
    if *state.active_field == 3 && state.resume_from.is_none() && state.model.key(*key) {
        return InputOutcome::Consumed;
    }
    match (key.code, *state.active_field) {
        (KeyCode::Esc, 1) if state.seed_from.is_some() => {
            *state.seed_from = None;
            InputOutcome::Consumed
        }
        (KeyCode::Esc, 2) if state.resume_from.is_some() => {
            *state.resume_from = None;
            InputOutcome::Consumed
        }
        (KeyCode::Esc, _) => InputOutcome::Cancel,
        (KeyCode::Tab, _) => {
            *state.active_field = (*state.active_field + 1) % 4;
            InputOutcome::Consumed
        }
        (KeyCode::BackTab, _) => {
            *state.active_field = (*state.active_field + 3) % 4;
            InputOutcome::Consumed
        }
        (KeyCode::Enter, 1) => {
            // Bash doesn't have transcripts and so isn't pickable; bounce
            // the user back to field 0 with a no-op rather than opening
            // an empty picker.
            if matches!(state.session_type.as_str(), "bash" | "antigravity") {
                return InputOutcome::Consumed;
            }
            InputOutcome::Submit(
                SubmitAction::OpenSnapshotPickerForNewTerminalSession {
                    workspace_id: state.workspace_id.to_string(),
                    session_type: state.session_type.clone(),
                    task_id: state.task_id.clone(),
                    existing_seed_from: state.seed_from.clone(),
                    existing_resume_from: state.resume_from.clone(),
                },
            )
        }
        (KeyCode::Enter, 2) => {
            if state.session_type == "bash" {
                return InputOutcome::Consumed;
            }
            InputOutcome::Submit(
                SubmitAction::OpenTranscriptPickerForNewTerminalSession {
                    workspace_id: state.workspace_id.to_string(),
                    session_type: state.session_type.clone(),
                    task_id: state.task_id.clone(),
                    existing_seed_from: state.seed_from.clone(),
                    existing_resume_from: state.resume_from.clone(),
                },
            )
        }
        (KeyCode::Enter, _) => {
            let resuming = state.resume_from.is_some();
            let model = match if resuming { state.model.resume_value() } else { state.model.value() } {
                Ok(m) => m,
                Err(e) => return InputOutcome::Status(e),
            };
            let effort = if resuming { state.model.resume_effort_value() } else { state.model.effort_value() };
            InputOutcome::Submit(SubmitAction::SpawnSessionOnWorkspace {
                workspace_id: state.workspace_id.to_string(),
                session_type: state.session_type.clone(),
                task_id: state.task_id.clone(),
                seed_from: state.seed_from.clone(),
                resume_from: state.resume_from.clone(),
                model, effort,
            })
        }
        _ => InputOutcome::Consumed,
    }
}

pub(crate) fn handle_session_settings(
    state: SessionSettingsMut<'_>,
    _ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    match key.code {
        KeyCode::Esc => InputOutcome::Cancel,
        KeyCode::Tab => {
            *state.active_field = (*state.active_field + 1) % 8;
            if state.is_shell && matches!(*state.active_field, 5 | 7) {
                *state.active_field = (*state.active_field + 1) % 8;
            }
            InputOutcome::Consumed
        }
        KeyCode::BackTab => {
            *state.active_field = (*state.active_field + 7) % 8;
            if state.is_shell && matches!(*state.active_field, 5 | 7) {
                *state.active_field = (*state.active_field + 7) % 8;
            }
            InputOutcome::Consumed
        }
        // proper-resume: the Transcript field opens the picker; the
        // pick applies the bind itself (the form's other edits are
        // saved on the form's own Enter — save first if you changed
        // them).
        KeyCode::Enter if state.is_shell && *state.active_field == 7 => {
            InputOutcome::Status("Shells have no agent transcript".into())
        }
        KeyCode::Char(' ') if state.is_shell && *state.active_field == 5 => {
            InputOutcome::Status("Agent permissions do not apply to a shell".into())
        }
        KeyCode::Enter if *state.active_field == 7 => {
            InputOutcome::Submit(SubmitAction::OpenTranscriptPickerForSession {
                ws_index: state.ws_index,
                session_index: state.session_index,
            })
        }
        KeyCode::Char(' ') if *state.active_field == 3 => {
            *state.hidden = !*state.hidden;
            InputOutcome::Consumed
        }
        KeyCode::Char(' ') if *state.active_field == 4 => {
            *state.notify_on_idle = !*state.notify_on_idle;
            InputOutcome::Consumed
        }
        KeyCode::Char(' ') if *state.active_field == 5 => {
            *state.global_perms = !*state.global_perms;
            InputOutcome::Consumed
        }
        KeyCode::Enter => {
            let new_timeout = state
                .idle_timeout
                .parse::<u16>()
                .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS);
            let new_burst = state
                .burst_threshold
                .parse::<u16>()
                .unwrap_or(WAKEUP_BURST_THRESHOLD as u16)
                .max(1);
            InputOutcome::Submit(SubmitAction::SaveSessionSettings {
                ws_index: state.ws_index,
                session_index: state.session_index,
                name: state.name.clone(),
                idle_timeout: new_timeout,
                burst_threshold: new_burst,
                hidden: *state.hidden,
                notify_on_idle: *state.notify_on_idle,
                global_perms: *state.global_perms,
                color: state.color.clone(),
                member_section: None,
            })
        }
        KeyCode::Backspace => {
            match *state.active_field {
                0 => {
                    state.name.pop();
                }
                1 => {
                    state.idle_timeout.pop();
                }
                2 => {
                    state.burst_threshold.pop();
                }
                _ => {}
            }
            InputOutcome::Consumed
        }
        KeyCode::Char(c) => {
            match *state.active_field {
                0 => state.name.push(c),
                1 => {
                    if c.is_ascii_digit() {
                        state.idle_timeout.push(c);
                    }
                }
                2 => {
                    if c.is_ascii_digit() {
                        state.burst_threshold.push(c);
                    }
                }
                _ => {}
            }
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

pub(crate) fn handle_workspace_settings(
    state: WorkspaceSettingsMut<'_>,
    ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    // Fields 4-7 (task name, lead, default models) exist only when the
    // workspace has a task.
    let fields: &[u8] = if state.tasks.is_empty() { &[0, 1, 2, 3, 8] } else { &[0, 1, 2, 3, 4, 5, 6, 7, 8] };
    let at = (*state.task_at).min(state.tasks.len().saturating_sub(1));
    if matches!(*state.active_field, 6 | 7) {
        if let Some(task) = state.tasks.get_mut(at) {
            if task.models.key(*state.active_field as usize - 6, *key) {
                return InputOutcome::Consumed;
            }
        }
    }
    match key.code {
        KeyCode::Esc => InputOutcome::Cancel,
        KeyCode::Tab => {
            *state.active_field = fields[(fields.iter().position(|f| f == state.active_field).unwrap_or(0) + 1) % fields.len()];
            InputOutcome::Consumed
        }
        KeyCode::BackTab => {
            *state.active_field = fields[(fields.iter().position(|f| f == state.active_field).unwrap_or(0) + fields.len() - 1) % fields.len()];
            InputOutcome::Consumed
        }
        KeyCode::Char(' ') | KeyCode::Right if *state.active_field == 3 => {
            *state.section =
                cycle_section_choice(state.section.as_deref(), ctx.section_ids, true);
            InputOutcome::Consumed
        }
        KeyCode::Left if *state.active_field == 3 => {
            *state.section =
                cycle_section_choice(state.section.as_deref(), ctx.section_ids, false);
            InputOutcome::Consumed
        }
        KeyCode::Char(' ') if *state.active_field == 2 => {
            *state.pinned = !*state.pinned;
            InputOutcome::Consumed
        }
        // Several tasks share the checkout: ←/→ on the Task field picks
        // which one the task fields edit. Each keeps its own edits.
        KeyCode::Left | KeyCode::Right if *state.active_field == 4 && state.tasks.len() > 1 => {
            let n = state.tasks.len();
            *state.task_at = if key.code == KeyCode::Left { (at + n - 1) % n } else { (at + 1) % n };
            InputOutcome::Consumed
        }
        KeyCode::Char(' ') | KeyCode::Right | KeyCode::Left if *state.active_field == 5 => {
            // auto, then each pinnable session, wrapping.
            let Some(task) = state.tasks.get_mut(at) else {
                return InputOutcome::Consumed;
            };
            let n = task.lead_choices.len() + 1;
            let cur = task
                .lead
                .as_deref()
                .and_then(|uid| task.lead_choices.iter().position(|(u, _)| u == uid))
                .map_or(0, |i| i + 1);
            let next = if key.code == KeyCode::Left { (cur + n - 1) % n } else { (cur + 1) % n };
            task.lead = next.checked_sub(1).map(|i| task.lead_choices[i].0.clone());
            InputOutcome::Consumed
        }
        KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right if *state.active_field == 8 => {
            let n = state.anchor_choices.len() + 1;
            let at = state.anchor.as_deref().and_then(|key| state.anchor_choices.iter().position(|(k, _)| k == key)).map_or(0, |i| i + 1);
            let next = if key.code == KeyCode::Left { (at + n - 1) % n } else { (at + 1) % n };
            *state.anchor = next.checked_sub(1).map(|i| state.anchor_choices[i].0.clone());
            InputOutcome::Consumed
        }
        KeyCode::Enter => {
            let mut tasks = Vec::new();
            for task in state.tasks.iter() {
                let models = match task.models.changes() {
                    Ok(m) => m,
                    Err(e) => return InputOutcome::Status(e),
                };
                let efforts = task.models.effort_changes();
                let name = task.name.trim();
                let name = (!name.is_empty() && name != task.orig_name).then(|| name.to_string());
                let lead = (task.lead != task.lead_pinned).then(|| task.lead.clone());
                if name.is_some() || lead.is_some() || !models.is_empty() || !efforts.is_empty() {
                    tasks.push(TaskSettingsSave {
                        task_id: task.task_id.clone(),
                        name,
                        lead,
                        models,
                        efforts,
                    });
                }
            }
            InputOutcome::Submit(SubmitAction::SaveWorkspaceSettings {
                workspace_id: state.workspace_id.to_string(),
                name: state.name.trim().to_string(),
                color: state.color.clone(),
                pinned: *state.pinned,
                section: state.section.clone(),
                anchor: state.anchor.clone(),
                tasks,
            })
        }
        KeyCode::Backspace if *state.active_field == 0 => {
            state.name.pop();
            InputOutcome::Consumed
        }
        KeyCode::Char(c) if *state.active_field == 0 => {
            state.name.push(c);
            InputOutcome::Consumed
        }
        KeyCode::Backspace if *state.active_field == 4 => {
            if let Some(task) = state.tasks.get_mut(at) {
                task.name.pop();
            }
            InputOutcome::Consumed
        }
        KeyCode::Char(c) if *state.active_field == 4 => {
            if let Some(task) = state.tasks.get_mut(at) {
                task.name.push(c);
            }
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

pub(crate) fn handle_snapshot_catalog(
    state: SnapshotCatalogMut<'_>,
    _ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };

    // Alt+z anywhere closes the catalog (matches the open binding so it
    // toggles). Esc behaves contextually inside each sub-mode below.
    if key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Char('z') {
        return InputOutcome::Cancel;
    }

    // Clear any transient status message ("Delete failed: …" etc.) on the
    // next keystroke so it doesn't linger across unrelated interactions.
    // Sub-handlers can re-set it for the current event if needed.
    *state.status_msg = None;

    match state.mode.clone() {
        CatalogMode::Browse => handle_catalog_browse(state, key),
        CatalogMode::Detail { .. } => handle_catalog_detail(state, key),
        CatalogMode::Rename { text, error } => {
            handle_catalog_rename(state, key, text, error)
        }
        CatalogMode::ConfirmDelete => handle_catalog_delete(state, key),
    }
}

fn handle_catalog_browse(
    state: SnapshotCatalogMut<'_>,
    key: &crossterm::event::KeyEvent,
) -> InputOutcome {
    match key.code {
        KeyCode::Esc => InputOutcome::Cancel,
        KeyCode::Down | KeyCode::Char('j') => {
            if !state.snapshots.is_empty() {
                *state.selected = (*state.selected + 1) % state.snapshots.len();
            }
            InputOutcome::Consumed
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if !state.snapshots.is_empty() {
                *state.selected = if *state.selected == 0 {
                    state.snapshots.len() - 1
                } else {
                    *state.selected - 1
                };
            }
            InputOutcome::Consumed
        }
        KeyCode::Enter => {
            let Some(snap) = state.snapshots.get(*state.selected) else {
                return InputOutcome::Consumed;
            };
            if state.is_picker() {
                return InputOutcome::Submit(SubmitAction::SnapshotPicked {
                    name: snap.name.clone(),
                });
            }
            let preview = match state.store {
                agent_memory::SnapshotStore::Local => Ok(cm_daemon::agent_memory::read_transcript_head_tail(&snap.dir, 5)),
                _ => state.store.preview(&snap.name),
            };
            let (head, tail) = match preview {
                Ok(preview) => preview,
                Err(e) => { *state.status_msg = Some(format!("Preview failed: {e}")); return InputOutcome::Consumed; }
            };
            *state.mode = CatalogMode::Detail { head, tail };
            InputOutcome::Consumed
        }
        KeyCode::Char('r') if !state.is_picker() => {
            let Some(snap) = state.snapshots.get(*state.selected) else {
                return InputOutcome::Consumed;
            };
            *state.mode = CatalogMode::Rename {
                text: snap.name.clone(),
                error: None,
            };
            InputOutcome::Consumed
        }
        KeyCode::Char('d') if !state.is_picker() => {
            if state.snapshots.get(*state.selected).is_some() {
                *state.mode = CatalogMode::ConfirmDelete;
            }
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

fn handle_catalog_detail(
    state: SnapshotCatalogMut<'_>,
    key: &crossterm::event::KeyEvent,
) -> InputOutcome {
    match key.code {
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
            *state.mode = CatalogMode::Browse;
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

fn handle_catalog_rename(
    state: SnapshotCatalogMut<'_>,
    key: &crossterm::event::KeyEvent,
    mut text: String,
    error: Option<String>,
) -> InputOutcome {
    match key.code {
        KeyCode::Esc => {
            *state.mode = CatalogMode::Browse;
            InputOutcome::Consumed
        }
        KeyCode::Enter => {
            let Some(snap) = state.snapshots.get(*state.selected) else {
                *state.mode = CatalogMode::Browse;
                return InputOutcome::Consumed;
            };
            let old = snap.name.clone();
            let new = text.trim().to_string();
            if new == old {
                *state.mode = CatalogMode::Browse;
                return InputOutcome::Consumed;
            }
            match state.store.rename(&old, &new) {
                Ok(()) => match state.store.list() {
                    Ok(fresh) => {
                        // Move selection to the renamed entry so the
                        // cursor doesn't appear to jump arbitrarily.
                        let new_idx = fresh
                            .iter()
                            .position(|s| s.name == new)
                            .unwrap_or(0);
                        *state.snapshots = fresh;
                        *state.selected = new_idx;
                        *state.mode = CatalogMode::Browse;
                        InputOutcome::Consumed
                    }
                    Err(e) => {
                        *state.mode = CatalogMode::Rename {
                            text: new,
                            error: Some(format!("rename succeeded but reload failed: {e}")),
                        };
                        InputOutcome::Consumed
                    }
                },
                Err(e) => {
                    *state.mode = CatalogMode::Rename {
                        text: new,
                        error: Some(e.to_string()),
                    };
                    InputOutcome::Consumed
                }
            }
        }
        KeyCode::Backspace => {
            text.pop();
            *state.mode = CatalogMode::Rename { text, error: None };
            InputOutcome::Consumed
        }
        KeyCode::Char(c) => {
            // Drop the prior error so the user sees their typing land
            // before any new validation runs at submit.
            let _ = error;
            text.push(c);
            *state.mode = CatalogMode::Rename { text, error: None };
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

fn handle_catalog_delete(
    state: SnapshotCatalogMut<'_>,
    key: &crossterm::event::KeyEvent,
) -> InputOutcome {
    match key.code {
        KeyCode::Char('y') | KeyCode::Enter => {
            let Some(snap) = state.snapshots.get(*state.selected) else {
                *state.mode = CatalogMode::Browse;
                return InputOutcome::Consumed;
            };
            let name = snap.name.clone();
            match state.store.delete(&name) {
                Err(e) => {
                    // Keep list + selection as-is and surface the error.
                    // The previous code discarded the result and then
                    // potentially blanked the list via list().unwrap_or_default(),
                    // which silently dropped state on failures like a
                    // permission-denied rmdir.
                    *state.status_msg = Some(format!("Delete failed: {e}"));
                    *state.mode = CatalogMode::Browse;
                }
                Ok(()) => match state.store.list() {
                    Ok(fresh) => {
                        let len = fresh.len();
                        *state.snapshots = fresh;
                        *state.selected = if len == 0 {
                            0
                        } else {
                            (*state.selected).min(len - 1)
                        };
                        *state.mode = CatalogMode::Browse;
                    }
                    Err(e) => {
                        // Disk delete succeeded but we can't refresh the
                        // list. Keep the in-memory list intact (slightly
                        // stale) — better than blanking it. The user can
                        // close + reopen the catalog to retry the list.
                        *state.status_msg = Some(format!(
                            "Deleted, but reload failed: {e}"
                        ));
                        *state.mode = CatalogMode::Browse;
                    }
                },
            }
            InputOutcome::Consumed
        }
        KeyCode::Char('n') | KeyCode::Esc => {
            *state.mode = CatalogMode::Browse;
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

/// Read up to `n` lines from the start and the end of `transcript.jsonl`
/// inside a snapshot dir. Cached in `CatalogMode::Detail` so the read
/// happens once per transition, not every frame.
///
/// Memory is O(n) regardless of file size: head is a `Vec<String>` capped at
/// `n`, tail is a `VecDeque<String>` ring buffer of capacity `n` that the
/// rest of the iterator drains into. Earlier implementation slurped the
/// whole transcript into memory just to take 5 lines from each end —
/// for multi-MB transcripts that stalled the UI on Detail open.
#[cfg(test)]
use cm_daemon::agent_memory::read_transcript_head_tail;

/// Build the body lines of the catalog Rename overlay. Pure function so
/// unit tests can drive it without spinning up a Terminal/TestBackend.
/// Both `text` and `error` (validation messages can quote control bytes)
/// are sanitized before being placed into spans.
pub(super) fn rename_overlay_lines(text: &str, error: Option<&str>) -> Vec<Line<'static>> {
    let dim = Style::default().fg(theme::DIM);
    let white = Style::default().fg(theme::TEXT);
    let red = Style::default().fg(theme::ERROR);

    let mut lines = vec![
        Line::from(""),
        Line::from(vec![
            Span::styled("New name: ", dim),
            // Defensive: paste into the buffer could carry control
            // bytes — sanitize on render so the rename modal can't be
            // weaponized via clipboard injection.
            Span::styled(sanitize_for_display(text), white),
            Span::styled("\u{2588}", white),
        ]),
        Line::from(""),
    ];
    if let Some(msg) = error {
        // Validation errors (`validate_name`) quote the offending
        // character — including potentially an ESC. Sanitize on render
        // so the error message can't drive the terminal.
        lines.push(Line::from(Span::styled(sanitize_for_display(msg), red)));
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled(
        "Enter rename \u{00b7} Esc cancel",
        dim,
    )));
    lines
}

/// Compute the visible row range for a scrollable list given the current
/// selection. Keeps `selected` on-screen by centering it within the window
/// when possible and clamping to the top/bottom edges otherwise. Returns
/// `(start, end)` such that `start <= selected < end` and `end - start <=
/// visible` and `end <= total`. Both bounds are 0 when there's nothing to
/// show.
pub(super) fn visible_range(selected: usize, total: usize, visible: usize) -> (usize, usize) {
    if total == 0 || visible == 0 {
        return (0, 0);
    }
    let visible = visible.min(total);
    let half = visible / 2;
    // Center the selection, clamping at the top.
    let mut start = selected.saturating_sub(half);
    // Pull start in so end never overshoots `total`.
    if start + visible > total {
        start = total - visible;
    }
    let end = start + visible;
    (start, end)
}

/// Strip bytes that would let an untrusted string drive the user's terminal
/// — ESC (0x1B), DEL (0x7F), and other C0 control characters except `\t`.
/// Snapshot manifests and transcript lines are user-authored or
/// agent-authored content; if one contains a stray `\x1b[2J` it would clear
/// the screen the moment the catalog opens. Apply this to every string
/// that came from a snapshot before handing it to ratatui.
///
/// `\n` is also stripped here because the catalog/detail renderers handle
/// line breaks themselves via separate `Line`s — letting a raw newline
/// through would visually merge a field with the following one.
pub(super) fn sanitize_for_display(s: &str) -> String {
    s.chars()
        .filter(|c| {
            if *c == '\t' {
                return true;
            }
            !c.is_control()
        })
        .collect()
}

/// Truncate `s` to at most `max` characters (counting chars, not bytes).
/// Used for one-line previews of transcript text in the detail pane.
pub(super) fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('\u{2026}');
        out
    }
}

/// Format a unix-seconds timestamp relative to `now_secs` as "just now",
/// "5m ago", "2h ago", "3d ago", etc. Saturates at "1y+ ago" so very old
/// timestamps don't render an awkwardly large number.
pub(super) fn format_relative_time(then_secs: u64, now_secs: u64) -> String {
    let delta = now_secs.saturating_sub(then_secs);
    if delta < 60 {
        return "just now".to_string();
    }
    let minutes = delta / 60;
    if minutes < 60 {
        return format!("{minutes}m ago");
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    if days < 365 {
        return format!("{days}d ago");
    }
    "1y+ ago".to_string()
}

pub(crate) fn handle_save_snapshot(
    state: SaveSnapshotMut<'_>,
    _ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    match key.code {
        KeyCode::Esc => InputOutcome::Cancel,
        KeyCode::Tab | KeyCode::BackTab => {
            *state.active_field = (*state.active_field + 1) % 2;
            *state.error = None;
            InputOutcome::Consumed
        }
        KeyCode::Enter => InputOutcome::Submit(SubmitAction::SaveSnapshot {
            workspace_id: state.workspace_id.to_string(),
            session_uid: state.session_uid.to_string(),
            name: state.name_text.trim().to_string(),
            description: state.description_text.trim().to_string(),
        }),
        KeyCode::Backspace => {
            let buf = if *state.active_field == 0 {
                &mut *state.name_text
            } else {
                &mut *state.description_text
            };
            buf.pop();
            *state.error = None;
            InputOutcome::Consumed
        }
        KeyCode::Char(c) => {
            let buf = if *state.active_field == 0 {
                &mut *state.name_text
            } else {
                &mut *state.description_text
            };
            buf.push(c);
            *state.error = None;
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

/// Create / edit a sidebar section: name (field 0) + color (field 1).
/// Enter with an empty name on CREATE is refused with a status hint; on
/// edit an empty name keeps the old one (matches the other settings forms).
pub(crate) fn handle_section_settings(
    state: SectionSettingsMut<'_>,
    _ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    match key.code {
        KeyCode::Esc => InputOutcome::Cancel,
        KeyCode::Tab | KeyCode::BackTab => {
            *state.active_field = (*state.active_field + 1) % 2;
            InputOutcome::Consumed
        }
        KeyCode::Enter => {
            let name = state.name.trim().to_string();
            if state.section_id.is_none() && name.is_empty() {
                return InputOutcome::Status("Section name is required".into());
            }
            InputOutcome::Submit(SubmitAction::SaveSection {
                section_id: state.section_id.map(str::to_string),
                name,
                color: state.color.clone(),
            })
        }
        KeyCode::Backspace if *state.active_field == 0 => {
            state.name.pop();
            InputOutcome::Consumed
        }
        KeyCode::Char(c) if *state.active_field == 0 => {
            state.name.push(c);
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

pub(crate) fn handle_workflow_launch_confirm(
    state: WorkflowLaunchConfirmMut<'_>,
    _ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    // `active_slot == slots.len()` means the goal text field is focused;
    // typing goes there instead of cycling slots.
    let goal_focused = *state.active_slot == state.slots.len();
    let positions = state.slots.len() + 1;
    match key.code {
        KeyCode::Esc => InputOutcome::Cancel,
        KeyCode::Enter => {
            let goal_owned = state.goal.trim().to_string();
            let goal_opt = if goal_owned.is_empty() {
                None
            } else {
                Some(goal_owned)
            };
            InputOutcome::Submit(SubmitAction::LaunchWorkflow {
                ws_id: state.ws_id.to_string(),
                workflow_name: state.workflow_name.to_string(),
                slots: state.slots.clone(),
                goal: goal_opt,
                cursor_task_id: state.cursor_task_id.map(str::to_string),
            })
        }
        KeyCode::Down | KeyCode::Tab => {
            *state.active_slot = (*state.active_slot + 1) % positions;
            InputOutcome::Consumed
        }
        KeyCode::Up | KeyCode::BackTab => {
            *state.active_slot = if *state.active_slot == 0 {
                positions - 1
            } else {
                *state.active_slot - 1
            };
            InputOutcome::Consumed
        }
        KeyCode::Right => {
            if !goal_focused {
                if let Some(slot) = state.slots.get_mut(*state.active_slot) {
                    slot.cycle(1);
                }
            }
            InputOutcome::Consumed
        }
        KeyCode::Left => {
            if !goal_focused {
                if let Some(slot) = state.slots.get_mut(*state.active_slot) {
                    slot.cycle(-1);
                }
            }
            InputOutcome::Consumed
        }
        KeyCode::Backspace => {
            if goal_focused {
                state.goal.pop();
            }
            InputOutcome::Consumed
        }
        KeyCode::Char(c) => {
            if goal_focused {
                state.goal.push(c);
            } else {
                // Slot navigation shorthands (only when the goal field
                // isn't focused, so characters in the goal don't get
                // consumed as commands).
                match c {
                    'j' => *state.active_slot = (*state.active_slot + 1) % positions,
                    'k' => {
                        *state.active_slot = if *state.active_slot == 0 {
                            positions - 1
                        } else {
                            *state.active_slot - 1
                        };
                    }
                    'l' | ' ' => {
                        if let Some(slot) = state.slots.get_mut(*state.active_slot) {
                            slot.cycle(1);
                        }
                    }
                    'h' => {
                        if let Some(slot) = state.slots.get_mut(*state.active_slot) {
                            slot.cycle(-1);
                        }
                    }
                    _ => {}
                }
            }
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

pub(crate) fn handle_workflow_picker(
    state: WorkflowPickerMut<'_>,
    _ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    match key.code {
        KeyCode::Esc => InputOutcome::Cancel,
        KeyCode::Enter => match state.names.get(*state.selected).cloned() {
            Some(wf_name) => {
                InputOutcome::Submit(SubmitAction::EnterWorkflowLaunchConfirm {
                    ws_id: state.ws_id.to_string(),
                    focused_si: state.focused_si,
                    workflow_name: wf_name,
                    cursor_task_id: state.cursor_task_id.map(str::to_string),
                })
            }
            None => InputOutcome::Submit(SubmitAction::None),
        },
        KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => {
            if !state.names.is_empty() {
                *state.selected = (*state.selected + 1) % state.names.len();
            }
            InputOutcome::Consumed
        }
        KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => {
            if !state.names.is_empty() {
                *state.selected = if *state.selected == 0 {
                    state.names.len() - 1
                } else {
                    *state.selected - 1
                };
            }
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

/// A-O past-workspace picker. Type-to-filter like the A-p palette: plain
/// chars (including j/k/q) edit the query, Backspace deletes, movement
/// rides Up/Down, Tab/BackTab and Ctrl-j/Ctrl-k. Esc clears a non-empty
/// query first and closes on an empty one. Enter reopens the selected row
/// of the CURRENT filtered view; with no matches it does nothing.
pub(crate) fn handle_past_workspace_picker(
    candidates: &[PastCandidate],
    query: &mut String,
    selected: &mut usize,
    _ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    let filtered = past_workspace_match_indices(query, candidates);
    let flen = filtered.len();
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let down = |selected: &mut usize| {
        if flen > 0 {
            *selected = (*selected + 1).min(flen) % flen;
        }
    };
    let up = |selected: &mut usize| {
        if flen > 0 {
            *selected = if *selected == 0 { flen - 1 } else { (*selected - 1).min(flen - 1) };
        }
    };
    match key.code {
        KeyCode::Esc => {
            if query.is_empty() {
                InputOutcome::Cancel
            } else {
                query.clear();
                *selected = 0;
                InputOutcome::Consumed
            }
        }
        KeyCode::Enter => match filtered.get(*selected).or(filtered.first()) {
            Some(&ci) => InputOutcome::Submit(SubmitAction::ReopenPastWorkspace {
                ws_id: candidates[ci].ws_id.clone(),
            }),
            None => InputOutcome::Consumed,
        },
        KeyCode::Down | KeyCode::Tab => {
            down(selected);
            InputOutcome::Consumed
        }
        KeyCode::Up | KeyCode::BackTab => {
            up(selected);
            InputOutcome::Consumed
        }
        // Ctrl-j / Ctrl-k mirror Down / Up; MUST precede the Char(c) arm.
        KeyCode::Char('j') if ctrl => {
            down(selected);
            InputOutcome::Consumed
        }
        KeyCode::Char('k') if ctrl => {
            up(selected);
            InputOutcome::Consumed
        }
        KeyCode::Backspace => {
            if query.pop().is_some() {
                *selected = 0;
            }
            InputOutcome::Consumed
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            query.push(c);
            *selected = 0;
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

/// proper-resume: the transcript picker. Same keys as the past-workspace
/// picker; Enter submits the selected row's id and the dispatch pairs it
/// with the picker's target.
pub(crate) fn handle_transcript_picker(
    candidates: &[TranscriptCandidate],
    selected: &mut usize,
    _ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => InputOutcome::Cancel,
        KeyCode::Enter => match candidates.get(*selected) {
            Some(c) => InputOutcome::Submit(SubmitAction::TranscriptPicked { id: c.id.clone() }),
            None => InputOutcome::Cancel,
        },
        KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => {
            if !candidates.is_empty() {
                *selected = (*selected + 1) % candidates.len();
            }
            InputOutcome::Consumed
        }
        KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => {
            if !candidates.is_empty() {
                *selected = if *selected == 0 {
                    candidates.len() - 1
                } else {
                    *selected - 1
                };
            }
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

/// A-p fuzzy-find palette. Plain typed chars edit the query (this is a
/// text filter — j/k must NOT move the selection), so selection movement
/// rides Up/Down, Tab/BackTab, and Ctrl-j/Ctrl-k. Enter submits the
/// selected row of the CURRENT filtered view; Esc / A-p close.
pub(crate) fn handle_session_palette(
    candidates: &[PaletteCandidate],
    query: &mut String,
    selected: &mut usize,
    _ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    // A-p toggles the palette closed (matches the open binding).
    if key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Char('p') {
        return InputOutcome::Cancel;
    }
    // Same filtered view the draw shows — selection indexes into it.
    let displays: Vec<&str> = candidates.iter().map(|c| c.display.as_str()).collect();
    let mut filtered = palette_match_indices(query, &displays);
    filtered.truncate(PALETTE_MAX_RESULTS);
    let flen = filtered.len();
    match key.code {
        KeyCode::Esc => InputOutcome::Cancel,
        KeyCode::Enter => match filtered.get(*selected).or(filtered.first()) {
            Some(&ci) => InputOutcome::Submit(SubmitAction::PaletteJump {
                target: candidates[ci].target.clone(),
            }),
            None => InputOutcome::Cancel,
        },
        KeyCode::Down | KeyCode::Tab => {
            if flen > 0 {
                *selected = (*selected + 1) % flen;
            }
            InputOutcome::Consumed
        }
        KeyCode::Up | KeyCode::BackTab => {
            if flen > 0 {
                *selected = if *selected == 0 { flen - 1 } else { *selected - 1 };
            }
            InputOutcome::Consumed
        }
        // Ctrl-j / Ctrl-k mirror Down / Up. These arms MUST precede the
        // generic Char(c) arm — plain j/k fall through to typing.
        KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if flen > 0 {
                *selected = (*selected + 1) % flen;
            }
            InputOutcome::Consumed
        }
        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if flen > 0 {
                *selected = if *selected == 0 { flen - 1 } else { *selected - 1 };
            }
            InputOutcome::Consumed
        }
        KeyCode::Backspace => {
            query.pop();
            *selected = 0;
            InputOutcome::Consumed
        }
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            query.push(c);
            *selected = 0;
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

/// A-/ sidebar filter. Unlike the jump palette, Enter keeps the filter active
/// so the operator can navigate a small result set; A-/ clears it from the
/// normal view.
pub(crate) fn handle_sidebar_search(query: &mut String, event: &CrosstermEvent) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    if key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Char('/') {
        return InputOutcome::Submit(SubmitAction::SetSidebarFilter { query: query.clone() });
    }
    match key.code {
        KeyCode::Esc => InputOutcome::Cancel,
        KeyCode::Enter => InputOutcome::Submit(SubmitAction::SetSidebarFilter { query: query.clone() }),
        KeyCode::Backspace => { query.pop(); InputOutcome::Consumed }
        KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) => {
            query.push(c);
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

/// A-i read-only peek: j/k, Up/Down, PgUp/PgDn scroll (no text input in
/// this modal); Esc, q, or A-i again close. `max_scroll` comes from the
/// modal state (written back by the draw) so scrolling clamps to the
/// wrapped content height.
pub(crate) fn handle_task_peek(
    scroll: &mut u16,
    max_scroll: u16,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    // A-i toggles the peek closed (matches the open binding).
    if key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Char('i') {
        return InputOutcome::Cancel;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q') => InputOutcome::Cancel,
        KeyCode::Down | KeyCode::Char('j') => {
            *scroll = scroll.saturating_add(1).min(max_scroll);
            InputOutcome::Consumed
        }
        KeyCode::Up | KeyCode::Char('k') => {
            *scroll = scroll.saturating_sub(1);
            InputOutcome::Consumed
        }
        KeyCode::PageDown => {
            *scroll = scroll.saturating_add(10).min(max_scroll);
            InputOutcome::Consumed
        }
        KeyCode::PageUp => {
            *scroll = scroll.saturating_sub(10);
            InputOutcome::Consumed
        }
        _ => InputOutcome::Consumed,
    }
}

pub(crate) fn handle_workflow_history(
    _ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    match key.code {
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => InputOutcome::Cancel,
        _ => InputOutcome::Consumed,
    }
}

pub(crate) fn handle_confirm(
    action: &ConfirmAction,
    _ctx: InputCtx<'_>,
    event: &CrosstermEvent,
) -> InputOutcome {
    let CrosstermEvent::Key(key) = event else {
        return InputOutcome::Consumed;
    };
    // A background host can contain active work. Enter alone is not an
    // authorization to stop it, even though older confirmation dialogs accept it.
    if matches!(action, ConfirmAction::BackgroundRecovery { .. } | ConfirmAction::ReconcileBackground { .. }) && key.code == KeyCode::Enter {
        return InputOutcome::Consumed;
    }
    match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
            let submit = match action.clone() {
                ConfirmAction::MarkDone => SubmitAction::MarkActiveDone,
                ConfirmAction::Delete => SubmitAction::DeleteActive,
                ConfirmAction::DeleteSection { section_id } => {
                    SubmitAction::DeleteSection { section_id }
                }
                ConfirmAction::StopWorkflow { run_id } => SubmitAction::StopWorkflow { run_id },
                ConfirmAction::RestoreTombstones { ws_id } => {
                    SubmitAction::RestoreTombstones { ws_id }
                }
                ConfirmAction::CloseAfterLastAgent { ws_id } => SubmitAction::CloseAfterLastAgent { ws_id },
                ConfirmAction::CloseBashOnlyWorkspaces { ws_ids } => SubmitAction::CloseBashOnlyWorkspaces { ws_ids },
                ConfirmAction::RotateTranscript { uid, host } => SubmitAction::RotateTranscript { uid, host },
                ConfirmAction::BackgroundRecovery { uid, host, identity, prompt } => SubmitAction::BackgroundRecovery { uid, host, identity, prompt },
                ConfirmAction::ReconcileBackground { uid, host, identity, prompt } => SubmitAction::ReconcileBackground { uid, host, identity, prompt },
            };
            InputOutcome::Submit(submit)
        }
        KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => InputOutcome::Cancel,
        _ => InputOutcome::Consumed,
    }
}

/// Max UTF-8 payload bytes accepted into an OSC 52 write by the A-' yank
/// path (~100KB of base64 after the 4/3 expansion). Terminal emulators cap
/// OSC payload sizes around this order of magnitude, and an unbounded
/// multi-hundred-KB yank would stall the synchronous stdout write.
const OSC52_MAX_TEXT_BYTES: usize = 75 * 1024;

/// Build the OSC 52 clipboard-set escape sequence (ST-terminated) for
/// `text`. Pure — the stdout write lives in [`copy_to_clipboard`].
fn osc52_sequence(text: &str) -> String {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    format!("\x1b]52;c;{}\x1b\\", encoded)
}

/// Truncate `text` to at most `max_bytes` UTF-8 bytes, backing off to the
/// nearest char boundary so the result is always valid UTF-8. Returns the
/// (possibly shortened) slice plus whether truncation happened.
fn truncate_utf8(text: &str, max_bytes: usize) -> (&str, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// Copy text to the system clipboard via the OSC 52 escape sequence.
/// Supported by most modern terminal emulators (kitty, wezterm, iTerm2, alacritty,
/// xterm, and tmux with `set -g set-clipboard on`).
fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    let seq = osc52_sequence(text);
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(seq.as_bytes());
    let _ = out.flush();
}

/// A-' yank core: read the session's transcript through the engine-specific
/// [`crate::agent::Agent::read_messages`] reader (the same normalized-message
/// path that powers MCP `read_session_output` and workflow templating's
/// `assistant[-1]`) and return the LAST assistant message's text. Errors are
/// user-facing status strings. A fresh session with no bound transcript
/// yields an empty message list, which lands in the "no assistant messages"
/// arm rather than an error.
fn last_assistant_message_text(
    ts: &TerminalSession,
    worktree_path: &Path,
) -> Result<String, String> {
    let agent = crate::agent::agent_for(&ts.session_type).ok_or_else(|| format!("{} transcript yank is not supported in slice 1", ts.session_type))?;
    let ctx = crate::agent::AgentCtx { ts, worktree_path };
    let (messages, _cursor) = agent
        .read_messages(ctx, None, usize::MAX)
        .map_err(|e| format!("Yank: transcript read failed: {}", e))?;
    messages
        .into_iter()
        .rev()
        .find(|m| m.role == crate::agent::Role::Assistant && !m.content.trim().is_empty())
        .map(|m| m.content)
        .ok_or_else(|| "Yank: no assistant messages in transcript yet".to_string())
}

impl App {
    pub fn is_input_mode(&self) -> bool {
        self.usage.open
            || self.global_settings.is_open()
            || self.availability.is_open()
            || self.board.visible
            || !matches!(self.input_mode, InputMode::Normal)
    }

    /// Body of `SubmitAction::SaveSnapshot`. Resolves the focused session's
    /// transcript path via the agent strategy, builds a `SaveSpec`, and
    /// either toasts on success or re-opens the modal with the error
    /// surfaced inline.
    fn handle_save_snapshot_submit(
        &mut self,
        workspace_id: String,
        session_uid: String,
        name: String,
        description: String,
    ) {
        // Reopen the modal carrying `name` / `description` so the user
        // doesn't lose what they typed. Called via the early-return closure
        // pattern below — used for any failure that's recoverable in-form
        // (validation, name conflict, missing transcript). Stable IDs are
        // re-stored so a subsequent reorder still resolves correctly.
        let reopen = |this: &mut Self, err: String| {
            this.input_mode = InputMode::SaveSnapshot {
                workspace_id: workspace_id.clone(),
                session_uid: session_uid.clone(),
                name_text: name.clone(),
                description_text: description.clone(),
                active_field: 0,
                error: Some(err),
            };
        };

        // Resolve stable IDs → current indices. Backend events can reorder
        // workspaces while the modal is open, so the IDs are the source of
        // truth, not the indices that were captured at open time.
        let Some((_wi, _si)) = resolve_session_by_ids(
            &self.workspaces,
            &workspace_id,
            &session_uid,
        ) else {
            self.set_status_msg(
                "Snapshot cancelled — the target session is no longer available",
            );
            return;
        };

        // Pull immutable refs anew now that we have current indices.
        let ws = &self.workspaces[_wi];
        let ts = &ws.sessions[_si];

        if ts.host_id != cm_daemon::host_id::HostId::local() {
            let result: agent_memory::Result<agent_memory::Snapshot> = self.snapshot_store_for_host(&ts.host_id).request(
                serde_json::json!({"action":"save", "session_uid":session_uid,
                    "transcript_id":ts.transcript_id, "name":name, "description":description}));
            match result {
                Ok(snap) => self.set_status_msg(&format!("Snapshot saved: {}", snap.name)),
                Err(e) => reopen(self, e.to_string()),
            }
            return;
        }

        let engine = match ts.session_type.as_str() {
            "claude" => Engine::ClaudeCode,
            "codex" => Engine::Codex,
            _ => {
                reopen(
                    self,
                    "Snapshots only supported for Claude Code / Codex sessions"
                        .into(),
                );
                return;
            }
        };

        let Some(source_cwd) = ws.worktree_path.clone() else {
            reopen(self, "Session has no worktree path".into());
            return;
        };

        let source_session_uid = ts.uid.clone();
        let Some(source_transcript_id) = ts.transcript_id.clone() else {
            reopen(
                self,
                "No transcript yet — let the session produce at least one message first"
                    .into(),
            );
            return;
        };

        // Resolve the transcript on disk via the agent strategy (walks
        // ~/.codex/sessions for codex; encoded-cwd join for claude).
        let Some(agent) = agent::agent_for(&ts.session_type) else {
            reopen(self, "This engine does not support snapshots".into()); return;
        };
        let ctx = agent::AgentCtx {
            ts,
            worktree_path: &source_cwd,
        };
        let Some(source_transcript_path) = agent.transcript_path(ctx) else {
            reopen(
                self,
                "Could not resolve transcript path for this session".into(),
            );
            return;
        };

        // Claude has a per-cwd memory dir; codex does not.
        let memory_dir = match engine {
            Engine::ClaudeCode => agent_memory::claude_memory_dir(&source_cwd),
            Engine::Codex => None,
        };

        let spec = agent_memory::SaveSpec {
            name: name.as_str(),
            description: description.as_str(),
            engine: engine.clone(),
            source_session_uid: source_session_uid.as_str(),
            source_transcript_id: source_transcript_id.as_str(),
            source_cwd: &source_cwd,
            source_transcript_path: &source_transcript_path,
            source_memory_dir: memory_dir.as_deref(),
        };

        match agent_memory::save(spec) {
            Ok(snap) => {
                self.set_status_msg(&format!("Snapshot saved: {}", snap.name));
            }
            Err(e) => {
                reopen(self, e.to_string());
            }
        }
    }

    /// Open the save-snapshot modal for the focused session. Surface the
    /// design's two upfront error toasts (engine not supported, no
    /// transcript yet) so the modal only opens when a save can plausibly
    /// succeed. See `DESIGN_AGENT_MEMORIES.md` save flow.
    /// Load all saved snapshots and open the catalog modal in browse
    /// mode. Toasts if the on-disk list can't be read; otherwise opens
    /// even when there are zero snapshots (the empty-state render tells
    /// the user how to create one).
    ///
    /// `picker_target` is `None` for the stand-alone A-z catalog. Pass
    /// `Some(target)` when invoking from a parent form so the catalog
    /// can re-open it (with seed_from set or unchanged) on submit /
    /// cancel — including when `list()` fails before the catalog can
    /// even render. Without that restoration, a list() error would
    /// silently drop the user's typed form state.
    fn snapshot_store_for_host(&self, host: &cm_daemon::host_id::HostId) -> agent_memory::SnapshotStore {
        if *host == cm_daemon::host_id::HostId::local() { return agent_memory::SnapshotStore::Local; }
        match self.host_pool.live_socket_path(host) {
            Some(socket) => agent_memory::SnapshotStore::Remote { socket, token: self.host_pool.operator_token_for(host) },
            None => agent_memory::SnapshotStore::Unavailable(host.to_string()),
        }
    }

    fn open_snapshot_catalog(&mut self, picker_target: Option<PickerTarget>) {
        let host = match &picker_target {
            Some(PickerTarget::NewSession { host_id, .. }) => host_id.clone(),
            Some(PickerTarget::NewTerminalSession { workspace_id, .. }) => self.session_form_host.clone()
                .or_else(|| self.workspaces.iter().find(|ws| ws.id == *workspace_id).map(|ws| ws.host_id.clone()))
                .unwrap_or_else(|| self.default_launch_host()),
            None => self.active_workspace_index().and_then(|wi| self.workspaces.get(wi)).map(|ws| ws.host_id.clone())
                .unwrap_or_else(|| self.default_launch_host()),
        };
        self.snapshot_store = self.snapshot_store_for_host(&host);
        let (mode, status) = catalog_open_outcome(self.snapshot_store.list(), picker_target);
        self.input_mode = mode;
        if let Some(msg) = status {
            self.set_status_msg(&msg);
        }
    }

    fn open_save_snapshot(&mut self) {
        let (wi, si) = match self.cursor {
            Cursor::Session(wi, si) => (wi, si),
            _ => {
                self.set_status_msg("Snapshot: focus a session first");
                return;
            }
        };
        let Some(ws) = self.workspaces.get(wi) else {
            return;
        };
        let Some(ts) = ws.sessions.get(si) else {
            return;
        };
        if !matches!(ts.session_type.as_str(), "claude" | "codex") {
            self.set_status_msg(
                "Snapshots only supported for Claude Code / Codex sessions",
            );
            return;
        }
        if ts.transcript_id.is_none() {
            self.set_status_msg(
                "No transcript yet — let the session produce at least one message first",
            );
            return;
        }
        // Capture stable IDs so a backend-driven workspace reorder while
        // the modal is open doesn't make the indices stale.
        self.input_mode = InputMode::SaveSnapshot {
            workspace_id: ws.id.clone(),
            session_uid: ts.uid.clone(),
            name_text: String::new(),
            description_text: String::new(),
            active_field: 0,
            error: None,
        };
    }

    /// The A-e workspace form's fields for one of its tasks.
    fn workspace_task_edit(&self, task_id: &str) -> WorkspaceTaskEdit {
        let name = self
            .find_task_entry(task_id)
            .map(|t| t.name.clone())
            .unwrap_or_default();
        let (lead_choices, lead_pinned) = self.lead_choices(task_id);
        WorkspaceTaskEdit {
            task_id: task_id.to_string(),
            orig_name: name.clone(),
            name,
            lead: lead_pinned.clone(),
            lead_choices,
            lead_pinned,
            models: self.task_models_edit(task_id),
        }
    }

    /// A-N: open the create-section form.
    fn open_new_section(&mut self) {
        self.input_mode = InputMode::SectionSettings {
            section_id: None,
            name: String::new(),
            color: None,
            active_field: 0,
        };
    }

    /// A-J / A-K: reorder the focused section; a hint elsewhere.
    fn reorder_section_key(&mut self, dir: i32) {
        if matches!(self.cursor, Cursor::Section(_)) {
            self.move_section(dir);
        } else {
            self.set_status_msg("A-J/K reorder sections — focus a section header");
        }
    }

    /// Open settings for whatever the cursor is focused on — a workspace
    /// (and its task) when on a header, a session (label / idle / hidden)
    /// when on a specific session.
    /// Point an open session-settings form at its session's CURRENT
    /// position. The form is keyed by uid; positions go stale whenever
    /// the sidebar re-sorts (every task-feed update), and a save at a
    /// stale position wrote the color, label, timers and global-perms
    /// grant onto whichever session had moved there (Owner 2026-11-12:
    /// recoloring RM-ES2 recolored RM-ES2-473). Returns false, closing
    /// the form, when the session is gone.
    pub(super) fn refresh_session_settings_indices(&mut self) -> bool {
        let InputMode::SessionSettings { ws_index, session_index, session_uid, session_host, .. } = &mut self.input_mode else {
            return true;
        };
        let found = self.workspaces.iter().enumerate().find_map(|(wi, w)| {
            w.sessions.iter().position(|s| &s.uid == session_uid && &s.host_id == session_host).map(|si| (wi, si))
        });
        match found {
            Some((wi, si)) => {
                *ws_index = wi;
                *session_index = si;
                true
            }
            None => {
                self.input_mode = InputMode::Normal;
                self.messages.settings_name = None;
                self.set_status_msg("That session is gone; its settings were not saved");
                false
            }
        }
    }

    pub(super) fn open_session_settings(&mut self) {
        match self.cursor.clone() {
            Cursor::Session(wi, si) => {
                let member_section = self.member_section_form(wi, si);
                if let Some(ws) = self.workspaces.get(wi) {
                    if let Some(ts) = ws.sessions.get(si) {
                        let timeout = ts.idle_timeout_secs;
                        let burst = ts.burst_threshold;
                        self.messages.settings_name = Some((ts.uid.clone(), ts.label.clone(), self.messages_name_revision(&ts.uid)));
                        self.input_mode = InputMode::SessionSettings {
                            ws_index: wi,
                            session_index: si,
                            session_uid: ts.uid.clone(),
                            session_host: ts.host_id.clone(),
                            name: ts.label.clone(),
                            idle_timeout: if timeout == 0 {
                                DEFAULT_IDLE_TIMEOUT_SECS.to_string()
                            } else {
                                timeout.to_string()
                            },
                            burst_threshold: if burst == 0 {
                                WAKEUP_BURST_THRESHOLD.to_string()
                            } else {
                                burst.to_string()
                            },
                            hidden: ts.hidden,
                            notify_on_idle: ts.notify_on_idle,
                            global_perms: ts.global_perms,
                            color: ts.color.clone(),
                            seeded_from_snapshot: ts.seeded_from_snapshot.clone(),
                            transcript_id: ts.transcript_id.clone(),
                            session_type: ts.session_type.clone(),
                            member_section,
                            active_field: 0,
                        };
                    }
                }
            }
            Cursor::Workspace(wi) => self.open_workspace_settings(wi),
            Cursor::Backtest(_) => {
                self.set_status_msg(
                    "Backtest runs have no settings here — A-i peeks details",
                );
            }
            Cursor::Section(id) => {
                if let Some(sec) = self.section_by_id(&id) {
                    self.input_mode = InputMode::SectionSettings {
                        section_id: Some(id.clone()),
                        name: sec.name.clone(),
                        color: sec.color.clone(),
                        active_field: 0,
                    };
                }
            }
            Cursor::Division(_) => {
                self.set_status_msg("Divisions are edited in planning (update_initiative) — Space/Enter folds");
            }
            Cursor::Org(key) => {
                let wi = super::tree::checkout_key_workspace(&key)
                    .and_then(|id| self.workspaces.iter().position(|ws| ws.id == id));
                if let Some(wi) = wi { self.open_workspace_settings(wi); }
                else { self.set_status_msg("Members and teams are edited in the roster (F6, then R) — Space/Enter folds"); }
            }
        }
    }

    fn open_workspace_settings(&mut self, wi: usize) {
        if let Some(ws) = self.workspaces.get(wi) {
            let task_ids = self.workspace_tasks(wi);
            let color = ws.color.clone().or_else(|| task_ids.iter().find_map(|t| self.task_colors.get(t).cloned()));
            let tasks = task_ids.iter().map(|t| self.workspace_task_edit(t)).collect();
            self.input_mode = InputMode::WorkspaceSettings {
                workspace_id: ws.id.clone(), name: ws.name.clone(), color, pinned: ws.pinned,
                section: self.workspace_sections.get(&ws.id).cloned(),
                anchor: self.saved_display_anchor_choice(wi),
                anchor_choices: self.display_anchor_choices(wi),
                tasks, task_at: 0, active_field: 0,
            };
        }
    }

    /// Build the candidate list for the A-O picker and open it. Shows a
    /// status message when no past workspaces exist instead of an empty
    /// modal. Most-recent (latest tombstone) first.
    fn open_past_workspace_picker(&mut self) {
        // ws_id -> bound tasks, built once so the per-workspace search
        // fields don't rescan `tasks` for each of 2,700+ candidates.
        let mut tasks_by_ws: std::collections::HashMap<&str, Vec<&TaskEntry>> =
            std::collections::HashMap::new();
        for t in &self.tasks {
            if let Some(wid) = t.workspace_id.as_deref() {
                tasks_by_ws.entry(wid).or_default().push(t);
            }
        }
        let mut candidates: Vec<PastCandidate> = self
            .workspaces
            .iter()
            .enumerate()
            .filter(|(wi, _)| self.is_past_workspace(*wi))
            .map(|(_, ws)| {
                let last_exited_at = ws
                    .tombstones
                    .iter()
                    .map(|t| t.exited_at)
                    .fold(0.0f64, f64::max);
                let worktree_exists = ws.local_worktree_exists();
                let path_str = ws
                    .worktree_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let bound = tasks_by_ws.get(ws.id.as_str());
                let search_fields = PastCandidate::search_fields_from(
                    std::iter::once(ws.name.as_str())
                        .chain(bound.into_iter().flatten().flat_map(|t| {
                            std::iter::once(t.name.as_str()).chain(t.wip_branch.as_deref())
                        }))
                        .chain(std::iter::once(path_str.as_str()))
                        .chain(ws.sessions.iter().map(|s| s.label.as_str()))
                        .chain(ws.tombstones.iter().map(|t| t.label.as_str()))
                        .chain(std::iter::once(ws.host_id.as_str())),
                );
                let note = ws
                    .tombstones
                    .iter()
                    .max_by(|a, b| a.exited_at.total_cmp(&b.exited_at))
                    .and_then(|t| t.entry.as_ref())
                    .and_then(|e| super::model::exit_note(e.last_exit.as_ref()));
                PastCandidate {
                    ws_id: ws.id.clone(),
                    display: ws.name.clone(),
                    worktree_path: ws.worktree_path.clone(),
                    worktree_exists,
                    last_exited_at,
                    search_fields,
                    note,
                }
            })
            .collect();
        candidates.extend(self.archived_past_candidates());
        if candidates.is_empty() {
            self.set_status_msg("No past workspaces");
            return;
        }
        candidates.sort_by(|a, b| {
            b.last_exited_at
                .partial_cmp(&a.last_exited_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        self.input_mode = InputMode::PastWorkspacePicker {
            candidates,
            query: String::new(),
            selected: 0,
        };
    }

    /// Toggle terminal mouse capture. When off, mouse events go to the
    /// terminal emulator instead of the TUI, so the user can use native
    /// selection (including block-select chords like Ctrl+Shift+drag).
    fn toggle_mouse_capture(&mut self) {
        use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
        use crossterm::execute;
        let mut stdout = std::io::stdout();
        if self.mouse_capture_enabled {
            let _ = execute!(stdout, DisableMouseCapture);
            self.mouse_capture_enabled = false;
            self.terminal_selection = None;
            self.set_status_msg("Mouse capture OFF — use terminal's native selection (Alt+M to re-enable)");
        } else {
            let _ = execute!(stdout, EnableMouseCapture);
            self.mouse_capture_enabled = true;
            self.set_status_msg("Mouse capture ON");
        }
    }

    /// A-': copy the focused session's LAST assistant message to the system
    /// clipboard via OSC 52 (`copy_to_clipboard`), so it works over SSH too.
    /// Focus resolution reuses `active_session` — a workspace/task row maps
    /// to its single session when unambiguous, otherwise we ask the user to
    /// focus one. Every failure path is a status message, never a panic.
    fn yank_last_assistant_message(&mut self) {
        let outcome: Result<String, String> = match self.active_session() {
            None => Err("Yank: focus a session first".to_string()),
            Some((_, ts)) if ts.session_type == "bash" => {
                Err("Yank: bash sessions have no transcript".to_string())
            }
            // The reader only sees THIS machine's ~/.claude / ~/.codex, so a
            // session on another host (cm-sessions, manager) used to fall
            // through to an empty read and a misleading "no assistant
            // messages yet". Say what is actually wrong.
            Some((_, ts)) if ts.host_id != crate::hosts::HostId::local() => Err(format!(
                "Yank: '{}' runs on host '{}'; its transcript is not on this machine \
                 (use read_last_turn, or Shift+drag to copy from the pane)",
                ts.label,
                ts.host_id.as_str(),
            )),
            Some((_, ts)) if ts.transcript_id.is_none() => Err(format!(
                "Yank: '{}' has no transcript bound yet (A-e -> Transcript binds one)",
                ts.label,
            )),
            Some((ws, ts)) => match ws.worktree_path.as_deref() {
                None => Err(
                    "Yank: workspace has no worktree — transcript path unknown"
                        .to_string(),
                ),
                Some(wt) => last_assistant_message_text(ts, wt),
            },
        };
        match outcome {
            Ok(text) => {
                let total_chars = text.chars().count();
                let (payload, truncated) =
                    truncate_utf8(&text, OSC52_MAX_TEXT_BYTES);
                copy_to_clipboard(payload);
                if truncated {
                    self.set_status_msg(&format!(
                        "Yanked last assistant message ({} chars — truncated to {}KB for clipboard)",
                        total_chars,
                        payload.len() / 1024,
                    ));
                } else {
                    self.set_status_msg(&format!(
                        "Yanked last assistant message ({} chars)",
                        total_chars,
                    ));
                }
            }
            Err(msg) => self.set_status_msg(&msg),
        }
    }

    /// Handle a crossterm event. Returns true if consumed.
    pub fn handle_event(&mut self, event: &CrosstermEvent) -> bool {
        // Drop key release events — we only care about presses/repeats.
        if let CrosstermEvent::Key(key) = event {
            if key.kind == crossterm::event::KeyEventKind::Release {
                return false;
            }
        }

        match event {
            CrosstermEvent::FocusGained => {
                self.focused = true;
                return false;
            }
            CrosstermEvent::FocusLost => {
                self.focused = false;
                return false;
            }
            _ => {}
        }
        self.needs_redraw = true;
        if self.usage_event(event) { return true; }
        if let CrosstermEvent::Key(key) = event {
            if self.global_settings.is_open() && key.code == KeyCode::Char('c') {
                self.global_settings.close();
                let preferred = self.active_session().and_then(|(_, session)| {
                    session.continuous_task_id.clone().map(|id| (session.host_id.clone(), id))
                });
                self.view_mode = ViewMode::Sessions;
                self.input_mode = InputMode::ContinuousControl(super::continuous_control::Menu::new(
                    std::sync::Arc::clone(&self.host_pool), &self.hosts, preferred,
                ));
                return true;
            }
        }
        if self.global_settings.handle_event(event) { return true; }
        if self.availability_event(event) { return true; }
        if self.roster_event(event) { return true; }
        if self.orgchart_event(event) { return true; }
        if self.board_event(event) { return true; }
        // Alt+M toggles mouse capture, including while Messages is open.
        // Terminals may report shifted letters as uppercase or lowercase + Shift.
        if let CrosstermEvent::Key(key) = event {
            if key.modifiers.contains(KeyModifiers::ALT)
                && (key.code == KeyCode::Char('M')
                    || key.code == KeyCode::Char('m')
                        && key.modifiers.contains(KeyModifiers::SHIFT))
            {
                self.toggle_mouse_capture();
                return true;
            }
        }
        if self.messaging_event(event) { return true; }

        // Kitty/CSI-u can report Alt+? as Alt+Shift+/. Consume both forms
        // before Planning or a search modal can interpret the slash.
        if let CrosstermEvent::Key(key) = event {
            if key.modifiers.contains(KeyModifiers::ALT)
                && (key.code == KeyCode::Char('?')
                    || key.code == KeyCode::Char('/')
                        && key.modifiers.contains(KeyModifiers::SHIFT))
            {
                self.keybinding_helper_visible = !self.keybinding_helper_visible;
                self.planning.keybinding_helper_visible = self.keybinding_helper_visible;
                self.save_session_manifest();
                self.set_status_msg(if self.keybinding_helper_visible {
                    "Keybinding helper shown"
                } else {
                    "Keybinding helper hidden (A-? toggles it)"
                });
                return true;
            }
        }

        // A-; MRU walk boundary: any OTHER key press ends the walk, so
        // the next A-; starts fresh from the live deque. This is the
        // closest a TUI gets to classic alt-tab's "modifier released".
        if let CrosstermEvent::Key(key) = event {
            let is_mru_chord = key.modifiers.contains(KeyModifiers::ALT)
                && key.code == KeyCode::Char(';');
            if !is_mru_chord && self.mru_walk.is_some() {
                self.mru_walk = None;
            }
        }

        // Alt+t toggles between Sessions and Planning view.
        if let CrosstermEvent::Key(key) = event {
            if key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Char('C') {
                let preferred = self.active_session().and_then(|(_, session)| {
                    session.continuous_task_id.clone().map(|id| (session.host_id.clone(), id))
                });
                self.view_mode = ViewMode::Sessions;
                self.input_mode = InputMode::ContinuousControl(super::continuous_control::Menu::new(
                    std::sync::Arc::clone(&self.host_pool), &self.hosts, preferred,
                ));
                return true;
            }
        }
        if let CrosstermEvent::Key(key) = event {
            // Alt+t (not Alt+Shift+t, which is #24's transcript rotation).
            if key.modifiers.contains(KeyModifiers::ALT)
                && !key.modifiers.contains(KeyModifiers::SHIFT)
                && key.code == KeyCode::Char('t')
            {
                self.view_mode = match self.view_mode {
                    ViewMode::Sessions => {
                        // Refresh planning tasks when switching to planning view.
                        self.backend.refresh_plan_tasks();
                        ViewMode::Planning
                    }
                    ViewMode::Planning => ViewMode::Sessions,
                };
                return true;
            }
        }

        if let CrosstermEvent::Key(key) = event {
            // Phase 6: Alt+, toggles the activity feed strip.
            if key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Char(',') {
                self.activity_visible = !self.activity_visible;
                self.needs_redraw = true;
                return true;
            }
        }

        // Delegate to planning view when in Planning mode.
        if self.view_mode == ViewMode::Planning {
            // Planning is the backlog only (doc/org-model.md §13.4, O7):
            // A-f places on a board; sessions start from the Sessions view.
            if self.place_event(event) {
                self.needs_redraw = true;
                return true;
            }
            let action = self.planning.handle_event(event);
            match action {
                PlanAction::Consumed => return true,
                PlanAction::Ignored => return false,
                PlanAction::UnbindTask { task_id } => {
                    self.unbind_task_from_workspace(&task_id);
                    return true;
                }
                PlanAction::ReopenTask { task_id } => {
                    self.reopen_task_from_planning(&task_id);
                    return true;
                }
                PlanAction::SwitchToSessions => {
                    self.view_mode = ViewMode::Sessions;
                    return true;
                }
                PlanAction::Quit => {
                    self.save_session_manifest();
                    self.clear_tui_sessions_on_daemon();
                    self.should_quit = true;
                    return true;
                }
                PlanAction::CreateTask {
                    project,
                    repo_url,
                    name,
                    description,
                    status,
                    parent_task_id,
                    worktree_mode,
                } => {
                    self.backend.create_plan_task(
                        project,
                        repo_url,
                        name,
                        description,
                        status,
                        parent_task_id,
                        worktree_mode,
                    );
                    return true;
                }
                PlanAction::UpdateTask { id, fields, status_msg } => {
                    self.backend.update_plan_task(id, fields);
                    if let Some(msg) = status_msg {
                        self.set_status_msg(&msg);
                    }
                    return true;
                }
                PlanAction::BulkUpdateTasks { ids, fields } => {
                    for id in ids {
                        self.backend.update_plan_task(id, fields.clone());
                    }
                    return true;
                }
                PlanAction::DeleteTask { id } => {
                    self.backend.delete_plan_task(id);
                    return true;
                }
                PlanAction::WatchBacktest {
                    task_id,
                    kind,
                    worker_vm,
                    vm_project,
                    vm_zone,
                    title,
                } => {
                    self.watch_backtest(
                        &task_id, &kind, worker_vm, vm_project, vm_zone, &title,
                    );
                    return true;
                }
                PlanAction::RefreshTasks => {
                    self.backend.refresh_plan_tasks();
                    return true;
                }
            }
        }

        // If in input mode, handle input events. The color grid sits over
        // an A-e form and takes its keys first.
        if self.is_input_mode() {
            if let Some(handled) = self.color_grid_event(event) {
                return handled;
            }
            return self.handle_input_event(event);
        }

        if let CrosstermEvent::Key(key) = event {
            if key.code == KeyCode::Esc && self.sidebar_filter.is_some() {
                self.clear_sidebar_filter();
                self.set_status_msg("Sidebar filter cleared");
                return true;
            }
            if key.modifiers.contains(KeyModifiers::ALT) {
                match key.code {
                    KeyCode::Char(' ') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.toggle_sidebar_fold();
                        return true;
                    }
                    KeyCode::Char('q') => {
                        self.save_session_manifest();
                        self.clear_tui_sessions_on_daemon();
                        self.should_quit = true;
                        return true;
                    }
                    KeyCode::Char('j')
                        if key.modifiers.contains(KeyModifiers::SHIFT) =>
                    {
                        self.reorder_section_key(1);
                        return true;
                    }
                    KeyCode::Char('k')
                        if key.modifiers.contains(KeyModifiers::SHIFT) =>
                    {
                        self.reorder_section_key(-1);
                        return true;
                    }
                    KeyCode::Char('j') => {
                        let prev = self.cursor_session_uid();
                        self.navigate(1);
                        self.note_session_focus_change(prev);
                        return true;
                    }
                    KeyCode::Char('k') => {
                        let prev = self.cursor_session_uid();
                        self.navigate(-1);
                        self.note_session_focus_change(prev);
                        return true;
                    }
                    // A-g: cycle through sessions needing a human — pending
                    // notify_user alerts first, then idle sessions.
                    KeyCode::Char('g') => {
                        let prev = self.cursor_session_uid();
                        self.jump_to_next_attention();
                        self.note_session_focus_change(prev);
                        return true;
                    }
                    // A-;: MRU quick-switch — jump to the most recent other
                    // session; repeated presses walk deeper into the ring.
                    KeyCode::Char(';') => {
                        self.mru_jump();
                        return true;
                    }
                    // A-p: fuzzy-find palette over sessions + workspaces.
                    // (Sessions view only — Planning's A-p project picker is
                    // dispatched in planning.rs before this match is reached.)
                    KeyCode::Char('p') => {
                        self.open_session_palette();
                        return true;
                    }
                    // A-/: persistent sidebar filter. Repeating it from the
                    // normal view clears the current filter.
                    KeyCode::Char('/') => {
                        if self.sidebar_filter.is_some() {
                            self.clear_sidebar_filter();
                            self.set_status_msg("Sidebar filter cleared");
                        } else {
                            self.input_mode = InputMode::SidebarSearch { query: String::new() };
                        }
                        return true;
                    }
                    // A-i: read-only info peek for the focused row.
                    KeyCode::Char('i') => {
                        self.open_task_peek();
                        return true;
                    }
                    // A-': yank the focused session's last assistant message
                    // to the system clipboard (OSC 52, so it works over SSH).
                    KeyCode::Char('\'') => {
                        self.yank_last_assistant_message();
                        return true;
                    }
                    KeyCode::Char('v') => {
                        self.sidebar_view = self.next_sidebar_view();
                        if self.sidebar_view == SidebarView::Team {
                            self.org_refresh_soon();
                        }
                        self.clamp_cursor();
                        return true;
                    }
                    KeyCode::Char('s') => {
                        self.start_new_terminal_session();
                        return true;
                    }
                    // A-W (close workspace) vs A-w (close session). Terminals
                    // differ on whether Shift is baked into the char case or
                    // reported as a modifier — accept both forms.
                    KeyCode::Char('W') => {
                        self.open_worktree_completion(false);
                        return true;
                    }
                    KeyCode::Char('w')
                        if key.modifiers.contains(KeyModifiers::SHIFT) =>
                    {
                        self.open_worktree_completion(false);
                        return true;
                    }
                    KeyCode::Char('w') => {
                        self.close_active_session();
                        return true;
                    }
                    KeyCode::Char('a') => {
                        self.attach_active();
                        return true;
                    }
                    // A-D: mark the task done (offers worktree cleanup).
                    // Terminals report Shift either in the char case or as
                    // a modifier — accept both. Plain A-d pages down.
                    KeyCode::Char('D') | KeyCode::Char('d')
                        if key.code == KeyCode::Char('D')
                            || key.modifiers.contains(KeyModifiers::SHIFT) =>
                    {
                        if matches!(self.cursor, Cursor::Section(_)) {
                            self.set_status_msg("A section is not a task — nothing to mark done");
                            return true;
                        }
                        self.open_worktree_completion(true);
                        return true;
                    }
                    // A-u / A-d: page the focused sidebar column by half its
                    // visible rows (vim Ctrl-u / Ctrl-d).
                    KeyCode::Char('d') => {
                        let prev = self.cursor_session_uid();
                        self.page_sidebar(1);
                        self.note_session_focus_change(prev);
                        return true;
                    }
                    KeyCode::Char('x') => {
                        if let Cursor::Section(id) = &self.cursor {
                            self.input_mode = InputMode::Confirm {
                                prompt: "Delete this section? Its workspaces stay (they become loose)."
                                    .to_string(),
                                action: ConfirmAction::DeleteSection { section_id: id.clone() },
                            };
                            return true;
                        }
                        let prompt = if self.cursor_task_id().is_some() {
                            "Delete this task and close its sessions?".to_string()
                        } else {
                            "Delete this workspace? Worktree, branch, and any bound tasks will be removed.".to_string()
                        };
                        self.input_mode = InputMode::Confirm {
                            prompt,
                            action: ConfirmAction::Delete,
                        };
                        return true;
                    }
                    // A-R (revive / force-restart session) vs A-r (refresh). Terminals
                    // differ on whether Shift is baked into the char case or
                    // reported as a modifier — accept both forms (same idiom
                    // as A-W / A-w above).
                    KeyCode::Char('R') => {
                        self.revive_active_session();
                        return true;
                    }
                    // #24: Alt+T moves the focused Claude session to a fresh
                    // transcript at the same session (Shift baked in or not).
                    KeyCode::Char('T') => {
                        self.rotate_active_session();
                        return true;
                    }
                    KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                        self.rotate_active_session();
                        return true;
                    }
                    KeyCode::Char('t') => {
                        self.cancel_active_rotation();
                        return true;
                    }
                    KeyCode::Char('r')
                        if key.modifiers.contains(KeyModifiers::SHIFT) =>
                    {
                        self.revive_active_session();
                        return true;
                    }
                    KeyCode::Char('r') => {
                        self.backend.refresh();
                        // Outer-buffer clearing cannot reconstruct an agent
                        // screen missing from the daemon's bounded replay tail;
                        // a resize pulse makes Codex / Claude Code redraw it.
                        if let Some(ts) = self.active_session_mut() {
                            if crate::session::repaints_on_resize(&ts.session_type) {
                                ts.session.request_repaint();
                            }
                        }
                        // A-r doubles as "reconnect now": accelerate in-flight
                        // remote reconnects and revive any that gave up (the
                        // daemon may have restored them since). Addresses the
                        // "A-r doesn't clear a frozen remote pane" gap.
                        let nudged = self.nudge_remote_reconnects();
                        // Also force a full physical repaint — A-r doubles
                        // as the "fix my screen" recovery if ratatui's diff
                        // model ever desyncs from the terminal.
                        self.force_clear = true;
                        if nudged > 0 {
                            self.set_status_msg(&format!(
                                "Refreshing + reconnecting {} remote session(s)...",
                                nudged,
                            ));
                        } else {
                            self.set_status_msg("Refreshing + redrawing...");
                        }
                        return true;
                    }
                    // #25: Alt+Shift+E hands the session over to another
                    // engine/model (Shift baked in or not).
                    KeyCode::Char('E') => {
                        self.open_handoff();
                        return true;
                    }
                    KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                        self.open_handoff();
                        return true;
                    }
                    // A member's main row is also its checkout's only visible
                    // row. Give it a separate action without replacing A-e.
                    KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        if let Cursor::Session(wi, si) = self.cursor {
                            if self.workspaces.get(wi).and_then(|ws| ws.sessions.get(si)).is_some() {
                                self.open_workspace_settings(wi);
                            }
                        } else {
                            self.set_status_msg("Checkout settings: focus a session first");
                        }
                        return true;
                    }
                    KeyCode::Char('e') => {
                        self.open_session_settings();
                        return true;
                    }
                    // A-H toggles the focused session's hidden status. It took
                    // over from the retired global-host switcher (`A-H` /
                    // `cycle_active_host`, both removed — host is now a
                    // per-workspace attribute, new sessions default to `local`).
                    // Some terminals deliver Alt+Shift+h as Char('h')+SHIFT,
                    // others as Char('H'); match both. Bare A-h is free after
                    // the continuous-column navigation was retired.
                    KeyCode::Char('H') => {
                        self.toggle_session_hidden();
                        return true;
                    }
                    KeyCode::Char('h')
                        if key.modifiers.contains(KeyModifiers::SHIFT) =>
                    {
                        self.toggle_session_hidden();
                        return true;
                    }
                    KeyCode::Char('b') => {
                        self.open_save_snapshot();
                        return true;
                    }
                    KeyCode::Char('z') => {
                        self.open_snapshot_catalog(None);
                        return true;
                    }
                    // A-N (Alt+Shift+n): new sidebar section. Same
                    // Char('N') / Char('n')+SHIFT idiom as A-W / A-R above.
                    // (Planning's A-N "new subtask" is dispatched in
                    // planning.rs before this match.)
                    KeyCode::Char('N') => {
                        self.open_new_section();
                        return true;
                    }
                    KeyCode::Char('n')
                        if key.modifiers.contains(KeyModifiers::SHIFT) =>
                    {
                        self.open_new_section();
                        return true;
                    }
                    KeyCode::Char('n') => {
                        self.start_new_session();
                        return true;
                    }
                    // A-J / A-K: reorder the focused section (mirrors the
                    // planning view's A-J/K row reorder). No-op elsewhere.
                    KeyCode::Char('J') => {
                        self.reorder_section_key(1);
                        return true;
                    }
                    KeyCode::Char('K') => {
                        self.reorder_section_key(-1);
                        return true;
                    }
                    // A-F (Alt+Shift+f): fork the focused session into a new
                    // task. Shift folded into the char or reported as a
                    // modifier — accept both, ahead of A-f (workflow launch).
                    KeyCode::Char('F') => {
                        self.open_fork_session();
                        return true;
                    }
                    KeyCode::Char('f')
                        if key.modifiers.contains(KeyModifiers::SHIFT) =>
                    {
                        self.open_fork_session();
                        return true;
                    }
                    KeyCode::Char('f') => {
                        self.open_workflow_launch();
                        return true;
                    }
                    // A-U: resume a paused workflow (Shift as char case or
                    // modifier).
                    KeyCode::Char('U') | KeyCode::Char('u')
                        if key.code == KeyCode::Char('U')
                            || key.modifiers.contains(KeyModifiers::SHIFT) =>
                    {
                        self.resume_workflow_for_cursor();
                        return true;
                    }
                    KeyCode::Char('u') => {
                        let prev = self.cursor_session_uid();
                        self.page_sidebar(-1);
                        self.note_session_focus_change(prev);
                        return true;
                    }
                    // A-O (Alt+Shift+O): open the past-workspaces picker.
                    // Past workspaces never appear in the sidebar — this is
                    // the only path to find and reopen them. Terminals
                    // differ on whether Shift is folded into the case of
                    // the char or reported as a modifier — accept both.
                    KeyCode::Char('O') => {
                        self.open_past_workspace_picker();
                        return true;
                    }
                    KeyCode::Char('o')
                        if key.modifiers.contains(KeyModifiers::SHIFT) =>
                    {
                        self.open_past_workspace_picker();
                        return true;
                    }
                    KeyCode::Char('o') => {
                        if let Some(run_id) = self.focused_session_run_id() {
                            self.input_mode = InputMode::Confirm {
                                prompt: "Stop workflow? Sessions stay open; run can't resume.".to_string(),
                                action: ConfirmAction::StopWorkflow { run_id },
                            };
                        } else {
                            self.set_status_msg("Focused session is not in a workflow");
                        }
                        return true;
                    }
                    KeyCode::Char('y') => {
                        self.open_workflow_history();
                        return true;
                    }
                    // (Retired: A-H used to cycle the global active host. A-H now
                    // toggles session-hidden — handled at the top of this match
                    // via Char('H') / Char('h')+SHIFT. The global active_host and
                    // `cycle_active_host` are gone — host is a per-workspace
                    // attribute now, DESIGN_REMOVE_GLOBAL_HOST.md.)
                    _ => {}
                }
            }
        }

        // Backtests-group fold toggle. With the cursor inside the group
        // there is no active session, so plain keys have no PTY to go to —
        // Space/Enter are free to fold/unfold (matching the planning view's
        // Space-fold idiom). Guarded on the cursor so a stray Space while a
        // real session is focused still reaches its terminal below.
        // Workspace and division headers of the work tree (app/tree.rs)
        // are pure tree rows too: Space/Enter fold them, and no other key
        // reaches a terminal from them.
        if let CrosstermEvent::Key(key) = event {
            let header = matches!(
                self.cursor,
                Cursor::Backtest(_) | Cursor::Section(_) | Cursor::Division(_) | Cursor::Org(_)
            ) || (matches!(self.cursor, Cursor::Workspace(_)) && self.workspace_header_is_tree_row());
            if header
                && matches!(key.code, KeyCode::Char(' ') | KeyCode::Enter)
                && !key
                    .modifiers
                    .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
            {
                self.toggle_sidebar_fold();
                return true;
            }
        }

        // Handle scroll in terminal.
        if let CrosstermEvent::Key(key) = event {
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                match key.code {
                    KeyCode::PageUp => {
                        if let Some((_, ts)) = self.active_session() {
                            use alacritty_terminal::grid::Scroll;
                            ts.session.term.lock().scroll_display(Scroll::PageUp);
                        }
                        self.load_deferred_history();
                        return true;
                    }
                    KeyCode::PageDown => {
                        if let Some((_, ts)) = self.active_session() {
                            use alacritty_terminal::grid::Scroll;
                            ts.session.term.lock().scroll_display(Scroll::PageDown);
                        }
                        return true;
                    }
                    _ => {}
                }
            }
            // Plain PageUp/PageDown also scroll our scrollback (Shift not
            // required) — but only in the primary screen. In the alternate
            // screen there's no scrollback to move, and fullscreen apps (Claude
            // Code's renderer, vim, less) expect these keys themselves, so we let
            // them fall through to the PTY instead of swallowing them into a
            // no-op. Shift+PageUp/PageDown above stay the dedicated scrollback
            // binding regardless, matching the usual terminal convention.
            let in_alt_screen = self
                .active_session()
                .is_some_and(|(_, ts)| {
                    ts.session.term.lock().mode().contains(TermMode::ALT_SCREEN)
                });
            if !in_alt_screen {
                match key.code {
                    KeyCode::PageUp if key.modifiers.is_empty() => {
                        if let Some((_, ts)) = self.active_session() {
                            use alacritty_terminal::grid::Scroll;
                            ts.session.term.lock().scroll_display(Scroll::PageUp);
                        }
                        self.load_deferred_history();
                        return true;
                    }
                    KeyCode::PageDown if key.modifiers.is_empty() => {
                        if let Some((_, ts)) = self.active_session() {
                            use alacritty_terminal::grid::Scroll;
                            ts.session.term.lock().scroll_display(Scroll::PageDown);
                        }
                        return true;
                    }
                    _ => {}
                }
            }
        }

        // Handle mouse events over the terminal pane: scroll wheel + click-drag selection.
        // Always consume — un-consumed mouse events would fall through to the terminal
        // forwarder below, which both snaps scroll to bottom and writes ANSI bytes to the PTY.
        if let CrosstermEvent::Mouse(me) = event {
            self.handle_terminal_mouse(me);
            return true;
        }

        // Remote auto-reconnect: while the active remote session's attach
        // stream is dead (awaiting reattach), don't forward input to its dead
        // EventLoop — the write would just fail and spam an error toast per
        // keystroke. The session rebinds on its own; queued workflow prompts
        // are preserved by the pending-write gate in `drain_terminal_events`.
        let active_reconnecting = match self.active_session() {
            Some((_, ts)) => self.reconnecting_sessions.contains(&session_key(&ts.host_id, &ts.uid)),
            None => false,
        };

        if let CrosstermEvent::Key(key) = event {
            if key.code == KeyCode::Char('v') && key.modifiers == KeyModifiers::CONTROL
                && self.start_image_paste() { return true; }
            if key.code == KeyCode::Enter && self.image_paste_pending_for_active() {
                self.set_status_msg("Image is still uploading; press Enter when it finishes");
                return true;
            }
        }

        // Handle bracketed paste — send entire text at once, wrapped in
        // bracket escapes if the inner program has enabled bracketed paste mode.
        if let CrosstermEvent::Paste(text) = event {
            let mut paste_err: Option<(String, std::io::Error)> = None;
            let mut handled = false;
            if let Some(ts) = self.active_session_mut() {
                if !ts.session.exited && !active_reconnecting {
                    use alacritty_terminal::grid::Scroll;
                    ts.session.term.lock().scroll_display(Scroll::Bottom);

                    let term_mode = *ts.session.term.lock().mode();
                    let data = if term_mode.contains(TermMode::BRACKETED_PASTE) {
                        format!("\x1b[200~{}\x1b[201~", text).into_bytes()
                    } else {
                        text.as_bytes().to_vec()
                    };
                    if let Err(e) = ts.session.write(&data) {
                        paste_err = Some((ts.label.clone(), e));
                    }
                    ts.last_write_at = Some(Instant::now());
                    handled = true;
                }
            }
            if let Some((label, e)) = paste_err {
                self.set_status_msg(&format!("paste to {}: {}", label, e));
            }
            if handled {
                return true;
            }
        }

        // If the focused session is part of a running workflow and the user
        // hit Ctrl-C, pause the run. We do not swallow the keystroke — it's
        // still forwarded below so the agent sees the interrupt as usual.
        if let CrosstermEvent::Key(key) = event {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && key.code == KeyCode::Char('c')
            {
                self.pause_focused_workflow();
            }
        }

        // Forward to active terminal.
        let mut input_err: Option<(String, std::io::Error)> = None;
        let mut handled = false;
        if let Some(ts) = self.active_session_mut() {
            if !ts.session.exited && !active_reconnecting {
                // Auto-scroll to bottom on any input so the cursor stays visible.
                {
                    use alacritty_terminal::grid::Scroll;
                    ts.session.term.lock().scroll_display(Scroll::Bottom);
                }
                let term_mode = *ts.session.term.lock().mode();
                if let Some(bytes) = crate::input::event_to_bytes(event, &term_mode) {
                    if let Err(e) = ts.session.write(&bytes) {
                        input_err = Some((ts.label.clone(), e));
                    }
                    ts.last_write_at = Some(Instant::now());
                }
                handled = true;
            }
        }
        if let Some((label, e)) = input_err {
            self.set_status_msg(&format!("input to {}: {}", label, e));
        }
        if handled {
            return true;
        }

        false
    }

    /// Handle a mouse event over the terminal pane.
    /// Returns true if the event was consumed.
    fn handle_terminal_mouse(&mut self, me: &crossterm::event::MouseEvent) -> bool {
        if !matches!(self.view_mode, ViewMode::Sessions) {
            self.terminal_selection = None;
            return false;
        }
        let Some((_, ts)) = self.active_session() else {
            self.terminal_selection = None;
            return false;
        };
        let uid = ts.uid.clone();
        let term_mode = *ts.session.term.lock().mode();
        let app_tracks_mouse = !ts.session.exited && term_mode.intersects(TermMode::MOUSE_MODE);
        if self.terminal_selection.as_ref() != Some(&uid) {
            self.terminal_selection = None;
        }
        let continuing_selection = self.terminal_selection.is_some()
            && matches!(me.kind, MouseEventKind::Drag(MouseButton::Left)
                | MouseEventKind::Up(MouseButton::Left));
        // Terminal inner rect (after border) sits at (1,1) with last_term_size dims.
        let (term_cols, term_rows) = self.last_term_size;
        if term_cols == 0 || term_rows == 0 {
            self.terminal_selection = None;
            return false;
        }
        let outside = me.column < 1 || me.row < 1
            || me.column > term_cols
            || me.row > term_rows;
        if outside && !continuing_selection {
            return false;
        }
        // Complete a drag released over the border/sidebar without selecting
        // chrome or leaving a stuck gesture behind.
        let grid_col = (me.column.clamp(1, term_cols) - 1) as usize;
        let viewport_row = (me.row.clamp(1, term_rows) - 1) as usize;
        let starting_selection = matches!(me.kind, MouseEventKind::Down(MouseButton::Left))
            && (!app_tracks_mouse || me.modifiers.contains(KeyModifiers::SHIFT));
        if matches!(me.kind, MouseEventKind::Down(MouseButton::Left)) {
            self.terminal_selection = starting_selection.then_some(uid);
        } else if matches!(me.kind, MouseEventKind::Up(MouseButton::Left)) {
            self.terminal_selection = None;
        }

        let Some(ts) = self.active_session_mut() else { return false; };

        // Fullscreen clients (including Codex) own ordinary clicks and wheel
        // events. Shift+left-drag explicitly selects in CM, so copy still works
        // when the client captures the mouse. Latch that choice until release;
        // releasing Shift first must not leak the end of the gesture to the PTY.
        if app_tracks_mouse && !starting_selection && !continuing_selection {
            if matches!(me.kind, MouseEventKind::Down(MouseButton::Left)) {
                ts.session.term.lock().selection = None;
            }
            if let Some(bytes) =
                encode_mouse_for_pty(me, term_mode, grid_col, viewport_row)
            {
                let _ = ts.session.write(&bytes);
                ts.last_write_at = Some(Instant::now());
            }
            return true;
        }

        // Alternate-screen apps that don't track the mouse (Codex launched
        // before inline mode, less, vim): CM has no scrollback to move there,
        // so turn the wheel into the app's own scroll keys.
        if !ts.session.exited {
            if let Some(bytes) =
                alt_screen_wheel_bytes(me.kind, term_mode, ts.session_type == "codex")
            {
                let _ = ts.session.write(&bytes);
                ts.last_write_at = Some(Instant::now());
                return true;
            }
        }

        use alacritty_terminal::grid::Scroll;
        use alacritty_terminal::index::{Column, Point as GridPoint, Side};
        use alacritty_terminal::selection::{Selection, SelectionType};
        use alacritty_terminal::term::viewport_to_point;

        match me.kind {
            MouseEventKind::ScrollUp => {
                ts.session.term.lock().scroll_display(Scroll::Delta(3));
                self.load_deferred_history();
                true
            }
            MouseEventKind::ScrollDown => {
                ts.session.term.lock().scroll_display(Scroll::Delta(-3));
                true
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let mut term = ts.session.term.lock();
                let display_offset = term.grid().display_offset();
                let point = viewport_to_point(
                    display_offset,
                    GridPoint::new(viewport_row, Column(grid_col)),
                );
                let ty = if me.modifiers.contains(KeyModifiers::ALT) {
                    SelectionType::Block
                } else {
                    SelectionType::Simple
                };
                term.selection = Some(Selection::new(ty, point, Side::Left));
                true
            }
            MouseEventKind::Drag(MouseButton::Left) if continuing_selection => {
                let mut term = ts.session.term.lock();
                let display_offset = term.grid().display_offset();
                let point = viewport_to_point(
                    display_offset,
                    GridPoint::new(viewport_row, Column(grid_col)),
                );
                if let Some(sel) = term.selection.as_mut() {
                    sel.update(point, Side::Right);
                }
                true
            }
            MouseEventKind::Up(MouseButton::Left) if continuing_selection => {
                let text = ts.session.term.lock().selection_to_string();
                if let Some(text) = text {
                    if !text.is_empty() {
                        copy_to_clipboard(&text);
                        self.set_status_msg(&format!("Copied {} chars", text.chars().count()));
                    }
                }
                true
            }
            _ => false,
        }
    }

    /// Handle events while in input mode.
    pub(super) fn handle_input_event(&mut self, event: &CrosstermEvent) -> bool {
        // Non-Key events (resize, focus, etc.) match pre-extraction
        // behavior: while in any non-Normal input mode, the event is
        // absorbed by the modal.
        if !matches!(event, CrosstermEvent::Key(_)) {
            return true;
        }
        // List-style modals use the same bounded half-page chords as the sidebar.
        // Text-entry modes retain their own input handling.
        if let CrosstermEvent::Key(key) = event {
            if key.modifiers == KeyModifiers::ALT && matches!(key.code, KeyCode::Char('u' | 'd')) {
                let down = key.code == KeyCode::Char('d');
                let term_rows = self.last_term_size.1 as usize;
                let advance = |selected: &mut usize, count: usize, visible: usize| {
                    let step = (visible / 2).max(1);
                    *selected = if down { selected.saturating_add(step).min(count.saturating_sub(1)) } else { selected.saturating_sub(step) };
                };
                let handled = match &mut self.input_mode {
                    InputMode::TranscriptPicker { candidates, selected, .. } => {
                        advance(selected, candidates.len(), term_rows.saturating_sub(8).min(candidates.len())); true
                    }
                    InputMode::WorkflowPicker { names, selected, .. } => {
                        advance(selected, names.len(), term_rows.saturating_sub(7).min(names.len())); true
                    }
                    InputMode::SnapshotCatalog { snapshots, selected, mode: CatalogMode::Browse, .. } => {
                        advance(selected, snapshots.len(), term_rows.min(28).saturating_sub(5).min(snapshots.len())); true
                    }
                    InputMode::WorkflowLaunchConfirm { slots, active_slot, .. } if *active_slot < slots.len() => {
                        advance(active_slot, slots.len(), term_rows.saturating_sub(8).min(slots.len())); true
                    }
                    InputMode::TaskPeek { scroll, max_scroll, .. } => {
                        let height = (term_rows * 6 / 10).max(8).min(term_rows.saturating_sub(2).max(1));
                        let step = (height.saturating_sub(2) / 2).max(1) as u16;
                        *scroll = if down { scroll.saturating_add(step).min(*max_scroll) } else { scroll.saturating_sub(step) }; true
                    }
                    InputMode::PastWorkspacePicker { candidates, query, selected } => {
                        let count = past_workspace_match_indices(query, candidates).len();
                        advance(selected, count, term_rows.saturating_sub(8).min(count)); true
                    }
                    InputMode::SessionPalette { candidates, query, selected } => {
                        let displays: Vec<&str> = candidates.iter().map(|c| c.display.as_str()).collect();
                        let count = palette_match_indices(query, &displays).len().min(PALETTE_MAX_RESULTS);
                        advance(selected, count, term_rows.saturating_sub(8).min(count)); true
                    }
                    _ => false,
                };
                if handled { return true; }
            }
        }
        let urls = sorted_repo_urls(&self.config.repos);
        // Configured hosts (local + any hosts.toml entries) in config order,
        // for the A-n host picker. Cloned per keystroke; the list is tiny
        // (1-3 entries) so the cost is negligible.
        let host_ids: Vec<cm_daemon::host_id::HostId> =
            self.hosts.hosts.iter().map(|h| h.id.clone()).collect();
        if let CrosstermEvent::Key(key) = event {
            if key.modifiers.contains(KeyModifiers::ALT) && key.code == KeyCode::Char('h') {
                let workspace_id = match &self.input_mode {
                    InputMode::NewTerminalSession { workspace_id, .. } => Some(workspace_id.clone()),
                    InputMode::WorkflowLaunchConfirm { ws_id, .. } => Some(ws_id.clone()),
                    _ => None,
                };
                if let Some(workspace_id) = workspace_id {
                    let current = self.session_form_host.clone().or_else(|| self.workspaces.iter()
                        .find(|ws| ws.id == workspace_id).map(|ws| ws.host_id.clone()));
                    if !host_ids.is_empty() {
                        let i = host_ids.iter().position(|h| Some(h) == current.as_ref()).unwrap_or(0);
                        self.session_form_host = Some(host_ids[(i + 1) % host_ids.len()].clone());
                    }
                    match &mut self.input_mode {
                        InputMode::NewTerminalSession { seed_from, resume_from, .. } => {
                            *seed_from = None; *resume_from = None;
                        }
                        InputMode::WorkflowLaunchConfirm { slots, .. } => {
                            for slot in slots {
                                slot.options.retain(|option| matches!(option, WorkflowSlotSource::New(_)));
                                slot.option_index = 0;
                            }
                        }
                        _ => {}
                    }
                    return true;
                }
            }
        }
        if !self.refresh_session_settings_indices() {
            return true;
        }
        // Section ids for the workspace settings picker.
        let section_ids: Vec<String> = self.section_ids();
        let report_tasks = if matches!(self.input_mode, InputMode::NewSession { .. }) {
            self.reports_to_choices()
        } else {
            Vec::new()
        };
        let previous_parent = self.new_session_reports_to.parent_task_id().map(str::to_owned);
        let host = match &self.input_mode {
            InputMode::NewSession { host_id, .. } => Some(host_id),
            InputMode::NewTerminalSession { workspace_id, .. } => self.form_host(workspace_id),
            _ => None,
        };
        let ctx = InputCtx {
            repo_urls: &urls, host_ids: &host_ids, section_ids: &section_ids,
            antigravity: host.is_some_and(|h| self.antigravity_hosts.contains(h)),
        };
        let outcome = match &mut self.input_mode {
            InputMode::WorktreeCleanup(menu) => match event {
                CrosstermEvent::Key(key) => menu.key(*key),
                _ => InputOutcome::Consumed,
            },
            InputMode::ForkSession(form) => match event {
                CrosstermEvent::Key(key) => form.key(*key),
                _ => InputOutcome::Consumed,
            },
            InputMode::Handoff(form) => match event {
                CrosstermEvent::Key(key) => form.key(*key),
                _ => InputOutcome::Consumed,
            },
            InputMode::ContinuousControl(menu) => match event {
                CrosstermEvent::Key(key) => menu.key(*key),
                _ => InputOutcome::Consumed,
            },
            InputMode::Normal => InputOutcome::Ignored,
            InputMode::NewSession {
                engine,
                label_text,
                branch_text,
                idle_timeout_text,
                repo_url,
                seed_from,
                host_id,
                active_field,
            } => handle_new_session(
                NewSessionMut {
                    engine,
                    label_text,
                    branch_text,
                    idle_timeout_text,
                    repo_url,
                    seed_from,
                    host_id,
                    active_field,
                    reports_to: &mut self.new_session_reports_to,
                    picker: &mut self.new_session_picker,
                    report_tasks: &report_tasks,
                    model: &mut self.form_model,
                },
                ctx,
                event,
            ),
            InputMode::NewTerminalSession {
                workspace_id,
                session_type,
                task_id,
                seed_from,
                resume_from,
                active_field,
            } => handle_new_terminal_session(
                NewTerminalSessionMut {
                    workspace_id: workspace_id.as_str(),
                    session_type,
                    task_id,
                    seed_from,
                    resume_from,
                    active_field,
                    model: &mut self.form_model,
                },
                ctx,
                event,
            ),
            InputMode::SessionSettings {
                ws_index,
                session_index,
                session_uid: _,
                session_host: _,
                name,
                idle_timeout,
                burst_threshold,
                hidden,
                notify_on_idle,
                global_perms,
                color,
                seeded_from_snapshot: _,
                transcript_id: _,
                session_type,
                member_section,
                active_field,
            } => {
                let editable = member_section.as_ref().is_some_and(|m| m.editable);
                match event {
                    CrosstermEvent::Key(key) if editable && key.code == KeyCode::Tab && *active_field == 7 => {
                        *active_field = 8; InputOutcome::Consumed
                    }
                    CrosstermEvent::Key(key) if editable && key.code == KeyCode::BackTab && *active_field == 0 => {
                        *active_field = 8; InputOutcome::Consumed
                    }
                    CrosstermEvent::Key(key) if editable && *active_field == 8 && matches!(key.code, KeyCode::Tab | KeyCode::BackTab) => {
                        *active_field = if key.code == KeyCode::Tab { 0 } else { 7 }; InputOutcome::Consumed
                    }
                    CrosstermEvent::Key(key) if editable && *active_field == 8 && matches!(key.code, KeyCode::Left | KeyCode::Right) => {
                        if let Some(member) = member_section.as_mut() {
                            member.choice = super::sections::cycle_section_choice(member.choice.as_deref(), &section_ids, key.code == KeyCode::Right);
                        }
                        InputOutcome::Consumed
                    }
                    _ => {
                    let mut outcome = handle_session_settings(SessionSettingsMut {
                    is_shell: session_type.as_str() == "bash",
                    ws_index: *ws_index,
                    session_index: *session_index,
                    name,
                    idle_timeout,
                    burst_threshold,
                    hidden,
                    notify_on_idle,
                    global_perms,
                    color,
                    active_field,
                    }, ctx, event);
                    if let InputOutcome::Submit(SubmitAction::SaveSessionSettings { member_section: target, .. }) = &mut outcome {
                        *target = member_section.as_ref().filter(|m| m.editable).map(|m| (m.member_id.clone(), m.choice.clone()));
                    }
                    outcome
                    }
                }
            },
            InputMode::WorkspaceSettings {
                workspace_id,
                name,
                color,
                pinned,
                section,
                anchor,
                anchor_choices,
                tasks,
                task_at,
                active_field,
            } => handle_workspace_settings(
                WorkspaceSettingsMut {
                    anchor,
                    anchor_choices,
                    workspace_id: workspace_id.as_str(),
                    name,
                    color,
                    pinned,
                    section,
                    tasks,
                    task_at,
                    active_field,
                },
                ctx,
                event,
            ),
            InputMode::SectionSettings { section_id, name, color, active_field } => {
                handle_section_settings(
                    SectionSettingsMut {
                        section_id: section_id.as_deref(),
                        name,
                        color,
                        active_field,
                    },
                    ctx,
                    event,
                )
            }
            InputMode::SaveSnapshot {
                workspace_id,
                session_uid,
                name_text,
                description_text,
                active_field,
                error,
            } => handle_save_snapshot(
                SaveSnapshotMut {
                    workspace_id: workspace_id.as_str(),
                    session_uid: session_uid.as_str(),
                    name_text,
                    description_text,
                    active_field,
                    error,
                },
                ctx,
                event,
            ),
            InputMode::SnapshotCatalog {
                snapshots,
                selected,
                mode,
                picker_target,
                status_msg,
            } => handle_snapshot_catalog(
                SnapshotCatalogMut {
                    store: &self.snapshot_store,
                    snapshots,
                    selected,
                    mode,
                    picker_target: picker_target.as_ref(),
                    status_msg,
                },
                ctx,
                event,
            ),
            InputMode::WorkflowLaunchConfirm {
                ws_id,
                workflow_name,
                slots,
                active_slot,
                goal,
                cursor_task_id,
            } => handle_workflow_launch_confirm(
                WorkflowLaunchConfirmMut {
                    ws_id: ws_id.as_str(),
                    workflow_name: workflow_name.as_str(),
                    slots,
                    active_slot,
                    goal,
                    cursor_task_id: cursor_task_id.as_deref(),
                },
                ctx,
                event,
            ),
            InputMode::WorkflowPicker {
                ws_id,
                focused_si,
                names,
                selected,
                cursor_task_id,
            } => handle_workflow_picker(
                WorkflowPickerMut {
                    ws_id: ws_id.as_str(),
                    focused_si: *focused_si,
                    names,
                    selected,
                    cursor_task_id: cursor_task_id.as_deref(),
                },
                ctx,
                event,
            ),
            InputMode::WorkflowHistory { run_id: _ } => {
                handle_workflow_history(ctx, event)
            }
            InputMode::PastWorkspacePicker { candidates, query, selected } => {
                handle_past_workspace_picker(
                    candidates,
                    query,
                    selected,
                    ctx,
                    event,
                )
            }
            InputMode::SessionPalette { candidates, query, selected } => {
                handle_session_palette(
                    candidates,
                    query,
                    selected,
                    ctx,
                    event,
                )
            }
            InputMode::SidebarSearch { query } => handle_sidebar_search(query, event),
            InputMode::TaskPeek { scroll, max_scroll, .. } => {
                handle_task_peek(scroll, *max_scroll, event)
            }
            InputMode::Confirm { action, .. } => {
                handle_confirm(action, ctx, event)
            }
            InputMode::TranscriptPicker { candidates, selected, .. } => {
                handle_transcript_picker(
                    candidates,
                    selected,
                    ctx,
                    event,
                )
            }
        };
        if let InputMode::NewSession { engine, .. } = &self.input_mode {
            let parent = self.new_session_reports_to.parent_task_id().map(str::to_owned);
            if parent != previous_parent {
                use cm_daemon::models::Setting;
                let models = parent.as_deref().map(|p| self.task_defaults(p, Setting::Model)).unwrap_or_default();
                let efforts = parent.as_deref().map(|p| self.task_defaults(p, Setting::Effort)).unwrap_or_default();
                let complete = parent.as_deref().map(|p| self.planning.task_chain_complete(p));
                self.form_model.set_task_defaults(engine.as_session_type(), models, efforts, complete);
            }
        }
        self.apply_input_outcome(outcome)
    }

    /// Apply a handler's outcome to App state. Returns whether the event
    /// was consumed by an input modal (matches the legacy `bool` return
    /// of `handle_input_event` — `false` means "fall through to terminal/
    /// app keybindings", which only happens in `InputMode::Normal`).
    fn apply_input_outcome(&mut self, outcome: InputOutcome) -> bool {
        match outcome {
            InputOutcome::Ignored => false,
            InputOutcome::Consumed => true,
            InputOutcome::Cancel => {
                // If the cancelled modal was a snapshot picker invoked
                // from a parent form, re-open the form with seed_from
                // unchanged (None on first open). Otherwise the user's
                // form input would be silently lost on a picker Esc.
                let old = std::mem::replace(&mut self.input_mode, InputMode::Normal);
                match old {
                    InputMode::SnapshotCatalog {
                        picker_target: Some(target),
                        ..
                    } => self.reopen_form_from_picker(target, None),
                    // proper-resume: a cancelled transcript picker opened
                    // from the A-s form returns to the form unchanged.
                    InputMode::TranscriptPicker {
                        target: target @ TranscriptPickTarget::NewTerminalSession { .. },
                        ..
                    } => {
                        self.input_mode = rebuild_form_from_transcript_pick(target, None);
                    }
                    _ => {}
                }
                true
            }
            InputOutcome::Submit(action) => {
                // Special case: picker-mode SnapshotPicked submission
                // returns to the parent form with seed_from set to the
                // chosen name. Other submits (and a no-target catalog)
                // go through the normal path.
                let old = std::mem::replace(&mut self.input_mode, InputMode::Normal);
                if let InputMode::ForkSession(form) = old {
                    if matches!(action, SubmitAction::ForkSession) {
                        self.submit_fork(form);
                    }
                    return true;
                }
                if let InputMode::Handoff(form) = old {
                    if matches!(action, SubmitAction::Handoff) {
                        self.submit_handoff(form);
                    }
                    return true;
                }
                if let InputMode::WorktreeCleanup(menu) = old {
                    if matches!(action, SubmitAction::CompleteWithCleanup) { self.complete_with_cleanup(menu); }
                    return true;
                }
                if let InputMode::SnapshotCatalog {
                    picker_target: Some(target),
                    ..
                } = old
                {
                    if let SubmitAction::SnapshotPicked { name } = action {
                        self.reopen_form_from_picker(target, Some(name));
                        return true;
                    }
                    // Some other submit emerged from picker mode
                    // (shouldn't happen given the catalog handler, but
                    // safe-fall back to reopening the form unchanged).
                    self.reopen_form_from_picker(target, None);
                    return true;
                }
                // proper-resume: a transcript pick lands per its target.
                if let InputMode::TranscriptPicker { target, .. } = old {
                    match (action, target) {
                        (
                            SubmitAction::TranscriptPicked { id },
                            TranscriptPickTarget::BindSession { workspace_id, session_uid, host },
                        ) => {
                            self.bind_session_transcript(&workspace_id, &host, &session_uid, &id);
                        }
                        (SubmitAction::TranscriptPicked { id }, target) => {
                            self.input_mode = rebuild_form_from_transcript_pick(target, Some(id));
                        }
                        (_, target @ TranscriptPickTarget::NewTerminalSession { .. }) => {
                            self.input_mode = rebuild_form_from_transcript_pick(target, None);
                        }
                        (_, TranscriptPickTarget::BindSession { .. }) => {}
                    }
                    return true;
                }
                self.apply_submit_action(action);
                true
            }
            InputOutcome::Status(msg) => {
                // Inline validation: keep the form open, just surface the
                // message in the status bar.
                self.set_status_msg(&msg);
                true
            }
        }
    }

    /// Restore the parent form that opened the snapshot picker.
    fn reopen_form_from_picker(
        &mut self,
        target: PickerTarget,
        name: Option<String>,
    ) {
        self.input_mode = rebuild_form_from_picker(target, name);
    }

    /// Apply one task's changes from the A-e workspace form.
    fn save_task_settings(&mut self, task: TaskSettingsSave) {
        let TaskSettingsSave { task_id, name, lead, models, efforts } = task;
        // Each changed default goes through `POST /tasks/{id}/model`,
        // which touches only `metadata.models.<engine>` (or
        // `metadata.efforts.<engine>`).
        use cm_daemon::models::Setting;
        let changed = models
            .into_iter()
            .map(|c| (Setting::Model, c))
            .chain(efforts.into_iter().map(|c| (Setting::Effort, c)));
        for (setting, (engine, value)) in changed {
            self.backend.set_task_default(task_id.clone(), engine, setting, value);
        }
        // The lead pin goes through its own endpoint, which changes only
        // that metadata key. Applied locally at once so the ★ moves now;
        // the API row confirms it.
        if let Some(pin) = lead {
            let previous = self.set_local_lead_pin(&task_id, pin.clone());
            self.backend.set_task_lead(task_id.clone(), pin, previous);
        }
        if let Some(name) = name {
            if let Some(entry) = self
                .tasks
                .iter_mut()
                .find(|t| t.task_id.as_deref() == Some(task_id.as_str()))
            {
                entry.name = name.clone();
            }
            let mut fields = HashMap::new();
            fields.insert("name".to_string(), serde_json::Value::String(name));
            self.backend.update_plan_task(task_id, fields);
        }
    }

    pub(super) fn apply_submit_action(&mut self, action: SubmitAction) {
        match action {
            SubmitAction::None => {}
            SubmitAction::CreateReportingWorkspace {
                engine,
                repo_url,
                label,
                branch,
                in_place,
                host_id,
                parent,
                model, effort,
            } => {
                self.create_reporting_workspace(
                    engine, &repo_url, &label, branch, in_place, host_id, parent, model, effort,
                );
            }
            SubmitAction::CreateLocalSession {
                engine,
                repo_url,
                label,
                branch,
                idle_timeout_secs,
                seed_from,
                in_place,
                host_id,
                model, effort,
            } => {
                self.create_local_session(
                    &host_id,
                    &repo_url,
                    &label,
                    engine,
                    branch.as_deref(),
                    idle_timeout_secs,
                    seed_from.as_deref(),
                    in_place,
                    model.as_deref(), effort.as_deref(),
                );
            }
            SubmitAction::SpawnSessionOnWorkspace {
                workspace_id,
                session_type,
                task_id,
                seed_from,
                resume_from,
                model, effort,
            } => {
                if let Some(host) = self.alternate_form_host(&workspace_id) {
                    self.new_workspace_on_host(&workspace_id, &host, &session_type, seed_from.as_deref(), None, model.as_deref(), effort.as_deref());
                    return;
                }
                self.spawn_session_on_workspace(
                    &workspace_id,
                    &session_type,
                    task_id,
                    seed_from.as_deref(),
                    resume_from.as_deref(),
                    model.as_deref(), effort.as_deref(),
                );
            }
            SubmitAction::OpenSnapshotPickerForNewSession {
                engine,
                label_text,
                branch_text,
                idle_timeout_text,
                repo_url,
                existing_seed_from,
                host_id,
            } => {
                self.open_snapshot_catalog(Some(PickerTarget::NewSession {
                    engine,
                    label_text,
                    branch_text,
                    idle_timeout_text,
                    repo_url,
                    existing_seed_from,
                    host_id,
                }));
            }
            SubmitAction::OpenSnapshotPickerForNewTerminalSession {
                workspace_id,
                session_type,
                task_id,
                existing_seed_from,
                existing_resume_from,
            } => {
                self.open_snapshot_catalog(Some(
                    PickerTarget::NewTerminalSession {
                        workspace_id,
                        session_type,
                        task_id,
                        existing_seed_from,
                        existing_resume_from,
                    },
                ));
            }
            SubmitAction::OpenTranscriptPickerForNewTerminalSession {
                workspace_id,
                session_type,
                task_id,
                existing_seed_from,
                existing_resume_from,
            } => {
                self.open_transcript_picker(TranscriptPickTarget::NewTerminalSession {
                    workspace_id,
                    session_type,
                    task_id,
                    existing_seed_from,
                    existing_resume_from,
                });
            }
            SubmitAction::OpenTranscriptPickerForSession { ws_index, session_index } => {
                self.open_transcript_picker_for_session(ws_index, session_index);
            }
            SubmitAction::TranscriptPicked { .. } => {
                // Only meaningful paired with a `TranscriptPicker` target
                // (handled in `apply_input_outcome`).
            }
            SubmitAction::SaveSessionSettings {
                ws_index,
                session_index,
                name,
                idle_timeout,
                burst_threshold,
                hidden,
                notify_on_idle,
                global_perms,
                color,
                member_section,
            } => {
                // Apply the plain fields in place, and capture the uid +
                // the grant the operator asked for. The grant has to
                // round-trip to the daemon (its Session-caller auth keys
                // off the DaemonSession flag), so it can't be set by a
                // local field assignment alone — and it is pushed on
                // EVERY save, not only when it differs from the TUI's
                // own cached flag: the TUI row and the daemon registry
                // can drift (the A-R respawn dropped the daemon-side
                // grant while the row kept `true`), and gating on the
                // stale local value made the operator's re-grant a
                // silent no-op (the 2026-08-21 planning-session
                // incident). The RPC is idempotent.
                let messaging_enrolled = match self.rename_messaging_settings(ws_index, session_index, &name) {
                    Ok(enrolled) => enrolled,
                    Err(e) => { self.set_status_msg(&e); return; }
                };
                let mut perms_push = None;
                let mut edited_session = None;
                if let Some(ws) = self.workspaces.get_mut(ws_index) {
                    if let Some(ts) = ws.sessions.get_mut(session_index) {
                        if !messaging_enrolled && !name.trim().is_empty() {
                            ts.label = name;
                        }
                        ts.idle_timeout_secs = idle_timeout;
                        ts.burst_threshold = burst_threshold;
                        ts.hidden = hidden;
                        ts.notify_on_idle = notify_on_idle;
                        ts.color = color;
                        // An explicit A-e save is the operator's decision,
                        // even when the daemon could not report preferences.
                        self.unknown_session_preferences.remove(&(ts.host_id.clone(), ts.uid.clone()));
                        self.conflicted_session_preferences.remove(&(ts.host_id.clone(), ts.uid.clone()));
                        edited_session = Some((ts.host_id.clone(), ts.uid.clone()));
                        let local_changed = ts.global_perms != global_perms;
                        perms_push = Some((ts.host_id.clone(), ts.uid.clone(), global_perms, local_changed));
                    }
                }
                if let Some((host, uid)) = edited_session {
                    self.remove_skipped_session(&host, &uid);
                }
                if let Some((member, choice)) = member_section {
                    match choice {
                        Some(section) => { self.member_sections.insert(member, section); }
                        None => { self.member_sections.remove(&member); }
                    }
                }
                self.save_session_manifest();
                match perms_push {
                    Some((host, uid, value, local_changed)) => {
                        self.set_session_global_perms(&host, &uid, value, local_changed);
                    }
                    None => self.set_status_msg("Settings saved"),
                }
            }
            SubmitAction::SaveWorkspaceSettings { workspace_id, name, color, pinned, section, anchor, tasks } => {
                if let Some(wi) = self.workspaces.iter().position(|ws| ws.id == workspace_id) {
                    if self.saved_display_anchor_choice(wi) != anchor {
                        self.set_display_anchor_choice(&workspace_id, anchor.as_deref());
                    }
                }
                let mut pinned_changed = false;
                if self.workspaces.iter().any(|w| w.id == workspace_id) {
                    // Sidecar map, not a Workspace field — write it before
                    // the save below so one manifest write carries both.
                    self.fallback_only_workspace_sections.remove(&workspace_id);
                    self.pending_member_sections.remove(&workspace_id);
                    match section {
                        Some(sid) => { self.workspace_sections.insert(workspace_id.clone(), sid); }
                        None => { self.workspace_sections.remove(&workspace_id); }
                    }
                }
                if let Some(ws) = self.workspaces.iter_mut().find(|w| w.id == workspace_id) {
                    // An emptied name keeps the old one (matches the old
                    // rename-only behavior); color/pinned always apply.
                    if !name.is_empty() && name != ws.name {
                        // Renaming claims an adopted wrapper as a user workspace.
                        self.auto_close_workspaces.remove(&workspace_id);
                        ws.name = name;
                    }
                    ws.color = color;
                    if ws.pinned != pinned {
                        ws.pinned = pinned;
                        pinned_changed = true;
                    }
                }
                // The colour lives on the workspace now: drop the legacy
                // task colours it replaces (the form prefilled from them).
                // Another workspace showing the same task (a shared task on
                // two hosts) keeps that colour as its own.
                if let Some(wi) = self.workspaces.iter().position(|w| w.id == workspace_id) {
                    for t in self.workspace_tasks(wi) {
                        let Some(c) = self.task_colors.remove(&t) else { continue };
                        let others: Vec<usize> = (0..self.workspaces.len())
                            .filter(|&wj| wj != wi && self.workspaces[wj].color.is_none())
                            .filter(|&wj| self.workspace_tasks(wj).contains(&t))
                            .collect();
                        for wj in others {
                            self.workspaces[wj].color = Some(c.clone());
                        }
                    }
                }
                if pinned_changed {
                    self.resort_workspaces_for_pin();
                }
                self.save_session_manifest();
                for task in tasks {
                    self.save_task_settings(task);
                }
                self.set_status_msg("Workspace settings saved");
            }
            SubmitAction::SaveSnapshot {
                workspace_id,
                session_uid,
                name,
                description,
            } => {
                self.handle_save_snapshot_submit(
                    workspace_id,
                    session_uid,
                    name,
                    description,
                );
            }
            SubmitAction::SnapshotPicked { name } => {
                // Picker-mode result. Chunk 4 never opens the catalog in
                // picker mode; chunk 5 will wire this to the seed-from
                // field on the new-session form. For now we just toast so
                // the variant has somewhere to land if a misbehaving caller
                // emits it.
                let _ = name;
            }
            SubmitAction::EnterWorkflowLaunchConfirm {
                ws_id,
                focused_si,
                workflow_name,
                cursor_task_id,
            } => {
                self.enter_workflow_launch_confirm(
                    ws_id,
                    focused_si,
                    workflow_name,
                    cursor_task_id,
                );
            }
            SubmitAction::LaunchWorkflow {
                ws_id,
                workflow_name,
                slots,
                goal,
                cursor_task_id,
            } => {
                if let Some(host) = self.alternate_form_host(&ws_id) {
                    let launch: Box<dyn FnOnce(&mut App, String) + Send> = Box::new(move |app, new_id| {
                        app.launch_workflow_via_daemon(&new_id, &workflow_name, &slots, goal, None);
                    });
                    self.new_workspace_on_host(&ws_id, &host, "bash", None, Some(launch), None, None);
                    return;
                }

                // migrate-tui-local Issue G: UI A-f launches now
                // carry the cursor's task scope (captured at
                // observation time in `open_workflow_launch` per
                // Issue I). When the cursor was on a tasked
                // session or workspace row, the daemon records
                // the participant's task_id at spawn time —
                // matching the MCP-launched path. When the
                // cursor was workspace-scope (no task), this is
                // None and the controller's existing-slot
                // inheritance fallback still applies (Issue I
                // completes the Issue G threading for the UI
                // path).
                // Phase 4 §D/§E: A-f launches through the daemon's
                // `start_workflow` RPC (same path as the MCP tool). The daemon
                // spawns the participants, writes state.json, and drives the run
                // headlessly; the TUI observes it via `workflow_watch` /
                // `manifest.watch`. The TUI no longer spawns or drives locally.
                self.launch_workflow_via_daemon(
                    &ws_id,
                    &workflow_name,
                    &slots,
                    goal,
                    cursor_task_id,
                );
            }
            SubmitAction::CompleteWithCleanup => {}, // handled with the captured completion menu
            SubmitAction::ForkSession => {}, // handled with the captured fork form
            SubmitAction::Handoff => {}, // handled with the captured handoff form
            SubmitAction::MarkActiveDone => self.mark_active_done(),
            SubmitAction::DeleteActive => self.delete_active(),
            SubmitAction::SaveSection { section_id, name, color } => match section_id {
                Some(id) => {
                    self.update_section(&id, &name, color);
                    self.set_status_msg("Section saved");
                }
                None => {
                    self.create_section(&name, color);
                    self.set_status_msg(
                        "Section created — A-e on a workspace/task to add it, A-n creates inside",
                    );
                }
            },
            SubmitAction::DeleteSection { section_id } => {
                self.delete_section(&section_id);
                self.set_status_msg("Section deleted — its workspaces are loose now");
            }
            SubmitAction::StopWorkflow { run_id } => self.stop_workflow_run(&run_id),
            SubmitAction::ReopenPastWorkspace { ws_id } => {
                self.unarchive_workspace(&ws_id);
                self.reopen_workspace_by_id(&ws_id);
            }
            SubmitAction::CloseAfterLastAgent { ws_id } => {
                self.check_and_close_workspace(&ws_id, lifecycle::LastAgentClose::Owner);
            }
            SubmitAction::CloseBashOnlyWorkspaces { ws_ids } => {
                for ws_id in ws_ids {
                    self.check_and_close_workspace(&ws_id, lifecycle::LastAgentClose::Owner);
                }
            }
            SubmitAction::RestoreTombstones { ws_id } => {
                self.restore_tombstones_for_workspace(&ws_id);
            }
            SubmitAction::RotateTranscript { uid, host } => self.rotate_session(&host, &uid),
            SubmitAction::BackgroundRecovery { uid, host, identity, prompt } => self.start_background_recovery(uid, host, identity, prompt),
            SubmitAction::ReconcileBackground { uid, host, identity, prompt } => self.start_background_reconcile(uid, host, identity, prompt),
            SubmitAction::PaletteJump { target } => {
                self.apply_palette_jump(target);
            }
            SubmitAction::SetSidebarFilter { query } => {
                if query.trim().is_empty() {
                    self.clear_sidebar_filter();
                } else {
                    self.sidebar_filter = Some(query.trim().to_string());
                    self.sidebar_filter_dim = false;
                    self.sidebar_filter_tick();
                }
                // Owner 12-07: A-/ hides non-matching rows in every sub-view (the dim
                // variant from efca1d14 left the cursor cycling through dimmed rows).
                self.clamp_cursor();
                self.set_status_msg(match self.sidebar_filter.as_deref() {
                    Some(q) => format!("Sidebar filter: {q}  (A-/ clears)"),
                    None => "Sidebar filter cleared".to_string(),
                }.as_str());
            }
        }
    }
}

#[cfg(test)]
mod sidebar_fold_tests {
    use super::*;
    use crate::app::org_model::fixtures::{member, owner, snapshot, team};
    use crate::app::sections::layout_tests::{bare_ws, test_app};
    use crossterm::event::{Event, KeyEvent};

    fn shared_checkout() -> App {
        let mut app = test_app();
        app.sidebar_view = SidebarView::Task;
        app.workspaces = vec![bare_ws("shared")];
        app.workspaces[0].host_id = cm_daemon::host_id::HostId::new("h1");
        for (uid, spawner) in [("lead", None), ("assistant", Some("lead"))] {
            let pty = crate::session::Session::new(
                "/bin/true", &[], 80, 24, None, HashMap::new(), None,
            ).unwrap();
            let mut ts = super::super::model::make_simple_session_with_uid(
                uid.into(), uid, "codex", pty, None,
            );
            ts.host_id = cm_daemon::host_id::HostId::new("h1");
            ts.managed_by_uid = spawner.map(str::to_owned);
            ts.session.exited = false;
            app.workspaces[0].sessions.push(ts);
        }
        let mut lead = member("lead-member", "Lead", Some("mem-owner"), None, Some("lead"));
        lead["assistants"] = serde_json::json!([
            {"daemon_id":"d1", "session_uid":"assistant", "acting_as":"assistant"}
        ]);
        let mut org = snapshot(1, vec![owner(), lead], vec![]);
        org["host_daemons"] = serde_json::json!({"h1":"d1"});
        app.org.accept(org);
        app.sections = vec![SidebarSection { id: "work".into(), name: "Work".into(), ..Default::default() }];
        app.workspace_sections.insert("shared".into(), "work".into());
        app.member_sections.insert("lead-member".into(), "work".into());
        app.cursor = Cursor::Session(0, 0);
        app
    }

    fn space(app: &mut App, modifiers: KeyModifiers) -> bool {
        app.handle_event(&Event::Key(KeyEvent::new(KeyCode::Char(' '), modifiers)))
    }

    fn nested_checkouts() -> App {
        let mut app = shared_checkout();
        let mut child = bare_ws("child");
        child.host_id = app.workspaces[0].host_id.clone();
        child.sessions = app.workspaces[0].sessions.split_off(1);
        app.workspaces.push(child);
        assert!(app.task_tree_unfolded().foldable.contains(&0));
        app
    }

    fn assert_cursor_visible(app: &App) {
        assert!(app.sidebar_cursor_index(&app.visual_items()).is_some(), "hidden cursor: {:?}", app.cursor);
    }

    #[test]
    fn alt_space_shared_checkout_folds_a_container() {
        let mut app = shared_checkout();
        assert!(space(&mut app, KeyModifiers::ALT));
        assert!(
            !app.folded_org.is_empty() || !app.folded_workspaces.is_empty() || app.sections[0].folded,
            "Alt+Space must fold a container even when lead and assistant share one workspace",
        );
        assert!(app.sections[0].folded);
        assert_eq!(app.cursor, Cursor::Section("work".into()));
        assert_cursor_visible(&app);
        assert!(!app.visual_items().contains(&VisualItem::Session(0, 0)));
        assert!(space(&mut app, KeyModifiers::ALT));
        assert!(!app.sections[0].folded);
        assert!(app.visual_items().contains(&VisualItem::Session(0, 1)));
    }

    #[test]
    fn alt_space_workspace_subtasks_take_priority_over_section() {
        let mut app = nested_checkouts();
        assert!(space(&mut app, KeyModifiers::ALT));
        assert!(app.folded_workspaces.contains("shared"));
        assert!(!app.sections[0].folded);
        assert_eq!(app.cursor, Cursor::Workspace(0));
        assert_cursor_visible(&app);
        assert!(!app.visual_items().contains(&VisualItem::Session(1, 0)));
        assert!(app.visual_items().contains(&VisualItem::Session(0, 0)));
        assert!(!app.reveal_cursor(), "drawing must not undo the collapse");
        assert!(space(&mut app, KeyModifiers::ALT));
        assert!(app.visual_items().contains(&VisualItem::Session(1, 0)));
    }

    #[test]
    fn alt_space_nested_leaf_collapses_its_parent_and_selects_visible_header() {
        let mut app = nested_checkouts();
        app.cursor = Cursor::Session(1, 0);
        assert!(space(&mut app, KeyModifiers::ALT));
        assert_eq!(app.cursor, Cursor::Workspace(0));
        assert!(app.folded_workspaces.contains("shared"));
        assert!(!app.visual_items().contains(&VisualItem::Session(1, 0)));
        assert_cursor_visible(&app);
        assert!(!app.reveal_cursor());
    }

    #[test]
    fn alt_space_headers_match_plain_space_and_enter() {
        let division = DivisionKey { id: "legacy-division".into(), section: Some("work".into()) };
        for cursor in [Cursor::Section("work".into()), Cursor::Workspace(0),
            Cursor::Division(division.clone()), Cursor::Org("member:lead-member".into()),
            Cursor::Backtest(BacktestCursor::Group), Cursor::Backtest(BacktestCursor::Fleet("fleet".into()))]
        {
            for (code, modifiers) in [(KeyCode::Char(' '), KeyModifiers::ALT),
                (KeyCode::Char(' '), KeyModifiers::empty()), (KeyCode::Enter, KeyModifiers::empty())]
            {
                let mut app = nested_checkouts();
                app.cursor = cursor.clone();
                let event = Event::Key(KeyEvent::new(code, modifiers));
                for folded in [true, false] {
                    assert!(app.handle_event(&event), "{cursor:?} {event:?}");
                    let actual = match &cursor {
                        Cursor::Section(_) => app.sections[0].folded,
                        Cursor::Workspace(_) => app.folded_workspaces.contains("shared"),
                        Cursor::Division(key) => app.folded_divisions.contains(&key.fold_key()),
                        Cursor::Org(key) => app.folded_org.contains(key),
                        Cursor::Backtest(BacktestCursor::Group) => app.backtests_folded,
                        Cursor::Backtest(BacktestCursor::Fleet(stem)) => app.backtest_unfolded_fleets.contains(stem),
                        _ => unreachable!(),
                    };
                    assert_eq!(actual, folded, "{cursor:?} {event:?}");
                }
            }
        }
    }

    #[test]
    fn alt_space_session_uses_its_org_container_in_both_tree_and_team_views() {
        for view in [SidebarView::Task, SidebarView::Team] {
            let mut app = shared_checkout();
            let snap = app.org.snapshot.as_mut().unwrap();
            snap.members.iter_mut().find(|m| m.id == "lead-member").unwrap().primary_team_id = Some("group".into());
            snap.teams.push(serde_json::from_value(team("group", "Group", None, Some("lead-member"), &[])).unwrap());
            app.sidebar_view = view.clone();
            let key = if view == SidebarView::Task {
                app.visual_items().iter().find_map(|r| match r {
                    VisualItem::OrgHeader { key, .. } => Some(key.clone()), _ => None,
                }).unwrap()
            } else { "member:lead-member".into() };
            assert!(space(&mut app, KeyModifiers::ALT));
            assert_eq!(app.cursor, Cursor::Org(key.clone()));
            assert!(app.folded_org.contains(&key));
            assert!(!app.sections[0].folded);
            assert_cursor_visible(&app);
            assert!(!app.visual_items().contains(&VisualItem::Session(0, 0)));
        }
    }

    #[test]
    fn alt_space_continuous_session_falls_back_to_its_section() {
        let mut app = shared_checkout();
        let snap = app.org.snapshot.as_mut().unwrap();
        snap.members.iter_mut().find(|m| m.id == "lead-member").unwrap().primary_team_id = Some("continuous".into());
        let mut t = team("continuous", "Continuous", None, Some("lead-member"), &[]);
        t["continuous"] = serde_json::json!({"lead_member_id":"lead-member"});
        snap.teams.push(serde_json::from_value(t).unwrap());
        assert!(app.visual_items().contains(&VisualItem::ContinuousTeamSession(0, 0)));
        assert!(space(&mut app, KeyModifiers::ALT));
        assert_eq!(app.cursor, Cursor::Section("work".into()));
        assert!(app.sections[0].folded);
        assert_cursor_visible(&app);
    }

    #[test]
    fn alt_space_filtered_session_keeps_collapse_header_visible() {
        let mut app = shared_checkout();
        app.sidebar_filter = Some("assistant".into());
        app.cursor = Cursor::Session(0, 1);
        assert!(space(&mut app, KeyModifiers::ALT));
        assert_eq!(app.cursor, Cursor::Section("work".into()));
        assert!(app.sidebar_filter.is_none());
        assert_cursor_visible(&app);
    }

    #[test]
    fn alt_space_backtest_runs_collapse_their_fleet_or_group() {
        use crate::app::backtests::{BacktestRow, BacktestState};
        for fleet in [true, false] {
            let mut app = shared_checkout();
            for i in 0..if fleet { 2 } else { 1 } {
                app.backtest_rows.push(BacktestRow {
                    task_id: format!("run-{i}"), label: format!("fleet-{i}"), branch: String::new(),
                    state: BacktestState::Queued, run_key: None, filer: None, launched_ms: None,
                    blocked_ms: None, first_seen_terminal: None, running_since: None,
                });
            }
            app.backtest_unfolded_fleets.insert("fleet".into());
            app.cursor = Cursor::Backtest(BacktestCursor::Run("run-0".into()));
            assert_cursor_visible(&app);
            assert!(space(&mut app, KeyModifiers::ALT));
            assert_eq!(app.cursor, Cursor::Backtest(if fleet {
                BacktestCursor::Fleet("fleet".into())
            } else { BacktestCursor::Group }));
            assert!(!app.visual_items().iter().any(|r| matches!(r, VisualItem::BacktestRun { .. })));
            assert_cursor_visible(&app);
            assert!(space(&mut app, KeyModifiers::ALT));
            assert!(app.visual_items().iter().any(|r| matches!(r, VisualItem::BacktestRun { .. })));
        }
    }

    #[test]
    fn clearing_filter_keeps_each_backtest_cursor_visible() {
        use crate::app::backtests::{BacktestRow, BacktestState};
        for cursor in [Cursor::Backtest(BacktestCursor::Group), Cursor::Backtest(BacktestCursor::Fleet("fleet".into())), Cursor::Backtest(BacktestCursor::Run("run-0".into()))] {
            let mut app = shared_checkout();
            for i in 0..2 {
                app.backtest_rows.push(BacktestRow {
                    task_id: format!("run-{i}"), label: format!("fleet-{i}"), branch: String::new(),
                    state: BacktestState::Queued, run_key: None, filer: None, launched_ms: None,
                    blocked_ms: None, first_seen_terminal: None, running_since: None,
                });
            }
            app.cursor = cursor.clone();
            app.backtests_folded = true;
            app.sidebar_filter = Some("fleet".into());
            app.clear_sidebar_filter();
            assert_eq!(app.cursor, cursor);
            assert_cursor_visible(&app);
        }
    }

    #[test]
    fn plain_space_session_writes_without_folding_and_alt_space_without_container_does_not_write() {
        let mut app = shared_checkout();
        assert!(app.workspaces[0].sessions[0].last_write_at.is_none());
        assert!(space(&mut app, KeyModifiers::empty()));
        assert!(app.workspaces[0].sessions[0].last_write_at.is_some());
        assert!(!app.sections[0].folded);
        assert_eq!(app.cursor, Cursor::Session(0, 0));
        app.sections.clear();
        app.workspaces[0].sessions[0].last_write_at = None;
        assert!(space(&mut app, KeyModifiers::ALT));
        assert!(app.workspaces[0].sessions[0].last_write_at.is_none());
        assert_eq!(app.cursor, Cursor::Session(0, 0));
    }
}

#[cfg(test)]
mod yank_clipboard_tests {
    //! A-' yank: the OSC 52 encoder, the base64-safe truncation, and the
    //! last-assistant-message extraction against a fixture transcript.

    use super::*;
    use std::collections::HashMap;

    // ── osc52_sequence: input → exact escape sequence ──

    #[test]
    fn osc52_sequence_wraps_base64_payload() {
        // "hi" → base64 "aGk=", OSC 52 clipboard-set, ST-terminated.
        assert_eq!(osc52_sequence("hi"), "\x1b]52;c;aGk=\x1b\\");
    }

    #[test]
    fn osc52_sequence_empty_payload() {
        assert_eq!(osc52_sequence(""), "\x1b]52;c;\x1b\\");
    }

    // ── truncate_utf8: boundary behavior ──

    #[test]
    fn truncate_utf8_exact_fit_is_untouched() {
        assert_eq!(truncate_utf8("abcd", 4), ("abcd", false));
    }

    #[test]
    fn truncate_utf8_over_limit_cuts_at_limit() {
        assert_eq!(truncate_utf8("abcdef", 4), ("abcd", true));
    }

    #[test]
    fn truncate_utf8_backs_off_to_char_boundary() {
        // "é" is 2 bytes: a budget landing mid-char must back off so the
        // clipboard payload stays valid UTF-8 (never panics on slicing).
        let s = "a\u{e9}\u{e9}"; // 5 bytes: a=1, é=2, é=2
        assert_eq!(truncate_utf8(s, 3), ("a\u{e9}", true));
        assert_eq!(truncate_utf8(s, 2), ("a", true));
        assert_eq!(truncate_utf8(s, 0), ("", true));
    }

    // ── last_assistant_message_text against a fixture transcript ──

    /// Minimal claude-type session bound to `sid`. Mirrors the fixture
    /// pattern of `transcript_rebind_tests::make_test_session` — /bin/true
    /// exits immediately and the PTY is never read.
    fn yank_test_session(sid: Option<&str>) -> TerminalSession {
        let session = crate::session::Session::new(
            "/bin/true",
            &[],
            80,
            24,
            None,
            HashMap::new(),
            None,
        )
        .expect("session for test");
        TerminalSession {
            org: None,
            model: None,
            model_source: None,
            starting_model: None,
            capacity_downgrade_owner_locked: false,
            effort: None,
            effort_source: None,
            color: None,
            uid: "yank-uid".into(),
            label: "yank-test".into(),
            session_type: "claude".into(),
            session,
            status: SessionStatus::Idle,
            idle_since: None,
            last_write_at: None,
            transcript_id: sid.map(str::to_string),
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
            task_id: None,
            last_delivery: None,
            notify_on_idle: false,
            global_perms: false,
            pending_enter: None,
            created_at: Instant::now(),
            managed_by_uid: None,
            seeded_from_snapshot: None,
            preserved_last_exit: None,
            host_id: crate::hosts::HostId::local(),
        }
    }

    /// Run `f` with HOME pointed at a fresh tempdir (serialized via
    /// `home_lock`, restored before returning so a failing assertion can't
    /// poison other tests' HOME).
    fn with_temp_home<T>(f: impl FnOnce(&std::path::Path) -> T) -> T {
        let _g = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", tmp.path());
        }
        let out = f(tmp.path());
        unsafe {
            if let Some(h) = old_home {
                std::env::set_var("HOME", h);
            } else {
                std::env::remove_var("HOME");
            }
        }
        out
    }

    #[test]
    fn last_assistant_picks_final_assistant_entry() {
        let got = with_temp_home(|home| {
            // Encoded path matches the agent module's rule: '/' and '.' → '-'.
            let proj = home.join(".claude/projects/-tmp-yankrepo");
            std::fs::create_dir_all(&proj).unwrap();
            let lines = concat!(
                r#"{"type":"user","message":{"role":"user","content":"do the thing"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"first answer"}]}}"#,
                "\n",
                r#"{"type":"user","message":{"role":"user","content":"again"}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"final answer"}]}}"#,
                "\n",
            );
            std::fs::write(proj.join("yank-sid.jsonl"), lines).unwrap();

            let ts = yank_test_session(Some("yank-sid"));
            last_assistant_message_text(&ts, Path::new("/tmp/yankrepo"))
        });
        assert_eq!(
            got,
            Ok("final answer".to_string()),
            "must yank the LAST assistant message, not the first",
        );
    }

    #[test]
    fn last_assistant_errs_when_no_assistant_turns() {
        let got = with_temp_home(|home| {
            let proj = home.join(".claude/projects/-tmp-yankrepo");
            std::fs::create_dir_all(&proj).unwrap();
            let lines = concat!(
                r#"{"type":"user","message":{"role":"user","content":"hello?"}}"#,
                "\n",
            );
            std::fs::write(proj.join("user-only.jsonl"), lines).unwrap();

            let ts = yank_test_session(Some("user-only"));
            last_assistant_message_text(&ts, Path::new("/tmp/yankrepo"))
        });
        assert!(
            got.as_deref()
                .err()
                .is_some_and(|e| e.contains("no assistant messages")),
            "user-only transcript must produce the no-assistant error, got {:?}",
            got,
        );
    }

    #[test]
    fn last_assistant_errs_when_transcript_unbound() {
        // Fresh session: no transcript_id yet → the reader returns an empty
        // message list → same "no assistant messages" status, no panic.
        let got = with_temp_home(|_home| {
            let ts = yank_test_session(None);
            last_assistant_message_text(&ts, Path::new("/tmp/yankrepo"))
        });
        assert!(got.is_err());
    }

    fn mouse_app(mouse_tracking: bool) -> App {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(), api_token: String::new(),
            gcp_project: String::new(), gcp_zone: String::new(), repos: HashMap::new(),
        });
        let mut ts = yank_test_session(None);
        ts.session_type = "codex".into();
        let mut parser: alacritty_terminal::vte::ansi::Processor =
            alacritty_terminal::vte::ansi::Processor::new();
        let mut term = ts.session.term.lock();
        if mouse_tracking {
            // Modes observed from the running remote Codex frontend.
            parser.advance(&mut *term, b"\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?1003h");
        }
        parser.advance(&mut *term, "héllo world".as_bytes());
        drop(term);
        app.workspaces = vec![Workspace {
            org: None,
            id: "mouse-ws".into(), name: "mouse".into(), is_closed: false, is_cloud: false,
            repo_url: None, worktree_path: None, main_repo_path: None,
            worker_vm: None, worker_zone: None, host_id: crate::hosts::HostId::local(),
            color: None, pinned: false, sessions: vec![ts], tombstones: vec![],
        }];
        app.cursor = Cursor::Session(0, 0);
        app.view_mode = ViewMode::Sessions;
        app.last_term_size = (80, 24);
        app
    }

    #[test]
    fn yank_names_remote_and_unbound_sessions_instead_of_empty_transcript() {
        with_temp_home(|_| {
            let mut app = mouse_app(false);
            app.workspaces[0].worktree_path = Some(PathBuf::from("/tmp/yankrepo"));
            app.yank_last_assistant_message();
            let msg = app.status_msg.as_ref().map(|s| s.0.clone()).unwrap_or_default();
            assert!(msg.contains("no transcript bound"), "{msg}");

            let ts = &mut app.workspaces[0].sessions[0];
            ts.transcript_id = Some("01a114a8-0000".into());
            ts.host_id = crate::hosts::HostId::new("sessions");
            app.yank_last_assistant_message();
            let msg = app.status_msg.as_ref().map(|s| s.0.clone()).unwrap_or_default();
            assert!(msg.contains("runs on host 'sessions'"), "{msg}");
        });
    }

    #[test]
    fn wheel_over_alt_screen_codex_without_mouse_tracking_pages_its_transcript() {
        with_temp_home(|_| {
            let mut app = mouse_app(false);
            {
                let ts = &mut app.workspaces[0].sessions[0];
                let mut parser: alacritty_terminal::vte::ansi::Processor =
                    alacritty_terminal::vte::ansi::Processor::new();
                // Codex 0.160.1 alternate screen: ?1049h + ?1007h, no mouse modes.
                parser.advance(&mut *ts.session.term.lock(), b"\x1b[?1049h\x1b[?1007h");
            }
            mouse(&mut app, MouseEventKind::ScrollUp, 5, KeyModifiers::empty());
            assert!(
                app.workspaces[0].sessions[0].last_write_at.is_some(),
                "the wheel must reach an alt-screen Codex as PageUp, not scroll empty scrollback",
            );
        });
    }

    fn mouse(app: &mut App, kind: MouseEventKind, column: u16, modifiers: KeyModifiers) {
        assert!(app.handle_event(&CrosstermEvent::Mouse(crossterm::event::MouseEvent {
            kind, column, row: 1, modifiers,
        })));
    }

    #[test]
    fn mouse_selection_copies_from_fullscreen_codex_after_shift_released() {
        with_temp_home(|_| {
            let mut app = mouse_app(true);
            mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 1, KeyModifiers::SHIFT);
            mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 5, KeyModifiers::empty());
            assert_eq!(app.workspaces[0].sessions[0].session.term.lock().selection_to_string().as_deref(), Some("héllo"));
            mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 5, KeyModifiers::empty());
            assert_eq!(app.status_msg.as_ref().map(|s| s.0.as_str()), Some("Copied 5 chars"));
            assert!(app.terminal_selection.is_none());
            assert!(app.workspaces[0].sessions[0].last_write_at.is_none(), "local drag must not reach Codex");
        });
    }

    #[test]
    fn mouse_selection_keeps_plain_drag_and_wheel_with_fullscreen_client() {
        with_temp_home(|_| {
            let mut app = mouse_app(true);
            for (kind, column) in [
                (MouseEventKind::Down(MouseButton::Left), 1),
                (MouseEventKind::Drag(MouseButton::Left), 5),
                (MouseEventKind::Up(MouseButton::Left), 5),
                (MouseEventKind::ScrollUp, 5),
                (MouseEventKind::ScrollDown, 5),
            ] {
                app.workspaces[0].sessions[0].last_write_at = None;
                mouse(&mut app, kind, column, KeyModifiers::empty());
                assert!(app.workspaces[0].sessions[0].last_write_at.is_some(), "{kind:?} must still reach the app");
                assert!(app.workspaces[0].sessions[0].session.term.lock().selection.is_none());
            }
        });
    }

    #[test]
    fn mouse_selection_finishes_outside_pane_and_does_not_recopy_on_stray_release() {
        with_temp_home(|_| {
            let mut app = mouse_app(true);
            mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 1, KeyModifiers::SHIFT);
            mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 90, KeyModifiers::SHIFT);
            mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 90, KeyModifiers::empty());
            assert_eq!(app.workspaces[0].sessions[0].session.term.lock().selection_to_string().as_deref(), Some("héllo world"));
            assert!(app.status_msg.as_ref().is_some_and(|s| s.0 == "Copied 11 chars"));
            assert!(app.terminal_selection.is_none());
            app.status_msg = None;
            mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 5, KeyModifiers::empty());
            assert!(app.status_msg.is_none());
        });
    }

    #[test]
    fn mouse_selection_plain_drag_still_copies_without_app_tracking() {
        with_temp_home(|_| {
            let mut app = mouse_app(false);
            mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 1, KeyModifiers::empty());
            mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 5, KeyModifiers::empty());
            mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 5, KeyModifiers::empty());
            assert_eq!(app.status_msg.as_ref().map(|s| s.0.as_str()), Some("Copied 5 chars"));
            assert!(app.workspaces[0].sessions[0].last_write_at.is_none());
        });
    }
}

#[cfg(test)]
mod past_workspace_reopen_tests {
    use super::*;

    fn closed_workspace(host: &str, path: Option<PathBuf>) -> App {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        app.workspaces.clear();
        app.tasks.clear();
        app.workspaces.push(Workspace {
            org: None,
            id: "ws-past-worker".into(),
            name: "past-worker".into(),
            is_closed: true,
            is_cloud: false,
            repo_url: None,
            worktree_path: path,
            main_repo_path: None,
            worker_vm: None,
            worker_zone: None,
            host_id: cm_daemon::host_id::HostId::new(host),
            color: None,
            pinned: false,
            sessions: vec![],
            tombstones: vec![],
        });
        app
    }

    fn assert_picker_evidence(app: &mut App, expected: Option<bool>) {
        app.open_past_workspace_picker();
        let InputMode::PastWorkspacePicker { candidates, .. } = &app.input_mode else {
            panic!("expected past-workspace picker");
        };
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].worktree_exists, expected);
    }

    #[test]
    fn remote_missing_on_viewer_can_reopen_without_restoring_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("only-on-sessions-host");
        assert!(!path.exists());
        let mut app = closed_workspace("sessions", Some(path));
        app.auto_close_workspaces.insert("ws-past-worker".into());
        app.workspaces[0].tombstones.push(SessionTombstone {
            entry: None,
            uid: "ts-closed-worker".into(),
            managed_by_uid: Some("ts-parent".into()),
            label: "worker".into(),
            session_type: "codex".into(),
            task_id: None,
            last_transcript_id: None,
            worktree_path: None,
            generation: 0,
            exited_at: 1.0,
        });
        assert_picker_evidence(&mut app, None);
        assert!(app.reopen_workspace_by_id("ws-past-worker"));
        assert!(!app.workspaces[0].is_closed);
        assert!(app.workspaces[0].sessions.is_empty());
        assert_eq!(app.workspaces[0].tombstones.len(), 1);
        assert!(matches!(app.input_mode, InputMode::Confirm {
            action: ConfirmAction::RestoreTombstones { .. }, ..
        }));
        app.reap_spent_workspaces();
        assert!(!app.workspaces[0].is_closed, "reopened focus survives auto-closure");
    }

    #[test]
    fn local_missing_is_marked_gone_and_refuses_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = closed_workspace("local", Some(dir.path().join("removed")));
        assert_picker_evidence(&mut app, Some(false));
        assert!(!app.reopen_workspace_by_id("ws-past-worker"));
        assert!(app.workspaces[0].is_closed);
    }

    #[test]
    fn local_existing_can_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = closed_workspace("local", Some(dir.path().to_path_buf()));
        assert_picker_evidence(&mut app, Some(true));
        assert!(app.reopen_workspace_by_id("ws-past-worker"));
        assert!(!app.workspaces[0].is_closed);
    }

    #[test]
    fn picker_search_fields_cover_task_branch_path_labels_and_host() {
        let mut app = closed_workspace("sessions", Some(PathBuf::from("/srv/wt/cm-sub-alpha")));
        app.tasks.push(TaskEntry {
            task_id: Some("t1".into()),
            name: "Fix Login Flow".into(),
            api_status: TaskStatus::Done,
            repo_url: None,
            prompt: None,
            wip_branch: Some("cm/login-fix".into()),
            session_id: None,
            blocked_at: None,
            is_cloud: false,
            is_continuous: false,
            workspace_id: Some("ws-past-worker".into()),
            project: None,
            parent_task_id: None,
            worktree_mode: WorktreeMode::Inherit,
            metadata: None,
        });
        app.workspaces[0].tombstones.push(SessionTombstone {
            entry: None,
            uid: "ts-1".into(),
            managed_by_uid: None,
            label: "Reviewer-Bot".into(),
            session_type: "codex".into(),
            task_id: None,
            last_transcript_id: None,
            worktree_path: None,
            generation: 0,
            exited_at: 1.0,
        });
        app.open_past_workspace_picker();
        let InputMode::PastWorkspacePicker { candidates, query, selected } = &app.input_mode else {
            panic!("expected past-workspace picker");
        };
        assert!(query.is_empty());
        assert_eq!(*selected, 0);
        for q in ["past-worker", "login flow", "cm/login-fix", "cm-sub-alpha", "reviewer", "SESSIONS"] {
            assert_eq!(
                past_workspace_match_indices(q, candidates),
                vec![0],
                "query {q:?} should match"
            );
        }
        assert!(past_workspace_match_indices("nope", candidates).is_empty());
    }

    #[test]
    fn remote_without_recorded_path_still_refuses_reopen() {
        let mut app = closed_workspace("sessions", None);
        assert_picker_evidence(&mut app, Some(false));
        assert!(!app.reopen_workspace_by_id("ws-past-worker"));
        assert!(app.workspaces[0].is_closed);
    }
}

#[cfg(test)]
mod input_handler_tests {
    //! Per-mode handler tests. Each input mode is exercised through its
    //! free `handle_<mode>` function with synthesized `CrosstermEvent::Key`
    //! events — no `App`, no PTY, no terminal. Behaviors pinned here:
    //!   - ESC → InputOutcome::Cancel (closes the modal),
    //!   - ENTER → InputOutcome::Submit(...) (close + side effect),
    //!   - BACKSPACE → mode-payload buffer mutated in place.
    //! These guard the behavior contract that pre-extraction was only
    //! enforced by the call site of `handle_input_event`.
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(code: KeyCode) -> CrosstermEvent {
        CrosstermEvent::Key(KeyEvent::new(code, KeyModifiers::empty()))
    }

    fn ctx_no_repos<'a>() -> InputCtx<'a> {
        InputCtx { repo_urls: &[], host_ids: &[], section_ids: &[], antigravity: false }
    }

    #[test]
    fn sidebar_search_applies_on_enter_and_alt_slash() {
        let mut query = "worker".to_string();
        for event in [key(KeyCode::Enter), CrosstermEvent::Key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::ALT))] {
            match handle_sidebar_search(&mut query, &event) {
                InputOutcome::Submit(SubmitAction::SetSidebarFilter { query: got }) => {
                    assert_eq!(got, "worker");
                }
                other => panic!("expected filter submit, got {other:?}"),
            }
        }
    }

    fn assert_consumed(o: &InputOutcome) {
        assert!(
            matches!(o, InputOutcome::Consumed),
            "expected Consumed, got {:?}",
            o
        );
    }

    fn assert_cancel(o: &InputOutcome) {
        assert!(
            matches!(o, InputOutcome::Cancel),
            "expected Cancel, got {:?}",
            o
        );
    }

    // ── NewSession ────────────────────────────────────────────────

    fn new_session_state(
        label: &str,
        branch: &str,
        timeout: &str,
        repo: &str,
        active: u8,
    ) -> (String, String, String, String, cm_daemon::host_id::HostId, u8) {
        (
            label.to_string(),
            branch.to_string(),
            timeout.to_string(),
            repo.to_string(),
            cm_daemon::host_id::HostId::local(),
            active,
        )
    }

    #[test]
    fn new_session_esc_cancels() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("hello", "", "2", "", 1);
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut None,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Esc),
        );
        assert_cancel(&outcome);
        // Buffers preserved — Cancel doesn't clear input.
        assert_eq!(label, "hello");
    }

    #[test]
    fn new_session_backspace_pops_label_buffer() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("foo", "", "2", "", 1);
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut None,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Backspace),
        );
        assert_consumed(&outcome);
        assert_eq!(label, "fo");
    }

    #[test]
    fn new_session_enter_with_label_submits_create_local_session() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("my-task", "feat/x", "10", "https://github.com/a/b", 1);
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut None,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::CreateLocalSession {
                engine,
                repo_url,
                label,
                branch,
                idle_timeout_secs,
                seed_from,
                in_place,
                host_id,
                model, effort,
            }) => {
                assert_eq!(model, None, "an untouched Model field leaves resolution to the spawn");
                assert_eq!(effort, None, "an untouched Effort leaves resolution to the spawn");
                assert_eq!(engine, LaunchEngine::Codex);
                assert_eq!(repo_url, "https://github.com/a/b");
                assert_eq!(label, "my-task");
                assert_eq!(branch.as_deref(), Some("feat/x"));
                assert_eq!(idle_timeout_secs, 10);
                assert!(seed_from.is_none());
                assert!(!in_place, "a real branch must not be in-place");
                // No host field touched → defaults to local (active_host).
                assert_eq!(host_id, cm_daemon::host_id::HostId::local());
            }
            other => panic!("expected Submit(CreateLocalSession), got {:?}", other),
        }
    }

    /// The `.` sentinel in the branch field flips to in-place: no worktree,
    /// no branch. A leading-dot path like `./foo` must NOT be treated as the
    /// sentinel (it's a real, if unusual, branch name).
    #[test]
    fn new_session_dot_branch_sets_in_place() {
        for raw in ["."] {
            let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
                new_session_state("my-task", raw, "10", "https://github.com/a/b", 1);
            let outcome = handle_new_session(
                NewSessionMut {
                    model: &mut Default::default(),
                    engine: &mut LaunchEngine::default(),
                    label_text: &mut label,
                    branch_text: &mut branch,
                    idle_timeout_text: &mut timeout,
                    repo_url: &mut repo,
                    seed_from: &mut None,
                    host_id: &mut host,
                    active_field: &mut active,
                    reports_to: &mut Default::default(),
                    picker: &mut None,
                    report_tasks: &[],
                },
                ctx_no_repos(),
                &key(KeyCode::Enter),
            );
            match outcome {
                InputOutcome::Submit(SubmitAction::CreateLocalSession {
                    branch, in_place, ..
                }) => {
                    assert!(in_place, "branch {raw:?} should be in-place");
                    assert!(branch.is_none(), "in-place must carry no branch");
                }
                other => panic!("expected Submit(CreateLocalSession), got {:?}", other),
            }
        }

        // Negative: `./foo` is a real branch name, never in-place.
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("my-task", "./foo", "10", "https://github.com/a/b", 1);
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut None,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::CreateLocalSession {
                branch, in_place, ..
            }) => {
                assert!(!in_place);
                assert_eq!(branch.as_deref(), Some("./foo"));
            }
            other => panic!("expected Submit(CreateLocalSession), got {:?}", other),
        }
    }

    #[test]
    fn new_session_enter_with_blank_label_surfaces_required_message() {
        // When the label is empty, Enter keeps the modal OPEN and surfaces a
        // "Name is required" status — NOT a silent no-op (the reported "pressed
        // Enter and nothing happened"). The form stays open (Status, not Submit).
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("   ", "", "2", "", 1);
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut None,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Status(msg) => assert!(
                msg.to_lowercase().contains("required"),
                "expected a 'Name is required' message, got {:?}",
                msg,
            ),
            other => panic!("expected Status(required message), got {:?}", other),
        }
    }

    #[test]
    fn new_session_char_appends_only_to_active_field() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("", "", "2", "", 2);
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut None,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Char('x')),
        );
        assert_consumed(&outcome);
        assert_eq!(label, "");
        assert_eq!(branch, "x");
    }

    #[test]
    fn new_session_right_cycles_repo_when_field_zero() {
        let urls = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("", "", "2", "b", 0);
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut None,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            InputCtx { repo_urls: &urls, host_ids: &[], section_ids: &[], antigravity: false },
            &key(KeyCode::Right),
        );
        assert_consumed(&outcome);
        assert_eq!(repo, "c");
    }

    // ── NewSession seed-from (chunk 5) ────────────────────────────

    #[test]
    fn new_workspace_and_reporting_launch_submit_the_shown_settings() {
        use crate::task_picker::{ReportsTo, TaskChoice};
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("probe", "", "2", "git@x:r.git", 1);
        let mut engine = LaunchEngine::Codex;
        let mut model = super::super::model_field::ModelField::new("codex");
        let mut parent = ReportsTo::Standalone;
        let mut submit = |model: &mut super::super::model_field::ModelField, parent: &mut ReportsTo| {
            handle_new_session(NewSessionMut {
                model, engine: &mut engine, label_text: &mut label, branch_text: &mut branch,
                idle_timeout_text: &mut timeout, repo_url: &mut repo, seed_from: &mut None,
                host_id: &mut host, active_field: &mut active, reports_to: parent,
                picker: &mut None, report_tasks: &[],
            }, ctx_no_repos(), &key(KeyCode::Enter))
        };
        let shown_model = model.text.clone();
        let shown_effort = model.effort.clone();
        match submit(&mut model, &mut parent) {
            InputOutcome::Submit(SubmitAction::CreateLocalSession { model, effort, .. }) => {
                assert_eq!(model, Some(shown_model));
                assert_eq!(effort, Some(shown_effort));
            }
            other => panic!("unexpected {other:?}"),
        }
        model.set_task_defaults("codex", [("codex".into(), "gpt-6-luna".into())].into(), [("codex".into(), "low".into())].into(), Some(true));
        parent = ReportsTo::Task(TaskChoice { task_id: "parent".into(), name: "Parent".into() });
        match submit(&mut model, &mut parent) {
            InputOutcome::Submit(SubmitAction::CreateReportingWorkspace { parent, model, effort, .. }) => {
                assert_eq!(parent.task_id, "parent");
                assert_eq!(model.as_deref(), Some("gpt-6-luna"));
                assert_eq!(effort.as_deref(), Some("low"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Field 7 "Reports to": Enter (or typing) opens the task picker, a pick
    /// sets the parent, and the submit becomes a reporting-workspace create.
    #[test]
    fn new_session_reports_to_picks_a_parent_and_submits_it() {
        use crate::task_picker::{ReportsTo, TaskChoice, TaskPicker};
        let tasks = vec![
            TaskChoice { task_id: "t-cto".into(), name: "Execution policy".into() },
            TaskChoice { task_id: "t-doc".into(), name: "Docs".into() },
        ];
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("probe", "", "2", "git@x:r.git", 7);
        let mut seed: Option<String> = None;
        let mut reports_to = ReportsTo::Standalone;
        let mut picker: Option<TaskPicker> = None;
        let mut press = |code: KeyCode,
                         active: &mut u8,
                         seed: &mut Option<String>,
                         reports_to: &mut ReportsTo,
                         picker: &mut Option<TaskPicker>| {
            handle_new_session(
                NewSessionMut {
                    model: &mut Default::default(),
                    engine: &mut LaunchEngine::default(),
                    label_text: &mut label,
                    branch_text: &mut branch,
                    idle_timeout_text: &mut timeout,
                    repo_url: &mut repo,
                    seed_from: seed,
                    host_id: &mut host,
                    active_field: active,
                    reports_to,
                    picker,
                    report_tasks: &tasks,
                },
                ctx_no_repos(),
                &key(code),
            )
        };
        // Typing on the field opens the picker seeded with the key.
        assert_consumed(&press(KeyCode::Char('d'), &mut active, &mut seed, &mut reports_to, &mut picker));
        assert_eq!(picker.as_ref().map(|p| p.query.as_str()), Some("d"));
        assert_consumed(&press(KeyCode::Enter, &mut active, &mut seed, &mut reports_to, &mut picker));
        assert!(picker.is_none());
        assert_eq!(reports_to.parent_task_id(), Some("t-doc"));
        // Backspace on the field returns to Standalone; Enter reopens the picker.
        assert_consumed(&press(KeyCode::Backspace, &mut active, &mut seed, &mut reports_to, &mut picker));
        assert_eq!(reports_to, ReportsTo::Standalone);
        press(KeyCode::Enter, &mut active, &mut seed, &mut reports_to, &mut picker);
        press(KeyCode::Enter, &mut active, &mut seed, &mut reports_to, &mut picker);
        assert_eq!(reports_to.parent_task_id(), Some("t-cto"));
        // Enter on another field submits a reporting workspace.
        active = 1;
        match press(KeyCode::Enter, &mut active, &mut seed, &mut reports_to, &mut picker) {
            InputOutcome::Submit(SubmitAction::CreateReportingWorkspace { label, parent, .. }) => {
                assert_eq!(label, "probe");
                assert_eq!(parent.task_id, "t-cto");
            }
            other => panic!("expected CreateReportingWorkspace, got {other:?}"),
        }
        // A seed can't ride a reporting workspace.
        seed = Some("snap".into());
        assert!(matches!(
            press(KeyCode::Enter, &mut active, &mut seed, &mut reports_to, &mut picker),
            InputOutcome::Status(_)
        ));
        // Standalone keeps today's create.
        seed = None;
        reports_to = ReportsTo::Standalone;
        assert!(matches!(
            press(KeyCode::Enter, &mut active, &mut seed, &mut reports_to, &mut picker),
            InputOutcome::Submit(SubmitAction::CreateLocalSession { .. })
        ));
    }

    #[test]
    fn new_session_tab_cycles_through_nine_fields() {
        // Engine is field 6, Reports to field 7; both directions wrap through every field.
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("", "", "", "", 0);
        let mut seed: Option<String> = None;
        for (code, expected) in [1, 2, 3, 4, 5, 6, 7, 8, 0]
            .into_iter()
            .map(|field| (KeyCode::Tab, field))
            .chain(
                [8, 7, 6, 5, 4, 3, 2, 1, 0]
                    .into_iter()
                    .map(|field| (KeyCode::BackTab, field)),
            )
        {
            handle_new_session(
                NewSessionMut {
                    model: &mut Default::default(),
                    engine: &mut LaunchEngine::default(),
                    label_text: &mut label,
                    branch_text: &mut branch,
                    idle_timeout_text: &mut timeout,
                    repo_url: &mut repo,
                    seed_from: &mut seed,
                    host_id: &mut host,
                    active_field: &mut active,
                    reports_to: &mut Default::default(),
                    picker: &mut None,
                    report_tasks: &[],
                },
                ctx_no_repos(),
                &key(code),
            );
            assert_eq!(active, expected);
        }
    }

    #[test]
    fn new_session_enter_on_seed_field_opens_picker_with_form_state() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("my-task", "feat/x", "12", "https://github.com/o/r", 4);
        let mut seed: Option<String> = None;
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut seed,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(
                SubmitAction::OpenSnapshotPickerForNewSession {
                    engine,
                    label_text,
                    branch_text,
                    idle_timeout_text,
                    repo_url,
                    existing_seed_from,
                    host_id,
                },
            ) => {
                assert_eq!(engine, LaunchEngine::Codex);
                assert_eq!(label_text, "my-task");
                assert_eq!(branch_text, "feat/x");
                assert_eq!(idle_timeout_text, "12");
                assert_eq!(repo_url, "https://github.com/o/r");
                assert!(existing_seed_from.is_none());
                // Defaulted to local in `new_session_state`; carried through.
                assert_eq!(host_id, cm_daemon::host_id::HostId::local());
            }
            other => panic!(
                "expected OpenSnapshotPickerForNewSession, got {other:?}"
            ),
        }
    }

    #[test]
    fn new_session_esc_on_seed_field_with_value_clears_seed_only() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("x", "", "2", "", 4);
        let mut seed: Option<String> = Some("reviewer".into());
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut seed,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Esc),
        );
        assert_consumed(&outcome);
        assert!(seed.is_none(), "seed_from should have been cleared");
        assert_eq!(label, "x", "other form fields untouched");
    }

    #[test]
    fn new_session_esc_on_other_fields_still_cancels() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("x", "", "2", "", 1);
        let mut seed: Option<String> = None;
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut seed,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Esc),
        );
        assert_cancel(&outcome);
    }

    #[test]
    fn new_session_submit_carries_seed_from_when_set() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("task", "", "2", "https://github.com/a/b", 1);
        let mut seed: Option<String> = Some("reviewer-strict".into());
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut seed,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::CreateLocalSession {
                seed_from, ..
            }) => assert_eq!(seed_from.as_deref(), Some("reviewer-strict")),
            other => panic!("expected CreateLocalSession, got {other:?}"),
        }
    }

    #[test]
    fn antigravity_workspace_picker_uses_host_capability_and_retargets_settings() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("Neon", "", "2", "https://github.com/a/b", 6);
        let mut engine = LaunchEngine::Codex;
        let mut model = super::super::model_field::ModelField::new("codex");
        let mut seed = Some("codex-seed".to_string());
        let mut press = |code, enabled| {
            handle_new_session(
                NewSessionMut {
                    model: &mut model, engine: &mut engine, label_text: &mut label,
                    branch_text: &mut branch, idle_timeout_text: &mut timeout, repo_url: &mut repo,
                    seed_from: &mut seed, host_id: &mut host, active_field: &mut active,
                    reports_to: &mut Default::default(), picker: &mut None, report_tasks: &[],
                },
                InputCtx { antigravity: enabled, ..ctx_no_repos() },
                &key(code),
            )
        };
        assert_consumed(&press(KeyCode::Right, true));
        assert!(matches!(press(KeyCode::Enter, false), InputOutcome::Status(_)));
        let InputOutcome::Submit(SubmitAction::CreateLocalSession {
            engine, model, effort, seed_from, ..
        }) = press(KeyCode::Enter, true) else { panic!("expected Antigravity launch") };
        assert_eq!(engine, LaunchEngine::Antigravity);
        assert_eq!(model.as_deref(), Some(cm_daemon::antigravity::MODEL));
        assert_eq!(effort.as_deref(), Some(cm_daemon::antigravity::EFFORT));
        assert!(seed_from.is_none());
        assert_eq!(engine.cycle(false, true), LaunchEngine::Codex);
        assert_eq!(LaunchEngine::Claude.cycle(false, true), engine);
        assert_eq!(LaunchEngine::Codex.cycle(true, false), LaunchEngine::Claude);
        assert!(crate::planning::engine_line(engine, true).to_string().contains("[antigravity]"));
        assert!(!crate::planning::engine_line(LaunchEngine::Codex, false).to_string().contains("antigravity"));
    }

    #[test]
    fn antigravity_add_session_can_cycle_in_and_out_without_carrying_a_seed_or_resume() {
        let mut kind = "codex".to_string();
        let mut model = super::super::model_field::ModelField::new("codex");
        let mut seed = Some("seed".into());
        let mut resume = Some("previous".into());
        let mut press = |code, field| handle_new_terminal_session(
            NewTerminalSessionMut {
                model: &mut model, session_type: &mut kind, workspace_id: "ws-7", task_id: &None,
                seed_from: &mut seed, resume_from: &mut resume, active_field: &mut { field },
            },
            InputCtx { antigravity: true, ..ctx_no_repos() },
            &key(code),
        );
        assert_consumed(&press(KeyCode::Down, 0));
        assert_consumed(&press(KeyCode::Enter, 1));
        assert!(matches!(press(KeyCode::Enter, 0), InputOutcome::Submit(
            SubmitAction::SpawnSessionOnWorkspace { session_type, seed_from: None, resume_from: None, .. }
        ) if session_type == "antigravity"));
        assert_consumed(&press(KeyCode::Up, 0));
        assert_eq!(kind, "codex");
    }

    #[test]
    fn new_session_engine_choice_clears_seed_and_reaches_submit() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("task", ".", "2", "https://github.com/a/b", 6);
        let mut engine = LaunchEngine::Claude;
        let mut seed = Some("claude-seed".to_string());
        for (code, expected) in [
            (KeyCode::Right, LaunchEngine::Codex),
            (KeyCode::Right, LaunchEngine::Claude),
            (KeyCode::Left, LaunchEngine::Codex),
        ] {
            let outcome = handle_new_session(
                NewSessionMut {
                    model: &mut Default::default(),
                    engine: &mut engine,
                    label_text: &mut label,
                    branch_text: &mut branch,
                    idle_timeout_text: &mut timeout,
                    repo_url: &mut repo,
                    seed_from: &mut seed,
                    host_id: &mut host,
                    active_field: &mut active,
                    reports_to: &mut Default::default(),
                    picker: &mut None,
                    report_tasks: &[],
                },
                ctx_no_repos(),
                &key(code),
            );
            assert_consumed(&outcome);
            assert_eq!(engine, expected);
            assert!(seed.is_none());
        }
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut engine,
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut seed,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        assert!(matches!(
            outcome,
            InputOutcome::Submit(SubmitAction::CreateLocalSession {
                engine: LaunchEngine::Codex,
                seed_from: None,
                in_place: true,
                ..
            })
        ));
    }

    #[test]
    fn new_session_codex_snapshot_picker_preserves_engine_on_pick_and_cancel() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("task", "feat/x", "12", "https://github.com/a/b", 4);
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::Codex,
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut Some("prior-codex-seed".into()),
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        let InputOutcome::Submit(SubmitAction::OpenSnapshotPickerForNewSession {
            engine,
            label_text,
            branch_text,
            idle_timeout_text,
            repo_url,
            existing_seed_from,
            host_id,
        }) = outcome else {
            panic!("expected snapshot picker")
        };
        assert_eq!(engine, LaunchEngine::Codex);
        let target = PickerTarget::NewSession {
            engine,
            label_text,
            branch_text,
            idle_timeout_text,
            repo_url,
            existing_seed_from,
            host_id,
        };
        assert_eq!(picker_target_engine(&target), Some(Engine::Codex));
        for picked in [None, Some("new-codex-seed".to_string())] {
            let expected_seed = picked.as_deref().unwrap_or("prior-codex-seed");
            match rebuild_form_from_picker(target.clone(), picked.clone()) {
                InputMode::NewSession { engine, seed_from, active_field, .. } => {
                    assert_eq!(engine, LaunchEngine::Codex);
                    assert_eq!(seed_from.as_deref(), Some(expected_seed));
                    assert_eq!(active_field, 4);
                }
                _ => panic!("expected workspace form"),
            }
        }
    }

    // ── NewSession host picker ────────────────────────────────────

    /// The host field (5) cycles through the OFFERED host list — sourced
    /// from `ctx.host_ids` (the configured hosts) — with ←/→, wrapping at
    /// both ends, exactly like the repo picker at field 0.
    #[test]
    fn new_session_host_field_cycles_offered_hosts() {
        let hosts = vec![
            cm_daemon::host_id::HostId::local(),
            cm_daemon::host_id::HostId::new("manager"),
            cm_daemon::host_id::HostId::new("worker"),
        ];
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("task", "", "2", "https://github.com/a/b", 5);
        // Defaults to local (seeded by `new_session_state`).
        assert_eq!(host, cm_daemon::host_id::HostId::local());
        let mut press = |code: KeyCode, host: &mut cm_daemon::host_id::HostId| {
            handle_new_session(
                NewSessionMut {
                    model: &mut Default::default(),
                    engine: &mut LaunchEngine::default(),
                    label_text: &mut label,
                    branch_text: &mut branch,
                    idle_timeout_text: &mut timeout,
                    repo_url: &mut repo,
                    seed_from: &mut None,
                    host_id: host,
                    active_field: &mut active,
                    reports_to: &mut Default::default(),
                    picker: &mut None,
                    report_tasks: &[],
                },
                InputCtx { repo_urls: &[], host_ids: &hosts, section_ids: &[], antigravity: false },
                &key(code),
            );
        };
        press(KeyCode::Right, &mut host);
        assert_eq!(host, cm_daemon::host_id::HostId::new("manager"));
        press(KeyCode::Right, &mut host);
        assert_eq!(host, cm_daemon::host_id::HostId::new("worker"));
        // Wraps forward to the first.
        press(KeyCode::Right, &mut host);
        assert_eq!(host, cm_daemon::host_id::HostId::local());
        // Wraps backward to the last.
        press(KeyCode::Left, &mut host);
        assert_eq!(host, cm_daemon::host_id::HostId::new("worker"));
    }

    /// Enter on the form submits `CreateLocalSession` carrying the CHOSEN
    /// host — so the create path pins the new workspace to it instead of
    /// the global active_host.
    #[test]
    fn new_session_submit_carries_chosen_host() {
        let hosts = vec![
            cm_daemon::host_id::HostId::local(),
            cm_daemon::host_id::HostId::new("manager"),
        ];
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("task", "", "2", "https://github.com/a/b", 5);
        // Cycle to the remote host, then submit from the host field.
        handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut None,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            InputCtx { repo_urls: &[], host_ids: &hosts, section_ids: &[], antigravity: false },
            &key(KeyCode::Right),
        );
        let outcome = handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut None,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            InputCtx { repo_urls: &[], host_ids: &hosts, section_ids: &[], antigravity: false },
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::CreateLocalSession {
                host_id, ..
            }) => assert_eq!(host_id, cm_daemon::host_id::HostId::new("manager")),
            other => panic!("expected CreateLocalSession, got {other:?}"),
        }
    }

    /// An empty offered list (no hosts in ctx) makes host cycling a no-op
    /// rather than panicking — the chosen host stays at its default.
    #[test]
    fn new_session_host_cycle_no_op_when_list_empty() {
        let (mut label, mut branch, mut timeout, mut repo, mut host, mut active) =
            new_session_state("task", "", "2", "https://github.com/a/b", 5);
        handle_new_session(
            NewSessionMut {
                model: &mut Default::default(),
                engine: &mut LaunchEngine::default(),
                label_text: &mut label,
                branch_text: &mut branch,
                idle_timeout_text: &mut timeout,
                repo_url: &mut repo,
                seed_from: &mut None,
                host_id: &mut host,
                active_field: &mut active,
                reports_to: &mut Default::default(),
                picker: &mut None,
                report_tasks: &[],
            },
            ctx_no_repos(),
            &key(KeyCode::Right),
        );
        assert_eq!(host, cm_daemon::host_id::HostId::local());
    }

    // ── NewTerminalSession ────────────────────────────────────────

    #[test]
    fn new_terminal_session_j_cycles_type_forward() {
        let mut session_type = "claude".to_string();
        let task_id = None;
        let mut seed = None;
        let mut active = 0u8;
        let outcome = handle_new_terminal_session(
            NewTerminalSessionMut {
                model: &mut Default::default(),
                workspace_id: "ws-7",
                session_type: &mut session_type,
                task_id: &task_id,
                seed_from: &mut seed,
                resume_from: &mut None,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Char('j')),
        );
        assert_consumed(&outcome);
        assert_eq!(session_type, "codex");
    }

    #[test]
    fn review_152_delta_displayed_task_settings_match_actual_launch() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};
        let _lock = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let _home = crate::test_support::EnvVarGuard::set("HOME", home.path().to_str().unwrap());
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let argv_file = home.path().join("argv.txt");
        let fake = bin.join("claude");
        std::fs::write(&fake, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'
exec /bin/sleep 30\n", argv_file.display())).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let _path = crate::test_support::EnvVarGuard::set("PATH", &path);
        let api = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        api.set_nonblocking(true).unwrap();
        let port = api.local_addr().unwrap().port();
        let api_thread = std::thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                match api.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        let mut buf = [0; 4096];
                        let n = stream.read(&mut buf).unwrap();
                        if !String::from_utf8_lossy(&buf[..n]).contains("/tasks/missing/model?engine=claude") {
                            // Launch also promotes task status asynchronously. It
                            // is independent of the model-default lookup.
                            let _ = write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                            continue;
                        }
                        let body = r#"{"model":"claude-sonnet-5-5","effort":"high"}"#;
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
                        return true;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return false,
                    Err(e) => panic!("API listener: {e}"),
                }
            }
        });
        let (socket, _worktree, state, stop, daemon) = crate::client_session::tests::start_test_daemon("remote-ws");
        { let mut st = state.lock().unwrap(); st.config.api_url = format!("http://127.0.0.1:{port}"); st.config.api_token = "test".into(); }
        let app = App::new(crate::config::Config { api_url: String::new(), api_token: String::new(), gcp_project: String::new(), gcp_zone: String::new(), repos: Default::default() });
        let mut field = super::super::model_field::ModelField::for_task(
            "claude", [("claude".to_string(), "claude-opus-5-5".to_string())].into(),
            [("claude".to_string(), "low".to_string())].into(), true);
        let displayed_model = field.text.clone();
        let displayed_effort = field.effort.clone();
        let mut engine = "claude".to_string();
        let task = Some("missing".to_string());
        let result = handle_new_terminal_session(NewTerminalSessionMut {
            model: &mut field, workspace_id: "remote-ws", session_type: &mut engine, task_id: &task,
            seed_from: &mut None, resume_from: &mut None, active_field: &mut 0,
        }, ctx_no_repos(), &key(KeyCode::Enter));
        let (model, effort) = match result {
            InputOutcome::Submit(SubmitAction::SpawnSessionOnWorkspace { model, effort, .. }) => (model, effort),
            other => panic!("unexpected form outcome: {other:?}"),
        };
        let uid = crate::client_session::tests::test_uid();
        let launched = crate::client_session::rpc_add_session_with_resume(&socket, "op-test", &uid, "remote-ws", "agent", "claude-code", Some("missing"), 80, 24, None, None, model.as_deref(), effort.as_deref());
        let used_api = api_thread.join().unwrap();
        let launched = launched.unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !argv_file.exists() && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(10)); }
        let argv = std::fs::read_to_string(&argv_file).unwrap_or_default();
        let _ = crate::client_session::rpc_kill_session(&socket, "op-test", &uid);
        crate::client_session::tests::stop_test_daemon(&socket, stop, daemon);
        assert_eq!(launched.model.as_deref(), Some(displayed_model.as_str()), "actual model differs from displayed task default");
        assert_eq!(launched.effort.as_deref(), Some(displayed_effort.as_str()), "actual effort differs from displayed task default");
        assert!(!used_api, "explicit displayed choices should not require a task lookup");
        assert!(argv.contains("--model\nclaude-opus-5-5\n"), "{argv}");
        assert!(argv.contains("--effort\nlow\n"), "{argv}");
    }


    #[test]
    fn review_152_missing_task_snapshot_uses_remote_task_defaults_end_to_end() {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};
        let _lock = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let _home = crate::test_support::EnvVarGuard::set("HOME", home.path().to_str().unwrap());
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let argv_file = home.path().join("argv.txt");
        let fake = bin.join("claude");
        std::fs::write(&fake, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'
exec /bin/sleep 30\n", argv_file.display())).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let _path = crate::test_support::EnvVarGuard::set("PATH", &path);
        let api = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        api.set_nonblocking(true).unwrap();
        let port = api.local_addr().unwrap().port();
        let api_thread = std::thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                match api.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                        let mut buf = [0; 4096];
                        let n = stream.read(&mut buf).unwrap();
                        assert!(String::from_utf8_lossy(&buf[..n]).contains("/tasks/missing/model?engine=claude"));
                        let body = r#"{"model":"claude-sonnet-5-5","effort":"high"}"#;
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
                        return true;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return false,
                    Err(e) => panic!("API listener: {e}"),
                }
            }
        });
        let (socket, _worktree, state, stop, daemon) = crate::client_session::tests::start_test_daemon("remote-ws");
        { let mut st = state.lock().unwrap(); st.config.api_url = format!("http://127.0.0.1:{port}"); st.config.api_token = "test".into(); }
        let app = App::new(crate::config::Config { api_url: String::new(), api_token: String::new(), gcp_project: String::new(), gcp_zone: String::new(), repos: Default::default() });
        let mut field = app.model_field_for_task("claude", Some("missing"));
        let mut engine = "claude".to_string();
        let task = Some("missing".to_string());
        let result = handle_new_terminal_session(NewTerminalSessionMut {
            model: &mut field, workspace_id: "remote-ws", session_type: &mut engine, task_id: &task,
            seed_from: &mut None, resume_from: &mut None, active_field: &mut 0,
        }, ctx_no_repos(), &key(KeyCode::Enter));
        let (model, effort) = match result {
            InputOutcome::Submit(SubmitAction::SpawnSessionOnWorkspace { model, effort, .. }) => (model, effort),
            other => panic!("unexpected form outcome: {other:?}"),
        };
        let uid = crate::client_session::tests::test_uid();
        let launched = crate::client_session::rpc_add_session_with_resume(&socket, "op-test", &uid, "remote-ws", "agent", "claude-code", Some("missing"), 80, 24, None, None, model.as_deref(), effort.as_deref());
        let used_api = api_thread.join().unwrap();
        let launched = launched.unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !argv_file.exists() && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(10)); }
        let argv = std::fs::read_to_string(&argv_file).unwrap_or_default();
        let _ = crate::client_session::rpc_kill_session(&socket, "op-test", &uid);
        crate::client_session::tests::stop_test_daemon(&socket, stop, daemon);
        assert!(used_api, "the host must resolve the task omitted from the viewer snapshot");
        assert_eq!(launched.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(launched.effort.as_deref(), Some("high"));
        assert!(argv.contains("--model\nclaude-sonnet-5-5\n"), "{argv}");
        assert!(argv.contains("--effort\nhigh\n"), "{argv}");
    }

    #[test]
    fn add_session_submits_shown_defaults_but_resume_preserves_recorded_settings() {
        let mut session_type = "codex".to_string();
        let mut model = super::super::model_field::ModelField::new("codex");
        let expected_model = model.text.clone();
        let expected_effort = model.effort.clone();
        let mut resume = None;
        let mut submit = |model: &mut super::super::model_field::ModelField, resume: &mut Option<String>| {
            handle_new_terminal_session(
                NewTerminalSessionMut {
                    model, workspace_id: "remote-ws", session_type: &mut session_type,
                    task_id: &None, seed_from: &mut None, resume_from: resume, active_field: &mut 0,
                }, ctx_no_repos(), &key(KeyCode::Enter),
            )
        };
        match submit(&mut model, &mut resume) {
            InputOutcome::Submit(SubmitAction::SpawnSessionOnWorkspace { model, effort, .. }) => {
                // Capture the actual remote RPC, not just the form outcome.
                use cm_daemon::control::{protocol::Response, wire};
                let dir = tempfile::tempdir().unwrap();
                let socket = dir.path().join("remote.sock");
                let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
                let server = std::thread::spawn(move || {
                    let (mut stream, _) = listener.accept().unwrap();
                    let request = wire::read_request(&mut stream).unwrap().unwrap();
                    wire::write_response(&mut stream, &Response::ok(request.id.clone(), serde_json::json!({
                        "session_uid": "ts-aaaa-0", "workspace_id": "remote-ws", "worktree_path": "/remote/worktree"
                    }))).unwrap();
                    request
                });
                crate::client_session::rpc_add_session_with_resume(&socket, "op-test", "ts-aaaa-0", "remote-ws", "agent", "codex", None, 80, 24, None, None, model.as_deref(), effort.as_deref()).unwrap();
                let request = server.join().unwrap();
                assert_eq!(request.method, "add_session");
                assert_eq!(request.params["model"], expected_model);
                assert_eq!(request.params["effort"], expected_effort);
            }
            other => panic!("unexpected {other:?}"),
        }
        model.text = "gpt-6-astra".into();
        model.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        resume = Some("existing-transcript".into());
        match submit(&mut model, &mut resume) {
            InputOutcome::Submit(SubmitAction::SpawnSessionOnWorkspace { model, effort, .. }) => {
                assert_eq!((model, effort), (None, None));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn new_terminal_session_enter_submits_with_payload() {
        let mut session_type = "bash".to_string();
        let task_id = Some("t-123".to_string());
        let mut seed = None;
        let mut active = 0u8;
        let outcome = handle_new_terminal_session(
            NewTerminalSessionMut {
                model: &mut Default::default(),
                workspace_id: "ws-4",
                session_type: &mut session_type,
                task_id: &task_id,
                seed_from: &mut seed,
                resume_from: &mut None,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::SpawnSessionOnWorkspace {
                workspace_id,
                session_type,
                task_id,
                seed_from,
                ..
            }) => {
                assert_eq!(workspace_id, "ws-4");
                assert_eq!(session_type, "bash");
                assert_eq!(task_id, Some("t-123".to_string()));
                assert!(seed_from.is_none());
            }
            other => panic!("expected SpawnSessionOnWorkspace, got {:?}", other),
        }
    }

    #[test]
    fn new_terminal_session_esc_cancels() {
        let mut session_type = "claude".to_string();
        let task_id = None;
        let mut seed = None;
        let mut active = 0u8;
        let outcome = handle_new_terminal_session(
            NewTerminalSessionMut {
                model: &mut Default::default(),
                workspace_id: "ws-0",
                session_type: &mut session_type,
                task_id: &task_id,
                seed_from: &mut seed,
                resume_from: &mut None,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Esc),
        );
        assert_cancel(&outcome);
    }

    // ── NewTerminalSession seed-from (chunk 5) ────────────────────

    #[test]
    fn new_terminal_session_j_on_field_0_clears_seed_from() {
        // Engine change invalidates a previously picked snapshot (picker
        // filters by engine). Must clear seed_from to avoid carrying a
        // claude-code snapshot across to a codex session.
        let mut session_type = "claude".to_string();
        let task_id = None;
        let mut seed: Option<String> = Some("reviewer".into());
        let mut active = 0u8;
        handle_new_terminal_session(
            NewTerminalSessionMut {
                model: &mut Default::default(),
                workspace_id: "ws-0",
                session_type: &mut session_type,
                task_id: &task_id,
                seed_from: &mut seed,
                resume_from: &mut None,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Char('j')),
        );
        assert_eq!(session_type, "codex");
        assert!(seed.is_none(), "engine change should clear seed_from");
    }

    #[test]
    fn new_terminal_session_tab_cycles_field_0_and_1() {
        let mut session_type = "claude".to_string();
        let task_id = None;
        let mut seed: Option<String> = None;
        let mut active = 0u8;
        // Four fields: type, seed, resume, model.
        for expected in [1u8, 2, 3, 0] {
            handle_new_terminal_session(
                NewTerminalSessionMut {
                    model: &mut Default::default(),
                    workspace_id: "ws-0",
                    session_type: &mut session_type,
                    task_id: &task_id,
                    seed_from: &mut seed,
                    resume_from: &mut None,
                    active_field: &mut active,
                },
                ctx_no_repos(),
                &key(KeyCode::Tab),
            );
            assert_eq!(active, expected);
        }
    }

    #[test]
    fn new_terminal_session_enter_on_seed_field_with_bash_is_noop() {
        let mut session_type = "bash".to_string();
        let task_id = None;
        let mut seed: Option<String> = None;
        let mut active = 1u8;
        let outcome = handle_new_terminal_session(
            NewTerminalSessionMut {
                model: &mut Default::default(),
                workspace_id: "ws-0",
                session_type: &mut session_type,
                task_id: &task_id,
                seed_from: &mut seed,
                resume_from: &mut None,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        assert_consumed(&outcome);
    }

    #[test]
    fn new_terminal_session_enter_on_seed_field_with_claude_opens_picker() {
        let mut session_type = "claude".to_string();
        let task_id = Some("t-42".to_string());
        let mut seed: Option<String> = None;
        let mut active = 1u8;
        let outcome = handle_new_terminal_session(
            NewTerminalSessionMut {
                model: &mut Default::default(),
                workspace_id: "ws-9",
                session_type: &mut session_type,
                task_id: &task_id,
                seed_from: &mut seed,
                resume_from: &mut None,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(
                SubmitAction::OpenSnapshotPickerForNewTerminalSession {
                    workspace_id,
                    session_type,
                    task_id,
                    existing_seed_from,
                    ..
                },
            ) => {
                assert_eq!(workspace_id, "ws-9");
                assert_eq!(session_type, "claude");
                assert_eq!(task_id.as_deref(), Some("t-42"));
                assert!(existing_seed_from.is_none());
            }
            other => panic!(
                "expected OpenSnapshotPickerForNewTerminalSession, got {other:?}"
            ),
        }
    }

    #[test]
    fn new_terminal_session_esc_on_seed_field_with_value_clears_seed_only() {
        let mut session_type = "claude".to_string();
        let task_id = None;
        let mut seed: Option<String> = Some("reviewer".into());
        let mut active = 1u8;
        let outcome = handle_new_terminal_session(
            NewTerminalSessionMut {
                model: &mut Default::default(),
                workspace_id: "ws-0",
                session_type: &mut session_type,
                task_id: &task_id,
                seed_from: &mut seed,
                resume_from: &mut None,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Esc),
        );
        assert_consumed(&outcome);
        assert!(seed.is_none());
    }

    #[test]
    fn new_terminal_session_submit_carries_seed_from() {
        let mut session_type = "claude".to_string();
        let task_id = None;
        let mut seed: Option<String> = Some("reviewer".into());
        let mut active = 0u8;
        let outcome = handle_new_terminal_session(
            NewTerminalSessionMut {
                model: &mut Default::default(),
                workspace_id: "ws-1",
                session_type: &mut session_type,
                task_id: &task_id,
                seed_from: &mut seed,
                resume_from: &mut None,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::SpawnSessionOnWorkspace {
                seed_from, ..
            }) => assert_eq!(seed_from.as_deref(), Some("reviewer")),
            other => panic!("expected SpawnSessionOnWorkspace, got {other:?}"),
        }
    }

    /// proper-resume: the A-s form's Resume field round-trips through
    /// the transcript picker — a pick sets `resume_from` (and clears a
    /// snapshot seed, the two being mutually exclusive), a cancel keeps
    /// both as captured.
    #[test]
    fn transcript_pick_sets_resume_from_and_clears_seed() {
        let target = || TranscriptPickTarget::NewTerminalSession {
            workspace_id: "ws-9".into(),
            session_type: "claude".into(),
            task_id: Some("t-9".into()),
            existing_seed_from: Some("snap-A".into()),
            existing_resume_from: Some("old-id".into()),
        };
        match super::rebuild_form_from_transcript_pick(target(), Some("new-id".into())) {
            InputMode::NewTerminalSession { seed_from, resume_from, active_field, task_id, .. } => {
                assert_eq!(resume_from.as_deref(), Some("new-id"));
                assert!(seed_from.is_none(), "a picked transcript supersedes the seed");
                assert_eq!(active_field, 2);
                assert_eq!(task_id.as_deref(), Some("t-9"));
            }
            _ => panic!("expected NewTerminalSession"),
        }
        match super::rebuild_form_from_transcript_pick(target(), None) {
            InputMode::NewTerminalSession { seed_from, resume_from, .. } => {
                assert_eq!(resume_from.as_deref(), Some("old-id"));
                assert_eq!(seed_from.as_deref(), Some("snap-A"));
            }
            _ => panic!("expected NewTerminalSession"),
        }
        // A bind target has no form to return to.
        assert!(matches!(
            super::rebuild_form_from_transcript_pick(
                TranscriptPickTarget::BindSession { workspace_id: "w".into(), session_uid: "u".into(), host: cm_daemon::host_id::HostId::local() },
                None,
            ),
            InputMode::Normal
        ));
        // And the snapshot picker's own round-trip clears resume_from
        // on a PICK but keeps it on cancel.
        let ptarget = || PickerTarget::NewTerminalSession {
            workspace_id: "ws-9".into(),
            session_type: "claude".into(),
            task_id: None,
            existing_seed_from: None,
            existing_resume_from: Some("old-id".into()),
        };
        match super::rebuild_form_from_picker(ptarget(), Some("snap-B".into())) {
            InputMode::NewTerminalSession { seed_from, resume_from, .. } => {
                assert_eq!(seed_from.as_deref(), Some("snap-B"));
                assert!(resume_from.is_none());
            }
            _ => panic!("expected NewTerminalSession"),
        }
        match super::rebuild_form_from_picker(ptarget(), None) {
            InputMode::NewTerminalSession { resume_from, .. } => {
                assert_eq!(resume_from.as_deref(), Some("old-id"));
            }
            _ => panic!("expected NewTerminalSession"),
        }
    }

    /// proper-resume: the A-s form's Resume field — Enter opens the
    /// transcript picker (never for bash), Esc clears a pick, a type
    /// change clears it, and the spawn submit carries it.
    #[test]
    fn new_terminal_session_resume_field_keys() {
        let mut st = "claude".to_string();
        let mut seed: Option<String> = None;
        let mut resume: Option<String> = Some("abc".into());
        let mut field = 2u8;
        macro_rules! st {
            () => {
                NewTerminalSessionMut {
                    model: &mut Default::default(),
                    workspace_id: "ws-1",
                    session_type: &mut st,
                    task_id: &None,
                    seed_from: &mut seed,
                    resume_from: &mut resume,
                    active_field: &mut field,
                }
            };
        }
        let key = |c: KeyCode| CrosstermEvent::Key(KeyEvent::new(c, KeyModifiers::NONE));
        // Enter on the Resume field with a pick present still opens the
        // picker (to change it), carrying the existing value.
        match handle_new_terminal_session(st!(), ctx_no_repos(), &key(KeyCode::Enter)) {
            InputOutcome::Submit(SubmitAction::OpenTranscriptPickerForNewTerminalSession { existing_resume_from, session_type, .. }) => {
                assert_eq!(existing_resume_from.as_deref(), Some("abc"));
                assert_eq!(session_type, "claude");
            }
            other => panic!("expected OpenTranscriptPickerForNewTerminalSession, got {other:?}"),
        }
        // Esc clears the pick instead of cancelling the form.
        assert!(matches!(
            handle_new_terminal_session(st!(), ctx_no_repos(), &key(KeyCode::Esc)),
            InputOutcome::Consumed
        ));
        assert!(resume.is_none());
        // Enter on a spawn field carries resume_from.
        resume = Some("abc".into());
        field = 0;
        match handle_new_terminal_session(st!(), ctx_no_repos(), &key(KeyCode::Enter)) {
            InputOutcome::Submit(SubmitAction::SpawnSessionOnWorkspace { resume_from, .. }) => {
                assert_eq!(resume_from.as_deref(), Some("abc"));
            }
            other => panic!("expected SpawnSessionOnWorkspace, got {other:?}"),
        }
        // A type change drops the pick (it was engine-filtered).
        handle_new_terminal_session(st!(), ctx_no_repos(), &key(KeyCode::Char('j')));
        assert_eq!(st, "codex");
        assert!(resume.is_none());
        // Bash: Enter on the Resume field is a no-op.
        st = "bash".into();
        field = 2;
        assert!(matches!(
            handle_new_terminal_session(st!(), ctx_no_repos(), &key(KeyCode::Enter)),
            InputOutcome::Consumed
        ));
        // Tab wraps over four fields (bash shows the Model row as n/a).
        field = 3;
        handle_new_terminal_session(st!(), ctx_no_repos(), &key(KeyCode::Tab));
        assert_eq!(field, 0);
    }

    /// proper-resume: the transcript picker's keys, and A-e's Transcript
    /// field opening it.
    #[test]
    fn transcript_picker_keys_and_settings_entry() {
        let cands = vec![
            TranscriptCandidate { id: "id-a".into(), modified: std::time::UNIX_EPOCH, size_bytes: 1, preview: String::new(), bound_to: None, rotated_to: None },
            TranscriptCandidate { id: "id-b".into(), modified: std::time::UNIX_EPOCH, size_bytes: 1, preview: String::new(), bound_to: Some(String::new()), rotated_to: None },
        ];
        let key = |c: KeyCode| CrosstermEvent::Key(KeyEvent::new(c, KeyModifiers::NONE));
        let mut sel = 0usize;
        handle_transcript_picker(&cands, &mut sel, ctx_no_repos(), &key(KeyCode::Char('j')));
        assert_eq!(sel, 1);
        handle_transcript_picker(&cands, &mut sel, ctx_no_repos(), &key(KeyCode::Char('j')));
        assert_eq!(sel, 0, "wraps");
        handle_transcript_picker(&cands, &mut sel, ctx_no_repos(), &key(KeyCode::Char('k')));
        assert_eq!(sel, 1, "wraps backwards");
        match handle_transcript_picker(&cands, &mut sel, ctx_no_repos(), &key(KeyCode::Enter)) {
            InputOutcome::Submit(SubmitAction::TranscriptPicked { id }) => assert_eq!(id, "id-b"),
            other => panic!("expected TranscriptPicked, got {other:?}"),
        }
        assert!(matches!(handle_transcript_picker(&cands, &mut sel, ctx_no_repos(), &key(KeyCode::Esc)), InputOutcome::Cancel));
        assert!(matches!(handle_transcript_picker(&[], &mut sel, ctx_no_repos(), &key(KeyCode::Enter)), InputOutcome::Cancel));

        // A-e: Tab reaches field 7 and Enter there opens the picker for
        // the form's row.
        let mut name = "n".to_string();
        let mut idle = "2".to_string();
        let mut burst = "3".to_string();
        let mut hidden = false;
        let mut notify = false;
        let mut gp = false;
        let mut color: Option<String> = None;
        let mut field = 6u8;
        macro_rules! ss {
            () => {
                SessionSettingsMut {
                    is_shell: false,
                    ws_index: 3,
                    session_index: 1,
                    name: &mut name,
                    idle_timeout: &mut idle,
                    burst_threshold: &mut burst,
                    hidden: &mut hidden,
                    notify_on_idle: &mut notify,
                    global_perms: &mut gp,
                    color: &mut color,
                    active_field: &mut field,
                }
            };
        }
        handle_session_settings(ss!(), ctx_no_repos(), &key(KeyCode::Tab));
        assert_eq!(field, 7);
        match handle_session_settings(ss!(), ctx_no_repos(), &key(KeyCode::Enter)) {
            InputOutcome::Submit(SubmitAction::OpenTranscriptPickerForSession { ws_index, session_index }) => {
                assert_eq!((ws_index, session_index), (3, 1));
            }
            other => panic!("expected OpenTranscriptPickerForSession, got {other:?}"),
        }
        handle_session_settings(ss!(), ctx_no_repos(), &key(KeyCode::Tab));
        assert_eq!(field, 0, "wraps after the transcript field");
        handle_session_settings(ss!(), ctx_no_repos(), &key(KeyCode::BackTab));
        assert_eq!(field, 7);
    }

    #[test]
    fn picker_cancel_preserves_existing_seed_from() {
        // Regression for "Picker cancel clears an existing seed_from".
        // The form had seed_from = Some("A"); the user opens the picker
        // to maybe change it, then Escs out. rebuild_form_from_picker
        // with name=None must restore the captured existing value.
        let target = PickerTarget::NewSession {
            engine: LaunchEngine::default(),
            label_text: "task".into(),
            branch_text: "br".into(),
            idle_timeout_text: "30".into(),
            repo_url: "u".into(),
            existing_seed_from: Some("snap-A".into()),
            host_id: cm_daemon::host_id::HostId::local(),
        };
        let mode = super::rebuild_form_from_picker(target, None);
        match mode {
            InputMode::NewSession { seed_from, .. } => {
                assert_eq!(seed_from.as_deref(), Some("snap-A"));
            }
            _ => panic!("expected NewSession"),
        }
    }

    #[test]
    fn picker_select_overwrites_existing_seed_from() {
        let target = PickerTarget::NewTerminalSession {
            workspace_id: "ws-3".into(),
            session_type: "claude".into(),
            task_id: None,
            existing_seed_from: Some("snap-A".into()),
            existing_resume_from: None,
        };
        let mode = super::rebuild_form_from_picker(
            target,
            Some("snap-B".into()),
        );
        match mode {
            InputMode::NewTerminalSession {
                seed_from,
                workspace_id,
                ..
            } => {
                assert_eq!(seed_from.as_deref(), Some("snap-B"));
                assert_eq!(workspace_id, "ws-3");
            }
            _ => panic!("expected NewTerminalSession"),
        }
    }

    #[test]
    fn picker_cancel_with_no_prior_seed_remains_none() {
        // No prior pick → cancel leaves seed_from None (i.e. the new
        // existing-seed_from preservation logic doesn't accidentally
        // inject something).
        let target = PickerTarget::NewSession {
            engine: LaunchEngine::default(),
            label_text: String::new(),
            branch_text: String::new(),
            idle_timeout_text: String::new(),
            repo_url: String::new(),
            existing_seed_from: None,
            host_id: cm_daemon::host_id::HostId::local(),
        };
        let mode = super::rebuild_form_from_picker(target, None);
        match mode {
            InputMode::NewSession { seed_from, .. } => {
                assert!(seed_from.is_none())
            }
            _ => panic!("expected NewSession"),
        }
    }

    #[test]
    fn cleanup_failed_clone_removes_transcript_file() {
        // Regression for "Seeded A-s leaves clone artifacts when spawn
        // fails". If a later step (build_args or spawn) errors after
        // clone_into_session has written the seed transcript, the file
        // must be removed so the next retry isn't blocked by
        // `AlreadyExists` from clone_into_session.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transcript.jsonl");
        std::fs::write(&path, b"seed\n").unwrap();
        let cloned = agent_memory::ClonedSession {
            transcript_id: "tid".into(),
            transcript_path: path.clone(),
            rollback: agent_memory::ClonedRollback::default(),
        };
        assert!(path.exists());
        App::cleanup_failed_clone(&cloned);
        assert!(!path.exists(), "transcript should have been removed");
    }

    #[test]
    fn cleanup_failed_clone_is_idempotent_on_missing_file() {
        // Called twice or against a never-written path: must not panic
        // or surface an error to the user. We're a best-effort cleanup.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("never-existed.jsonl");
        let cloned = agent_memory::ClonedSession {
            transcript_id: "tid".into(),
            transcript_path: path,
            rollback: agent_memory::ClonedRollback::default(),
        };
        App::cleanup_failed_clone(&cloned); // no panic
    }

    #[test]
    fn cleanup_failed_clone_restores_overwritten_memory_files() {
        // End-to-end rollback for the Claude memory-merge case. Build a
        // fake worktree with a user's MEMORY.md, clone a snapshot whose
        // memory dir contains a same-named file (the merge overwrites),
        // then call cleanup_failed_clone and assert the user's original
        // bytes are restored.
        use crate::test_support::home_lock;
        let dir = tempfile::tempdir().unwrap();
        let fake_home = dir.path();
        let worktree = fake_home.join("workspace");
        std::fs::create_dir_all(&worktree).unwrap();

        let projects_dir = fake_home.join(".claude/projects").join(
            worktree
                .to_string_lossy()
                .replace('/', "-")
                .replace('.', "-"),
        );
        let memory_dir = projects_dir.join("memory");
        std::fs::create_dir_all(&memory_dir).unwrap();
        let user_memory = memory_dir.join("MEMORY.md");
        std::fs::write(&user_memory, b"USER ORIGINAL CONTENT").unwrap();

        // Build a snapshot on disk with a competing MEMORY.md.
        let snap_root = fake_home.join(".cm/agent-memories");
        let snap_dir = snap_root.join("reviewer");
        std::fs::create_dir_all(snap_dir.join("memory")).unwrap();
        std::fs::write(
            snap_dir.join("memory/MEMORY.md"),
            b"SNAPSHOT MEMORY",
        )
        .unwrap();
        std::fs::write(snap_dir.join("transcript.jsonl"), b"line\n").unwrap();
        let manifest = serde_json::json!({
            "version": agent_memory::MANIFEST_VERSION,
            "description": "",
            "engine": "claude-code",
            "source_session_uid": "ts-x",
            "source_transcript_id": "tid-1",
            "source_cwd": "/tmp",
            "created_at_unix": 0,
            "transcript_bytes": 5,
            "memory_files": 1,
        });
        std::fs::write(
            snap_dir.join("manifest.json"),
            manifest.to_string(),
        )
        .unwrap();

        let _guard = home_lock();
        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", fake_home) };

        let snap = agent_memory::load("reviewer").unwrap();
        let cloned =
            agent_memory::clone_into_session(&snap, &worktree).unwrap();

        // Sanity: after clone the user's file was overwritten and the
        // transcript exists.
        assert_eq!(
            std::fs::read(&user_memory).unwrap(),
            b"SNAPSHOT MEMORY",
            "clone should have merged snapshot memory over user's file"
        );
        assert!(cloned.transcript_path.exists());

        // Simulate the post-clone failure path.
        App::cleanup_failed_clone(&cloned);

        match prev {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }

        assert!(!cloned.transcript_path.exists(), "transcript removed");
        assert_eq!(
            std::fs::read(&user_memory).unwrap(),
            b"USER ORIGINAL CONTENT",
            "user's MEMORY.md must be byte-restored after cleanup",
        );
    }

    #[test]
    fn cleanup_failed_clone_removes_newly_created_memory_artifacts() {
        // When the worktree had no MEMORY.md before the clone, the file
        // is "newly created" and rollback should remove it (and the
        // memory dir if we created that too). A subsequent unseeded
        // session would then see no snapshot memory at all.
        use crate::test_support::home_lock;
        let dir = tempfile::tempdir().unwrap();
        let fake_home = dir.path();
        let worktree = fake_home.join("workspace");
        std::fs::create_dir_all(&worktree).unwrap();

        let projects_dir = fake_home.join(".claude/projects").join(
            worktree
                .to_string_lossy()
                .replace('/', "-")
                .replace('.', "-"),
        );
        // No memory dir/files yet — fresh worktree.

        let snap_root = fake_home.join(".cm/agent-memories");
        let snap_dir = snap_root.join("primed");
        std::fs::create_dir_all(snap_dir.join("memory")).unwrap();
        std::fs::write(
            snap_dir.join("memory/MEMORY.md"),
            b"SNAPSHOT MEMORY",
        )
        .unwrap();
        std::fs::write(snap_dir.join("transcript.jsonl"), b"line\n").unwrap();
        let manifest = serde_json::json!({
            "version": agent_memory::MANIFEST_VERSION,
            "description": "",
            "engine": "claude-code",
            "source_session_uid": "ts-y",
            "source_transcript_id": "tid-2",
            "source_cwd": "/tmp",
            "created_at_unix": 0,
            "transcript_bytes": 5,
            "memory_files": 1,
        });
        std::fs::write(
            snap_dir.join("manifest.json"),
            manifest.to_string(),
        )
        .unwrap();

        let _guard = home_lock();
        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", fake_home) };

        let snap = agent_memory::load("primed").unwrap();
        let cloned =
            agent_memory::clone_into_session(&snap, &worktree).unwrap();
        let dst_memory = projects_dir.join("memory/MEMORY.md");
        assert_eq!(std::fs::read(&dst_memory).unwrap(), b"SNAPSHOT MEMORY");

        App::cleanup_failed_clone(&cloned);

        match prev {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }

        assert!(
            !dst_memory.exists(),
            "newly-created memory file should be removed"
        );
        assert!(
            !projects_dir.join("memory").exists(),
            "newly-created memory dir should be removed after cleanup"
        );
    }

    #[test]
    fn catalog_open_list_failure_with_picker_restores_form() {
        // Regression: list() failure inside open_snapshot_catalog used
        // to set a toast and return — silently dropping the captured
        // PickerTarget form state. The fix routes through
        // rebuild_form_from_picker, preserving every typed field plus
        // any existing seed_from.
        let target = PickerTarget::NewSession {
            engine: LaunchEngine::default(),
            label_text: "task".into(),
            branch_text: "feat/x".into(),
            idle_timeout_text: "30".into(),
            repo_url: "https://github.com/o/r".into(),
            existing_seed_from: Some("prior-snap".into()),
            host_id: cm_daemon::host_id::HostId::local(),
        };
        let err = agent_memory::SnapshotError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        ));
        let (mode, status) =
            super::catalog_open_outcome(Err(err), Some(target));
        match mode {
            InputMode::NewSession {
                engine,
                label_text,
                branch_text,
                idle_timeout_text,
                repo_url,
                seed_from,
                ..
            } => {
                assert_eq!(engine, LaunchEngine::default());
                assert_eq!(label_text, "task");
                assert_eq!(branch_text, "feat/x");
                assert_eq!(idle_timeout_text, "30");
                assert_eq!(repo_url, "https://github.com/o/r");
                assert_eq!(seed_from.as_deref(), Some("prior-snap"));
            }
            _ => panic!("expected restored NewSession form"),
        }
        let msg = status.expect("error should surface as status_msg");
        assert!(
            msg.contains("Could not list snapshots"),
            "unexpected status: {msg:?}"
        );
    }

    #[test]
    fn catalog_open_list_failure_without_picker_drops_to_normal() {
        let err = agent_memory::SnapshotError::NotFound;
        let (mode, status) = super::catalog_open_outcome(Err(err), None);
        assert!(matches!(mode, InputMode::Normal));
        assert!(status.is_some());
    }

    #[test]
    fn catalog_open_success_filters_by_picker_engine() {
        // Picker for a codex form must only show codex snapshots.
        let snaps = vec![
            agent_memory::Snapshot {
                name: "claude-one".into(),
                dir: std::path::PathBuf::from("/dev/null"),
                manifest: agent_memory::Manifest {
                    version: agent_memory::MANIFEST_VERSION,
                    description: String::new(),
                    engine: Engine::ClaudeCode,
                    source_session_uid: "u".into(),
                    source_transcript_id: "tid".into(),
                    source_cwd: std::path::PathBuf::from("/tmp"),
                    created_at_unix: 0,
                    transcript_bytes: 0,
                    memory_files: 0,
                },
            },
            agent_memory::Snapshot {
                name: "codex-one".into(),
                dir: std::path::PathBuf::from("/dev/null"),
                manifest: agent_memory::Manifest {
                    version: agent_memory::MANIFEST_VERSION,
                    description: String::new(),
                    engine: Engine::Codex,
                    source_session_uid: "u".into(),
                    source_transcript_id: "tid".into(),
                    source_cwd: std::path::PathBuf::from("/tmp"),
                    created_at_unix: 0,
                    transcript_bytes: 0,
                    memory_files: 0,
                },
            },
        ];
        for target in [
            PickerTarget::NewTerminalSession {
                workspace_id: "ws-0".into(),
                session_type: "codex".into(),
                task_id: None,
                existing_seed_from: None,
                existing_resume_from: None,
            },
            PickerTarget::NewSession {
                engine: LaunchEngine::Codex,
                label_text: "task".into(),
                branch_text: String::new(),
                idle_timeout_text: "2".into(),
                repo_url: "https://github.com/a/b".into(),
                existing_seed_from: None,
                host_id: cm_daemon::host_id::HostId::local(),
            },
        ] {
            let (mode, _) = super::catalog_open_outcome(Ok(snaps.clone()), Some(target));
            match mode {
                InputMode::SnapshotCatalog { snapshots, .. } => {
                    assert_eq!(snapshots.len(), 1);
                    assert_eq!(snapshots[0].name, "codex-one");
                }
                _ => panic!("expected SnapshotCatalog"),
            }
        }
    }

    #[test]
    fn validate_seed_loadable_rejects_nonexistent_snapshot() {
        // Pointed at a fresh HOME with no snapshots; `load` returns
        // NotFound, the helper surfaces it as a user-facing error
        // string. `create_local_session` consults this BEFORE
        // `worktree::create_worktree`, so a bad seed name no longer
        // leaves an orphan worktree + branch on disk.
        use crate::test_support::home_lock;
        let dir = tempfile::tempdir().unwrap();
        let _guard = home_lock();
        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", dir.path()) };

        let result = super::validate_seed_loadable("ghost-snapshot");

        match prev {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }

        let msg = result.expect_err("missing snapshot should fail validation");
        assert!(
            msg.starts_with("Snapshot load failed: "),
            "unexpected error message: {msg:?}"
        );
    }

    #[test]
    fn validate_seed_loadable_accepts_real_snapshot() {
        // Counterpart: a real on-disk snapshot returns Ok so the
        // worktree creation proceeds.
        use crate::test_support::home_lock;
        let dir = tempfile::tempdir().unwrap();
        let fake_home = dir.path();
        let snap_root = fake_home.join(".cm/agent-memories");
        let snap_dir = snap_root.join("real");
        std::fs::create_dir_all(&snap_dir).unwrap();
        let manifest = serde_json::json!({
            "version": agent_memory::MANIFEST_VERSION,
            "description": "",
            "engine": "claude-code",
            "source_session_uid": "ts-x",
            "source_transcript_id": "tid-1",
            "source_cwd": "/tmp",
            "created_at_unix": 0,
            "transcript_bytes": 0,
            "memory_files": 0,
        });
        std::fs::write(snap_dir.join("manifest.json"), manifest.to_string())
            .unwrap();
        std::fs::write(snap_dir.join("transcript.jsonl"), b"line\n").unwrap();

        let _guard = home_lock();
        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", fake_home) };

        let result = super::validate_seed_loadable("real");

        match prev {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }

        assert!(result.is_ok(), "real snapshot should pass validation: {result:?}");
    }

    #[test]
    fn picker_round_trip_targets_workspace_by_stable_id() {
        // Regression: PickerTarget::NewTerminalSession used to store a
        // positional ws_index. While the picker was open, backend events
        // (reconcile_tasks) could reorder workspaces and the form would
        // reopen pointing at the wrong slot. After the fix the target
        // carries workspace_id, so the form always reopens on the
        // workspace the user actually invoked the picker from.
        let target = PickerTarget::NewTerminalSession {
            workspace_id: "ws-B".into(),
            session_type: "claude".into(),
            task_id: Some("t-1".into()),
            existing_seed_from: None,
            existing_resume_from: None,
        };

        // Simulate: workspaces were [A, B, C] when picker opened; while
        // the picker was open a reconcile reordered them to [C, B, A].
        // The form's workspace_id must still be ws-B (not whatever sits
        // at index 1 now, which happens to be B in this case but would
        // diverge in other orderings).
        let workspaces = vec![
            ws_fixture("ws-C", &[]),
            ws_fixture("ws-B", &[]),
            ws_fixture("ws-A", &[]),
        ];
        let mode = super::rebuild_form_from_picker(target, Some("snap-X".into()));
        let workspace_id = match mode {
            InputMode::NewTerminalSession {
                workspace_id,
                seed_from,
                ..
            } => {
                assert_eq!(seed_from.as_deref(), Some("snap-X"));
                workspace_id
            }
            _ => panic!("expected NewTerminalSession"),
        };
        // The reopened form still references workspace B by id.
        assert_eq!(workspace_id, "ws-B");
        // And resolving against the reordered vec lands on B's current
        // position — index 1 now (because of the swap), but the lookup
        // would still work even if it had moved further.
        let resolved =
            super::resolve_workspace_by_id(&workspaces, &workspace_id);
        assert_eq!(resolved, Some(1));
        assert_eq!(workspaces[resolved.unwrap()].id, "ws-B");
    }

    #[test]
    fn resolve_workspace_by_id_returns_none_when_workspace_removed() {
        // The "workspace vanished between open and submit" path —
        // spawn_session_on_workspace bails on None rather than spawning
        // into whatever (unrelated) workspace happens to share the
        // old index.
        let workspaces = vec![
            ws_fixture("ws-A", &[]),
            ws_fixture("ws-C", &[]),
        ];
        assert!(
            super::resolve_workspace_by_id(&workspaces, "ws-B").is_none(),
            "lookup must return None for a removed workspace"
        );
    }

    #[test]
    fn picker_target_engine_resolves_per_target() {
        assert_eq!(
            super::picker_target_engine(&PickerTarget::NewSession {
                engine: LaunchEngine::Claude,
                label_text: String::new(),
                branch_text: String::new(),
                idle_timeout_text: String::new(),
                repo_url: String::new(),
                existing_seed_from: None,
                host_id: cm_daemon::host_id::HostId::local(),
            }),
            Some(Engine::ClaudeCode)
        );
        assert_eq!(
            super::picker_target_engine(&PickerTarget::NewTerminalSession {
                workspace_id: "ws-0".into(),
                session_type: "claude".into(),
                task_id: None,
                existing_seed_from: None,
                existing_resume_from: None,
            }),
            Some(Engine::ClaudeCode)
        );
        assert_eq!(
            super::picker_target_engine(&PickerTarget::NewTerminalSession {
                workspace_id: "ws-0".into(),
                session_type: "codex".into(),
                task_id: None,
                existing_seed_from: None,
                existing_resume_from: None,
            }),
            Some(Engine::Codex)
        );
        assert_eq!(
            super::picker_target_engine(&PickerTarget::NewTerminalSession {
                workspace_id: "ws-0".into(),
                session_type: "bash".into(),
                task_id: None,
                existing_seed_from: None,
                existing_resume_from: None,
            }),
            None
        );
    }

    // ── SessionSettings ───────────────────────────────────────────

    fn session_settings_state(
        active: u8,
    ) -> (String, String, String, bool, bool, u8) {
        (
            "label".to_string(),
            "30".to_string(),
            "5".to_string(),
            false,
            false,
            active,
        )
    }

    #[test]
    fn shell_settings_skip_and_refuse_agent_actions() {
        let (mut name, mut idle, mut burst, mut hidden, mut notify, mut active) = session_settings_state(4);
        let mut gp = false;
        let mut color = None;
        macro_rules! settings {
            () => { SessionSettingsMut {
                is_shell: true, ws_index: 0, session_index: 0,
                name: &mut name, idle_timeout: &mut idle, burst_threshold: &mut burst,
                hidden: &mut hidden, notify_on_idle: &mut notify,
                global_perms: &mut gp, color: &mut color, active_field: &mut active,
            } };
        }
        handle_session_settings(settings!(), ctx_no_repos(), &key(KeyCode::Tab));
        assert_eq!(active, 6, "skip agent permissions");
        handle_session_settings(settings!(), ctx_no_repos(), &key(KeyCode::Tab));
        assert_eq!(active, 0, "skip transcript picker");
        active = 5;
        assert!(matches!(handle_session_settings(settings!(), ctx_no_repos(), &key(KeyCode::Char(' '))), InputOutcome::Status(_)));
        assert!(!gp);
        active = 7;
        assert!(matches!(handle_session_settings(settings!(), ctx_no_repos(), &key(KeyCode::Enter)), InputOutcome::Status(_)));
    }

    #[test]
    fn session_settings_tab_cycles_active_field() {
        let (mut name, mut idle, mut burst, mut hidden, mut notify, mut active) =
            session_settings_state(0);
            let mut gp = false;
            let mut color: Option<String> = None;
        let outcome = handle_session_settings(
            SessionSettingsMut {
                is_shell: false,
                ws_index: 1,
                session_index: 2,
                name: &mut name,
                idle_timeout: &mut idle,
                burst_threshold: &mut burst,
                hidden: &mut hidden,
                notify_on_idle: &mut notify,
                global_perms: &mut gp,
                color: &mut color,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Tab),
        );
        assert_consumed(&outcome);
        assert_eq!(active, 1);
    }

    #[test]
    fn session_settings_backspace_pops_name_when_field_zero() {
        let (mut name, mut idle, mut burst, mut hidden, mut notify, mut active) =
            session_settings_state(0);
            let mut gp = false;
            let mut color: Option<String> = None;
        let outcome = handle_session_settings(
            SessionSettingsMut {
                is_shell: false,
                ws_index: 0,
                session_index: 0,
                name: &mut name,
                idle_timeout: &mut idle,
                burst_threshold: &mut burst,
                hidden: &mut hidden,
                notify_on_idle: &mut notify,
                global_perms: &mut gp,
                color: &mut color,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Backspace),
        );
        assert_consumed(&outcome);
        assert_eq!(name, "labe");
    }

    #[test]
    fn session_settings_space_toggles_hidden_when_field_three() {
        let (mut name, mut idle, mut burst, mut hidden, mut notify, mut active) =
            session_settings_state(3);
            let mut gp = false;
            let mut color: Option<String> = None;
        hidden = false;
        let outcome = handle_session_settings(
            SessionSettingsMut {
                is_shell: false,
                ws_index: 0,
                session_index: 0,
                name: &mut name,
                idle_timeout: &mut idle,
                burst_threshold: &mut burst,
                hidden: &mut hidden,
                notify_on_idle: &mut notify,
                global_perms: &mut gp,
                color: &mut color,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Char(' ')),
        );
        assert_consumed(&outcome);
        assert!(hidden);
    }

    #[test]
    fn session_settings_enter_submits_save() {
        let (mut name, mut idle, mut burst, mut hidden, mut notify, mut active) =
            session_settings_state(0);
            let mut gp = false;
            let mut color: Option<String> = None;
        let outcome = handle_session_settings(
            SessionSettingsMut {
                is_shell: false,
                ws_index: 4,
                session_index: 9,
                name: &mut name,
                idle_timeout: &mut idle,
                burst_threshold: &mut burst,
                hidden: &mut hidden,
                notify_on_idle: &mut notify,
                global_perms: &mut gp,
                color: &mut color,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::SaveSessionSettings {
                ws_index,
                session_index,
                name,
                idle_timeout,
                burst_threshold,
                hidden,
                notify_on_idle,
                global_perms: _,
                color: _,
                ..
            }) => {
                assert_eq!(ws_index, 4);
                assert_eq!(session_index, 9);
                assert_eq!(name, "label");
                assert_eq!(idle_timeout, 30);
                assert_eq!(burst_threshold, 5);
                assert!(!hidden);
                assert!(!notify_on_idle);
            }
            other => panic!("expected SaveSessionSettings, got {:?}", other),
        }
    }

    #[test]
    fn session_settings_zero_burst_uses_global_default() {
        let (mut name, mut idle, mut burst, mut hidden, mut notify, mut active) =
            session_settings_state(0);
        burst = String::new();
        let mut gp = false;
        let mut color: Option<String> = None;
        let outcome = handle_session_settings(
            SessionSettingsMut {
                is_shell: false,
                ws_index: 0,
                session_index: 0,
                name: &mut name,
                idle_timeout: &mut idle,
                burst_threshold: &mut burst,
                hidden: &mut hidden,
                notify_on_idle: &mut notify,
                global_perms: &mut gp,
                color: &mut color,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::SaveSessionSettings { burst_threshold, .. }) => {
                assert_eq!(burst_threshold, 3);
            }
            other => panic!("expected SaveSessionSettings, got {:?}", other),
        }
    }

    // ── WorkspaceSettings ─────────────────────────────────────────

    #[test]
    fn workspace_settings_char_appends() {
        let mut name = "foo".to_string();
        let (mut color, mut pinned, mut active) = (None::<String>, false, 0u8);
        let mut section: Option<String> = None;
        let outcome = handle_workspace_settings(
            WorkspaceSettingsMut {
                    anchor: &mut None,
                    anchor_choices: &[],
                workspace_id: "ws-0",
                name: &mut name,
                color: &mut color,
                pinned: &mut pinned,
                section: &mut section,
                tasks: &mut Vec::new(),
                task_at: &mut 0,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Char('x')),
        );
        assert_consumed(&outcome);
        assert_eq!(name, "foox");
    }

    #[test]
    fn workspace_settings_backspace_pops() {
        let mut name = "abc".to_string();
        let (mut color, mut pinned, mut active) = (None::<String>, false, 0u8);
        let mut section: Option<String> = None;
        let outcome = handle_workspace_settings(
            WorkspaceSettingsMut {
                    anchor: &mut None,
                    anchor_choices: &[],
                workspace_id: "ws-0",
                name: &mut name,
                color: &mut color,
                pinned: &mut pinned,
                section: &mut section,
                tasks: &mut Vec::new(),
                task_at: &mut 0,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Backspace),
        );
        assert_consumed(&outcome);
        assert_eq!(name, "ab");
    }

    #[test]
    fn workspace_settings_enter_submits_trimmed_name() {
        let mut name = "  hello  ".to_string();
        let (mut color, mut pinned, mut active) = (None::<String>, false, 0u8);
        let mut section: Option<String> = None;
        let outcome = handle_workspace_settings(
            WorkspaceSettingsMut {
                    anchor: &mut None,
                    anchor_choices: &[],
                workspace_id: "ws-3",
                name: &mut name,
                color: &mut color,
                pinned: &mut pinned,
                section: &mut section,
                tasks: &mut Vec::new(),
                task_at: &mut 0,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::SaveWorkspaceSettings {
                workspace_id,
                name,
                color,
                pinned,
                ..
            }) => {
                assert_eq!(workspace_id, "ws-3");
                assert_eq!(name, "hello");
                assert_eq!(color, None);
                assert!(!pinned);
            }
            other => panic!("expected SaveWorkspaceSettings, got {:?}", other),
        }
    }

    #[test]
    fn workspace_settings_esc_cancels() {
        let mut name = "n".to_string();
        let (mut color, mut pinned, mut active) = (None::<String>, false, 0u8);
        let mut section: Option<String> = None;
        let outcome = handle_workspace_settings(
            WorkspaceSettingsMut {
                    anchor: &mut None,
                    anchor_choices: &[],
                workspace_id: "ws-0",
                name: &mut name,
                color: &mut color,
                pinned: &mut pinned,
                section: &mut section,
                tasks: &mut Vec::new(),
                task_at: &mut 0,
                active_field: &mut active,
            },
            ctx_no_repos(),
            &key(KeyCode::Esc),
        );
        assert_cancel(&outcome);
    }

    // ── SaveSnapshot ──────────────────────────────────────────────

    fn save_snapshot_state<'a>(
        name: &'a mut String,
        desc: &'a mut String,
        active: &'a mut u8,
        error: &'a mut Option<String>,
    ) -> SaveSnapshotMut<'a> {
        SaveSnapshotMut {
            workspace_id: "ws-1",
            session_uid: "uid-1",
            name_text: name,
            description_text: desc,
            active_field: active,
            error,
        }
    }

    #[test]
    fn save_snapshot_char_routes_to_active_field() {
        let mut name = "fo".to_string();
        let mut desc = "ba".to_string();
        let mut active = 0u8;
        let mut error = None;

        let outcome = handle_save_snapshot(
            save_snapshot_state(&mut name, &mut desc, &mut active, &mut error),
            ctx_no_repos(),
            &key(KeyCode::Char('o')),
        );
        assert_consumed(&outcome);
        assert_eq!(name, "foo");
        assert_eq!(desc, "ba");

        active = 1;
        let outcome = handle_save_snapshot(
            save_snapshot_state(&mut name, &mut desc, &mut active, &mut error),
            ctx_no_repos(),
            &key(KeyCode::Char('r')),
        );
        assert_consumed(&outcome);
        assert_eq!(name, "foo");
        assert_eq!(desc, "bar");
    }

    #[test]
    fn save_snapshot_tab_cycles_field_and_clears_error() {
        let mut name = "x".to_string();
        let mut desc = String::new();
        let mut active = 0u8;
        let mut error = Some("prior".to_string());

        let outcome = handle_save_snapshot(
            save_snapshot_state(&mut name, &mut desc, &mut active, &mut error),
            ctx_no_repos(),
            &key(KeyCode::Tab),
        );
        assert_consumed(&outcome);
        assert_eq!(active, 1);
        assert!(error.is_none(), "tab should clear stale error");
    }

    #[test]
    fn save_snapshot_typing_clears_error() {
        let mut name = String::new();
        let mut desc = String::new();
        let mut active = 0u8;
        let mut error = Some("prior".to_string());

        let outcome = handle_save_snapshot(
            save_snapshot_state(&mut name, &mut desc, &mut active, &mut error),
            ctx_no_repos(),
            &key(KeyCode::Char('a')),
        );
        assert_consumed(&outcome);
        assert!(error.is_none(), "typing should clear stale error");
    }

    #[test]
    fn save_snapshot_enter_submits_trimmed() {
        let mut name = "  reviewer-strict  ".to_string();
        let mut desc = "  hello  ".to_string();
        let mut active = 0u8;
        let mut error = None;

        let outcome = handle_save_snapshot(
            SaveSnapshotMut {
                workspace_id: "ws-target",
                session_uid: "uid-target",
                name_text: &mut name,
                description_text: &mut desc,
                active_field: &mut active,
                error: &mut error,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::SaveSnapshot {
                workspace_id,
                session_uid,
                name,
                description,
            }) => {
                assert_eq!(workspace_id, "ws-target");
                assert_eq!(session_uid, "uid-target");
                assert_eq!(name, "reviewer-strict");
                assert_eq!(description, "hello");
            }
            other => panic!("expected SaveSnapshot, got {other:?}"),
        }
    }

    #[test]
    fn resolve_session_by_ids_follows_reordered_workspaces() {
        // Regression for stale-index bug: the modal stores (workspace_id,
        // session_uid). Even after the backend reorders self.workspaces,
        // submit-time resolution must still point at the originally-
        // targeted session — not whatever happens to be at the old index.

        // Initial order: [A, B]. Target = ws-A, uid-A2 → (0, 1).
        let mut workspaces = vec![
            ws_fixture("ws-A", &[("uid-A1", "claude"), ("uid-A2", "claude")]),
            ws_fixture("ws-B", &[("uid-B1", "codex")]),
        ];
        assert_eq!(
            super::resolve_session_by_ids(&workspaces, "ws-A", "uid-A2"),
            Some((0, 1)),
        );

        // Backend swaps order in place: [B, A]. Same IDs → (1, 1).
        workspaces.swap(0, 1);
        assert_eq!(
            super::resolve_session_by_ids(&workspaces, "ws-A", "uid-A2"),
            Some((1, 1)),
        );

        // Target session removed → None (caller toasts and bails).
        let wi_a = workspaces.iter().position(|w| w.id == "ws-A").unwrap();
        workspaces[wi_a].sessions.retain(|s| s.uid != "uid-A2");
        assert!(
            super::resolve_session_by_ids(&workspaces, "ws-A", "uid-A2").is_none()
        );

        // Workspace removed → None.
        workspaces.retain(|w| w.id != "ws-A");
        assert!(
            super::resolve_session_by_ids(&workspaces, "ws-A", "uid-A1").is_none()
        );
    }

    #[test]
    fn session_settings_keep_the_selected_host_after_reorder() {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(), api_token: String::new(),
            gcp_project: String::new(), gcp_zone: String::new(), repos: HashMap::new(),
        });
        let mut ws = ws_fixture("ws", &[("same", "claude"), ("same", "claude")]);
        ws.sessions[0].host_id = cm_daemon::host_id::HostId::new("a");
        ws.sessions[1].host_id = cm_daemon::host_id::HostId::new("b");
        app.workspaces = vec![ws];
        app.cursor = Cursor::Session(0, 1);
        app.open_session_settings();
        app.workspaces[0].sessions.swap(0, 1);
        assert!(app.refresh_session_settings_indices());
        match &app.input_mode {
            InputMode::SessionSettings { ws_index, session_index, .. } =>
                assert_eq!(app.workspaces[*ws_index].sessions[*session_index].host_id.as_str(), "b"),
            _ => panic!("settings unexpectedly closed"),
        }
    }

    #[test]
    fn session_settings_follow_their_session_when_the_sidebar_resorts() {
        // Owner 2026-11-12: recoloring RM-ES2 recolored RM-ES2-473. The form
        // captured positions at open; a task-feed re-sort moved another
        // session into them before Enter. The form now re-finds its uid.
        let mut app = App::new(crate::config::Config {
            api_url: String::new(), api_token: String::new(),
            gcp_project: String::new(), gcp_zone: String::new(), repos: HashMap::new(),
        });
        app.workspaces = vec![
            ws_fixture("ws-A", &[("uid-A1", "claude"), ("uid-A2", "claude")]),
            ws_fixture("ws-B", &[("uid-B1", "claude"), ("uid-B2", "claude")]),
        ];
        app.cursor = Cursor::Session(0, 1);
        app.open_session_settings();
        app.workspaces.swap(0, 1); // the re-sort: (0, 1) is now uid-B2
        assert!(app.refresh_session_settings_indices());
        match &app.input_mode {
            InputMode::SessionSettings { ws_index, session_index, session_uid, .. } => {
                assert_eq!(session_uid, "uid-A2");
                assert_eq!((*ws_index, *session_index), (1, 1));
                assert_eq!(app.workspaces[*ws_index].sessions[*session_index].uid, "uid-A2");
            }
            _ => panic!("form closed"),
        }
        // The session is gone: the form closes instead of saving elsewhere.
        app.workspaces[1].sessions.retain(|s| s.uid != "uid-A2");
        assert!(!app.refresh_session_settings_indices());
        assert!(matches!(app.input_mode, InputMode::Normal));
    }

    /// Build a `Workspace` with the requested `(uid, session_type)` sessions.
    /// Bash sessions are used (no transcript, no PTY work) so the helper
    /// can synthesize them cheaply for resolver-only tests.
    fn ws_fixture(id: &str, sessions: &[(&str, &str)]) -> Workspace {
        use std::collections::HashMap;
        let mut out = Workspace {
            org: None,
            color: None,
            pinned: false,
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
            sessions: Vec::new(),
            tombstones: Vec::new(),
        };
        for (uid, ty) in sessions {
            let session = crate::session::Session::new(
                "/bin/true",
                &[],
                80,
                24,
                None,
                HashMap::new(),
                None,
            )
            .expect("dummy session for fixture");
            out.sessions.push(TerminalSession {
                org: None,
                model: None,
                model_source: None,
                starting_model: None,
                capacity_downgrade_owner_locked: false,
                effort: None,
                effort_source: None,
                color: None,
                uid: (*uid).into(),
                label: (*uid).into(),
                session_type: (*ty).into(),
                session,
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
                task_id: None,
                last_delivery: None,
                notify_on_idle: false,
                global_perms: false,
                pending_enter: None,
                created_at: Instant::now(),
                managed_by_uid: None,
                seeded_from_snapshot: None,
                preserved_last_exit: None,
                host_id: crate::hosts::HostId::local(),
            });
        }
        out
    }

    #[test]
    fn save_snapshot_esc_cancels() {
        let mut name = "x".to_string();
        let mut desc = String::new();
        let mut active = 0u8;
        let mut error = None;
        let outcome = handle_save_snapshot(
            save_snapshot_state(&mut name, &mut desc, &mut active, &mut error),
            ctx_no_repos(),
            &key(KeyCode::Esc),
        );
        assert_cancel(&outcome);
    }

    // ── SnapshotCatalog ───────────────────────────────────────────

    fn fake_snapshot(name: &str) -> agent_memory::Snapshot {
        use agent_memory::{Manifest, Snapshot, MANIFEST_VERSION};
        Snapshot {
            name: name.to_string(),
            dir: std::path::PathBuf::from("/dev/null"),
            manifest: Manifest {
                version: MANIFEST_VERSION,
                description: String::new(),
                engine: Engine::ClaudeCode,
                source_session_uid: "uid".into(),
                source_transcript_id: "tid".into(),
                source_cwd: std::path::PathBuf::from("/tmp"),
                created_at_unix: 0,
                transcript_bytes: 0,
                memory_files: 0,
            },
        }
    }

    fn alt(code: KeyCode) -> CrosstermEvent {
        CrosstermEvent::Key(crossterm::event::KeyEvent::new(
            code,
            KeyModifiers::ALT,
        ))
    }

    #[test]
    fn catalog_jk_wraps_around_list() {
        let mut snaps = vec![fake_snapshot("a"), fake_snapshot("b"), fake_snapshot("c")];
        let mut selected = 0usize;
        let mut mode = CatalogMode::Browse;

        // j j j → wrap back to 0
        for _ in 0..3 {
            handle_snapshot_catalog(
                SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                    snapshots: &mut snaps,
                    selected: &mut selected,
                    mode: &mut mode,
                    picker_target: None,
                    status_msg: &mut None,
                },
                ctx_no_repos(),
                &key(KeyCode::Char('j')),
            );
        }
        assert_eq!(selected, 0);

        // k → wraps to last
        handle_snapshot_catalog(
            SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                snapshots: &mut snaps,
                selected: &mut selected,
                mode: &mut mode,
                picker_target: None,
                status_msg: &mut None,
            },
            ctx_no_repos(),
            &key(KeyCode::Char('k')),
        );
        assert_eq!(selected, 2);
    }

    #[test]
    fn catalog_browse_enter_opens_detail() {
        let mut snaps = vec![fake_snapshot("a")];
        let mut selected = 0usize;
        let mut mode = CatalogMode::Browse;
        let outcome = handle_snapshot_catalog(
            SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                snapshots: &mut snaps,
                selected: &mut selected,
                mode: &mut mode,
                picker_target: None,
                status_msg: &mut None,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        assert_consumed(&outcome);
        assert!(matches!(mode, CatalogMode::Detail { .. }));
    }

    #[test]
    fn catalog_picker_enter_submits_snapshot_name() {
        let mut snaps = vec![fake_snapshot("alpha"), fake_snapshot("beta")];
        let mut selected = 1usize;
        let mut mode = CatalogMode::Browse;
        let outcome = handle_snapshot_catalog(
            SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                snapshots: &mut snaps,
                selected: &mut selected,
                mode: &mut mode,
                picker_target: Some(&PickerTarget::NewSession {
                    engine: LaunchEngine::default(),
                    label_text: String::new(),
                    branch_text: String::new(),
                    idle_timeout_text: String::new(),
                    repo_url: String::new(),
                    existing_seed_from: None,
                    host_id: cm_daemon::host_id::HostId::local(),
                }),
                status_msg: &mut None,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::SnapshotPicked { name }) => {
                assert_eq!(name, "beta");
            }
            other => panic!("expected SnapshotPicked, got {other:?}"),
        }
    }

    #[test]
    fn catalog_browse_r_opens_rename_with_current_name() {
        let mut snaps = vec![fake_snapshot("alpha")];
        let mut selected = 0usize;
        let mut mode = CatalogMode::Browse;
        handle_snapshot_catalog(
            SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                snapshots: &mut snaps,
                selected: &mut selected,
                mode: &mut mode,
                picker_target: None,
                status_msg: &mut None,
            },
            ctx_no_repos(),
            &key(KeyCode::Char('r')),
        );
        match mode {
            CatalogMode::Rename { text, error } => {
                assert_eq!(text, "alpha");
                assert!(error.is_none());
            }
            other => panic!("expected Rename, got {other:?}"),
        }
    }

    #[test]
    fn catalog_browse_d_opens_confirm_delete() {
        let mut snaps = vec![fake_snapshot("alpha")];
        let mut selected = 0usize;
        let mut mode = CatalogMode::Browse;
        handle_snapshot_catalog(
            SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                snapshots: &mut snaps,
                selected: &mut selected,
                mode: &mut mode,
                picker_target: None,
                status_msg: &mut None,
            },
            ctx_no_repos(),
            &key(KeyCode::Char('d')),
        );
        assert!(matches!(mode, CatalogMode::ConfirmDelete));
    }

    #[test]
    fn catalog_picker_disables_rename_and_delete() {
        let mut snaps = vec![fake_snapshot("alpha")];
        let mut selected = 0usize;

        for ch in ['r', 'd'] {
            let mut mode = CatalogMode::Browse;
            handle_snapshot_catalog(
                SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                    snapshots: &mut snaps,
                    selected: &mut selected,
                    mode: &mut mode,
                    picker_target: Some(&PickerTarget::NewSession {
                        engine: LaunchEngine::default(),
                        label_text: String::new(),
                        branch_text: String::new(),
                        idle_timeout_text: String::new(),
                        repo_url: String::new(),
                        existing_seed_from: None,
                        host_id: cm_daemon::host_id::HostId::local(),
                    }),
                    status_msg: &mut None,
                },
                ctx_no_repos(),
                &key(KeyCode::Char(ch)),
            );
            assert!(
                matches!(mode, CatalogMode::Browse),
                "picker mode should ignore `{ch}`, stayed in: {mode:?}"
            );
        }
    }

    #[test]
    fn catalog_alt_z_cancels_from_any_sub_mode() {
        let mut snaps = vec![fake_snapshot("alpha")];
        let mut selected = 0usize;

        for start in [
            CatalogMode::Browse,
            CatalogMode::Detail {
                head: Vec::new(),
                tail: Vec::new(),
            },
            CatalogMode::Rename {
                text: "x".into(),
                error: None,
            },
            CatalogMode::ConfirmDelete,
        ] {
            let mut mode = start;
            let outcome = handle_snapshot_catalog(
                SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                    snapshots: &mut snaps,
                    selected: &mut selected,
                    mode: &mut mode,
                    picker_target: None,
                    status_msg: &mut None,
                },
                ctx_no_repos(),
                &alt(KeyCode::Char('z')),
            );
            assert_cancel(&outcome);
        }
    }

    #[test]
    fn catalog_detail_esc_returns_to_browse() {
        let mut snaps = vec![fake_snapshot("alpha")];
        let mut selected = 0usize;
        let mut mode = CatalogMode::Detail {
            head: Vec::new(),
            tail: Vec::new(),
        };
        handle_snapshot_catalog(
            SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                snapshots: &mut snaps,
                selected: &mut selected,
                mode: &mut mode,
                picker_target: None,
                status_msg: &mut None,
            },
            ctx_no_repos(),
            &key(KeyCode::Esc),
        );
        assert!(matches!(mode, CatalogMode::Browse));
    }

    #[test]
    fn catalog_rename_typing_and_backspace() {
        let mut snaps = vec![fake_snapshot("alpha")];
        let mut selected = 0usize;
        let mut mode = CatalogMode::Rename {
            text: "alp".into(),
            error: Some("prior".into()),
        };
        handle_snapshot_catalog(
            SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                snapshots: &mut snaps,
                selected: &mut selected,
                mode: &mut mode,
                picker_target: None,
                status_msg: &mut None,
            },
            ctx_no_repos(),
            &key(KeyCode::Char('x')),
        );
        match &mode {
            CatalogMode::Rename { text, error } => {
                assert_eq!(text, "alpx");
                assert!(error.is_none(), "typing should clear prior error");
            }
            other => panic!("expected Rename, got {other:?}"),
        }

        handle_snapshot_catalog(
            SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                snapshots: &mut snaps,
                selected: &mut selected,
                mode: &mut mode,
                picker_target: None,
                status_msg: &mut None,
            },
            ctx_no_repos(),
            &key(KeyCode::Backspace),
        );
        match &mode {
            CatalogMode::Rename { text, .. } => assert_eq!(text, "alp"),
            other => panic!("expected Rename, got {other:?}"),
        }
    }

    #[test]
    fn catalog_rename_esc_returns_to_browse() {
        let mut snaps = vec![fake_snapshot("alpha")];
        let mut selected = 0usize;
        let mut mode = CatalogMode::Rename {
            text: "alpha-v2".into(),
            error: None,
        };
        handle_snapshot_catalog(
            SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                snapshots: &mut snaps,
                selected: &mut selected,
                mode: &mut mode,
                picker_target: None,
                status_msg: &mut None,
            },
            ctx_no_repos(),
            &key(KeyCode::Esc),
        );
        assert!(matches!(mode, CatalogMode::Browse));
    }

    #[test]
    fn catalog_confirm_delete_n_returns_to_browse() {
        let mut snaps = vec![fake_snapshot("alpha")];
        let mut selected = 0usize;
        let mut mode = CatalogMode::ConfirmDelete;
        handle_snapshot_catalog(
            SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                snapshots: &mut snaps,
                selected: &mut selected,
                mode: &mut mode,
                picker_target: None,
                status_msg: &mut None,
            },
            ctx_no_repos(),
            &key(KeyCode::Char('n')),
        );
        assert!(matches!(mode, CatalogMode::Browse));
        // List untouched on cancel.
        assert_eq!(snaps.len(), 1);
    }

    #[test]
    fn format_relative_time_buckets() {
        // Pick `now` well above one year so the 1y+ case can subtract
        // cleanly without overflow in the literal computation.
        let one_year_secs: u64 = 60 * 60 * 24 * 365;
        let now: u64 = one_year_secs + 10;
        assert_eq!(super::format_relative_time(now, now), "just now");
        assert_eq!(super::format_relative_time(now - 59, now), "just now");
        assert_eq!(super::format_relative_time(now - 60, now), "1m ago");
        assert_eq!(super::format_relative_time(now - 60 * 59, now), "59m ago");
        assert_eq!(super::format_relative_time(now - 60 * 60, now), "1h ago");
        assert_eq!(super::format_relative_time(now - 60 * 60 * 24, now), "1d ago");
        assert_eq!(
            super::format_relative_time(now - one_year_secs, now),
            "1y+ ago"
        );
        // Saturating subtraction so future timestamps don't panic.
        assert_eq!(super::format_relative_time(now + 5, now), "just now");
    }

    #[test]
    fn truncate_keeps_short_strings_intact() {
        assert_eq!(super::truncate("hello", 10), "hello");
        assert_eq!(super::truncate("hello", 5), "hello");
    }

    #[test]
    fn truncate_inserts_ellipsis_when_too_long() {
        let out = super::truncate("hello world", 6);
        assert_eq!(out.chars().count(), 6);
        assert!(out.ends_with('\u{2026}'));
    }

    #[test]
    fn sanitize_for_display_strips_ansi_and_control_bytes() {
        // ESC + CSI red, then "red", then ESC + CSI reset. All ESCs and
        // control bytes must be stripped — otherwise opening the catalog
        // replays the sequence into the user's terminal.
        let out = super::sanitize_for_display("\x1b[31mred\x1b[0m");
        assert!(!out.contains('\x1b'), "ESC must be stripped: {out:?}");
        assert_eq!(out, "[31mred[0m");

        // C0 controls (other than tab) and DEL are stripped.
        let out = super::sanitize_for_display(
            "a\x00b\x07c\x08d\x0ae\x0df\x7fg",
        );
        assert_eq!(out, "abcdefg");

        // Tab is preserved (it's the one C0 control we let through).
        let out = super::sanitize_for_display("a\tb");
        assert_eq!(out, "a\tb");

        // OSC (ESC ] ... BEL) — ESC and BEL both go, content between
        // remains as inert text. Acceptable: the dangerous part is the
        // ESC that begins the sequence; without it the terminal sees
        // only literal characters.
        let out = super::sanitize_for_display("\x1b]0;title\x07rest");
        assert!(!out.contains('\x1b'));
        assert!(!out.contains('\x07'));
        assert_eq!(out, "]0;titlerest");
    }

    #[test]
    fn read_transcript_head_tail_streams_large_file() {
        // 1000-line transcript. Head should be the first N, tail should
        // be the last N. Function must work without slurping the whole
        // file (covered by code review; the assertion here verifies
        // correctness of the windowing).
        let dir = tempfile::tempdir().unwrap();
        let snap_dir = dir.path().to_path_buf();
        let path = snap_dir.join("transcript.jsonl");
        let mut buf = String::new();
        for i in 0..1000 {
            buf.push_str(&format!("line {i}\n"));
        }
        std::fs::write(&path, buf).unwrap();

        let (head, tail) = super::read_transcript_head_tail(&snap_dir, 5);
        assert_eq!(head.len(), 5);
        assert_eq!(head[0], "line 0");
        assert_eq!(head[4], "line 4");
        assert_eq!(tail.len(), 5);
        assert_eq!(tail[0], "line 995");
        assert_eq!(tail[4], "line 999");
    }

    #[test]
    fn read_transcript_head_tail_no_overlap_for_small_files() {
        // 8 lines, n=5 → head = 0..4, tail = 5..7. (Tail must not
        // include lines already in head.)
        let dir = tempfile::tempdir().unwrap();
        let snap_dir = dir.path().to_path_buf();
        let path = snap_dir.join("transcript.jsonl");
        let buf: String = (0..8).map(|i| format!("L{i}\n")).collect();
        std::fs::write(&path, buf).unwrap();

        let (head, tail) = super::read_transcript_head_tail(&snap_dir, 5);
        assert_eq!(head, vec!["L0", "L1", "L2", "L3", "L4"]);
        assert_eq!(tail, vec!["L5", "L6", "L7"]);
    }

    #[test]
    fn read_transcript_head_tail_empty_when_file_missing() {
        let dir = tempfile::tempdir().unwrap();
        let (head, tail) =
            super::read_transcript_head_tail(dir.path(), 5);
        assert!(head.is_empty());
        assert!(tail.is_empty());
    }

    #[test]
    fn snapshot_rename_error_is_sanitized_on_render() {
        // Render the rename overlay with an ANSI-laced validation error
        // into a TestBackend and inspect the buffer. No ESC byte should
        // appear anywhere on screen — otherwise a paste-injected name
        // that fails `validate_name` would echo its bytes back through
        // the terminal when the error renders.
        //
        // Render methods on `App` for this overlay don't dereference
        // `self`, so we can avoid building a full App by using ratatui's
        // pure widget API directly to construct the same lines the
        // method does and asserting on that. (Tested via the line-build
        // helper below — extracted from the render method so the test
        // can drive it without a Terminal.)
        let lines = rename_overlay_lines("newname", Some("invalid character: '\x1b[31m'"));
        // Flatten all spans into a single text dump.
        let dump: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
            .collect();
        assert!(
            !dump.contains('\x1b'),
            "ESC byte present in rendered text: {dump:?}"
        );
        // Sanitized text is still visible.
        assert!(
            dump.contains("invalid character"),
            "expected the (sanitized) error text on screen, got: {dump:?}"
        );
    }

    #[test]
    fn visible_range_centers_selection_when_possible() {
        // selected=40, total=50, visible=10 → window around 40 with 5
        // items above the selection (half = 10/2 = 5) and 4 after.
        let (start, end) = super::visible_range(40, 50, 10);
        assert_eq!(end - start, 10, "window must be exactly visible-sized");
        assert!(
            start <= 40 && 40 < end,
            "selected 40 must be within window [{start}, {end})"
        );
        assert_eq!(start, 35);
        assert_eq!(end, 45);
    }

    #[test]
    fn visible_range_clamps_at_top() {
        let (start, end) = super::visible_range(0, 50, 10);
        assert_eq!((start, end), (0, 10));
    }

    #[test]
    fn visible_range_clamps_at_bottom() {
        let (start, end) = super::visible_range(49, 50, 10);
        assert_eq!((start, end), (40, 50));
    }

    #[test]
    fn visible_range_fits_whole_list_when_room_allows() {
        let (start, end) = super::visible_range(2, 5, 10);
        assert_eq!((start, end), (0, 5));
    }

    #[test]
    fn visible_range_handles_empty_or_zero_height() {
        assert_eq!(super::visible_range(0, 0, 10), (0, 0));
        assert_eq!(super::visible_range(3, 10, 0), (0, 0));
    }

    #[test]
    fn catalog_delete_failure_preserves_list_and_surfaces_error() {
        // Construct an in-memory snapshot list whose entries don't exist
        // on disk under HOME. `agent_memory::delete` returns NotFound;
        // the handler must keep the list intact and set status_msg
        // instead of silently blanking the list via list().unwrap_or_default().
        use crate::test_support::home_lock;
        let dir = tempfile::tempdir().unwrap();
        let fake_home = dir.path();

        let mut snaps = vec![fake_snapshot("ghost"), fake_snapshot("other")];
        let mut selected = 0usize;
        let mut mode = CatalogMode::ConfirmDelete;
        let mut status: Option<String> = None;

        let _guard = home_lock();
        let prev = std::env::var_os("HOME");
        unsafe { std::env::set_var("HOME", fake_home) };
        let outcome = handle_snapshot_catalog(
            SnapshotCatalogMut {
                    store: &agent_memory::SnapshotStore::Local,
                snapshots: &mut snaps,
                selected: &mut selected,
                mode: &mut mode,
                picker_target: None,
                status_msg: &mut status,
            },
            ctx_no_repos(),
            &key(KeyCode::Char('y')),
        );
        match prev {
            Some(v) => unsafe { std::env::set_var("HOME", v) },
            None => unsafe { std::env::remove_var("HOME") },
        }

        assert_consumed(&outcome);
        assert_eq!(snaps.len(), 2, "list must be preserved on delete failure");
        assert_eq!(snaps[0].name, "ghost");
        assert!(matches!(mode, CatalogMode::Browse));
        let msg = status.expect("status_msg should be set on delete failure");
        assert!(
            msg.starts_with("Delete failed: "),
            "expected delete-failure status, got: {msg:?}"
        );
    }

    // ── WorkspaceSettings: the task fields ────────────────────────
    // The task subheader's form merged into the workspace's (2026-11-05):
    // fields 4-7 (task name, lead, default models) edit the task the
    // workspace row stands for.

    fn task_edit(id: &str, name: &str) -> WorkspaceTaskEdit {
        WorkspaceTaskEdit {
            task_id: id.to_string(),
            name: name.to_string(),
            orig_name: name.to_string(),
            lead: None,
            lead_choices: vec![("owner".into(), "Owner".into()), ("ts-1-0".into(), "agent".into())],
            lead_pinned: None,
            models: Default::default(),
        }
    }

    fn workspace_form(
        tasks: &mut Vec<WorkspaceTaskEdit>,
        task_at: &mut usize,
        active: &mut u8,
        keys: &[KeyCode],
    ) -> InputOutcome {
        let mut name = "ws".to_string();
        let (mut color, mut pinned) = (None::<String>, false);
        let mut section: Option<String> = None;
        let mut outcome = InputOutcome::Consumed;
        for code in keys {
            outcome = handle_workspace_settings(
                WorkspaceSettingsMut {
                    anchor: &mut None,
                    anchor_choices: &[],
                    workspace_id: "ws-task",
                    name: &mut name,
                    color: &mut color,
                    pinned: &mut pinned,
                    section: &mut section,
                    tasks: &mut *tasks,
                    task_at: &mut *task_at,
                    active_field: &mut *active,
                },
                ctx_no_repos(),
                &key(*code),
            );
        }
        outcome
    }

    #[test]
    fn workspace_settings_tab_reaches_the_task_fields_only_with_a_task() {
        let (mut at, mut active) = (0usize, 3u8);
        workspace_form(&mut Vec::new(), &mut at, &mut active, &[KeyCode::Tab]);
        assert_eq!(active, 8, "no task: display anchor follows the section");
        workspace_form(&mut Vec::new(), &mut at, &mut active, &[KeyCode::Tab]);
        assert_eq!(active, 0, "the display anchor wraps to the workspace name");
        let mut tasks = vec![task_edit("t1", "one")];
        let mut active = 3u8;
        workspace_form(&mut tasks, &mut at, &mut active, &[KeyCode::Tab]);
        assert_eq!(active, 4, "the task name follows the section");
        workspace_form(&mut tasks, &mut at, &mut active, &[KeyCode::Tab; 5]);
        assert_eq!(active, 0, "task fields plus display anchor, wrapping");
    }

    #[test]
    fn workspace_settings_edits_and_saves_the_task_name_and_lead() {
        let mut tasks = vec![task_edit("t1", "abc")];
        let (mut at, mut active) = (0usize, 4u8);
        workspace_form(
            &mut tasks,
            &mut at,
            &mut active,
            &[KeyCode::Backspace, KeyCode::Char('z'), KeyCode::Tab, KeyCode::Right],
        );
        assert_eq!(tasks[0].name, "abz");
        assert_eq!(tasks[0].lead.as_deref(), Some("owner"), "→ from auto: Owner first");
        match workspace_form(&mut tasks, &mut at, &mut active, &[KeyCode::Enter]) {
            InputOutcome::Submit(SubmitAction::SaveWorkspaceSettings { tasks, .. }) => {
                assert_eq!(tasks.len(), 1);
                assert_eq!(tasks[0].task_id, "t1");
                assert_eq!(tasks[0].name.as_deref(), Some("abz"));
                assert_eq!(tasks[0].lead, Some(Some("owner".to_string())));
            }
            other => panic!("expected SaveWorkspaceSettings, got {:?}", other),
        }
    }

    #[test]
    fn workspace_settings_saves_no_task_change_when_nothing_changed() {
        let mut tasks = vec![task_edit("t1", "abc")];
        let (mut at, mut active) = (0usize, 0u8);
        match workspace_form(&mut tasks, &mut at, &mut active, &[KeyCode::Enter]) {
            InputOutcome::Submit(SubmitAction::SaveWorkspaceSettings { tasks, .. }) => {
                assert!(tasks.is_empty(), "an untouched task is not saved");
            }
            other => panic!("expected SaveWorkspaceSettings, got {:?}", other),
        }
    }

    #[test]
    fn workspace_settings_left_right_on_the_task_field_picks_a_co_tenant_task() {
        let mut tasks = vec![task_edit("t1", "one"), task_edit("t2", "two")];
        let (mut at, mut active) = (0usize, 4u8);
        workspace_form(&mut tasks, &mut at, &mut active, &[KeyCode::Right, KeyCode::Char('!')]);
        assert_eq!(at, 1);
        assert_eq!((tasks[0].name.as_str(), tasks[1].name.as_str()), ("one", "two!"));
        workspace_form(&mut tasks, &mut at, &mut active, &[KeyCode::Right]);
        assert_eq!(at, 0, "wraps");
        workspace_form(&mut tasks, &mut at, &mut active, &[KeyCode::Left]);
        assert_eq!(at, 1);
        match workspace_form(&mut tasks, &mut at, &mut active, &[KeyCode::Enter]) {
            InputOutcome::Submit(SubmitAction::SaveWorkspaceSettings { tasks, .. }) => {
                let ids: Vec<&str> = tasks.iter().map(|t| t.task_id.as_str()).collect();
                assert_eq!(ids, ["t2"], "only the edited task");
                assert_eq!(tasks[0].name.as_deref(), Some("two!"));
            }
            other => panic!("expected SaveWorkspaceSettings, got {:?}", other),
        }
        // With one task, ←/→ on the name field do nothing.
        let mut one = vec![task_edit("t1", "one")];
        let mut at = 0usize;
        workspace_form(&mut one, &mut at, &mut active, &[KeyCode::Right]);
        assert_eq!((at, one[0].name.as_str()), (0, "one"));
    }

    #[test]
    fn workspace_settings_space_on_color_field_is_left_to_the_grid() {
        // The App-level color grid opens on this key before the form
        // handler sees it (`color_grid.rs`); the handler itself must neither
        // cycle the color nor type the space into a name.
        let mut tasks = vec![task_edit("t1", "abc")];
        let (mut at, mut active) = (0usize, 1u8);
        workspace_form(&mut tasks, &mut at, &mut active, &[KeyCode::Char(' ')]);
        assert_eq!(tasks[0].name, "abc");
        assert_eq!(active, 1);
    }

    // ── WorkflowLaunchConfirm ─────────────────────────────────────

    fn make_slot() -> WorkflowSlotChoice {
        WorkflowSlotChoice {
            role: "worker".to_string(),
            options: vec![
                WorkflowSlotSource::New(Engine::ClaudeCode),
                WorkflowSlotSource::New(Engine::Codex),
            ],
            option_index: 0,
        }
    }

    #[test]
    fn workflow_launch_down_advances_active_slot() {
        let mut slots = vec![make_slot()];
        let mut active = 0usize;
        let mut goal = String::new();
        let outcome = handle_workflow_launch_confirm(
            WorkflowLaunchConfirmMut {
                ws_id: "ws-1",
                workflow_name: "feedback",
                slots: &mut slots,
                active_slot: &mut active,
                goal: &mut goal,
                cursor_task_id: None,
            },
            ctx_no_repos(),
            &key(KeyCode::Down),
        );
        assert_consumed(&outcome);
        // positions = slots.len() + 1 = 2; from 0 → 1 (the goal field).
        assert_eq!(active, 1);
    }

    #[test]
    fn workflow_launch_backspace_pops_goal_when_focused() {
        let mut slots = vec![make_slot()];
        let mut active = slots.len(); // goal-focused
        let mut goal = "ab".to_string();
        let outcome = handle_workflow_launch_confirm(
            WorkflowLaunchConfirmMut {
                ws_id: "ws-0",
                workflow_name: "feedback",
                slots: &mut slots,
                active_slot: &mut active,
                goal: &mut goal,
                cursor_task_id: None,
            },
            ctx_no_repos(),
            &key(KeyCode::Backspace),
        );
        assert_consumed(&outcome);
        assert_eq!(goal, "a");
    }

    #[test]
    fn workflow_launch_enter_submits_with_optional_goal() {
        let mut slots = vec![make_slot()];
        let mut active = slots.len();
        let mut goal = "  refactor the parser  ".to_string();
        let outcome = handle_workflow_launch_confirm(
            WorkflowLaunchConfirmMut {
                ws_id: "ws-5",
                workflow_name: "feedback",
                slots: &mut slots,
                active_slot: &mut active,
                goal: &mut goal,
                cursor_task_id: None,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::LaunchWorkflow {
                ws_id,
                workflow_name,
                slots: launched_slots,
                goal,
                cursor_task_id: _,
            }) => {
                assert_eq!(ws_id, "ws-5");
                assert_eq!(workflow_name, "feedback");
                assert_eq!(launched_slots.len(), 1);
                assert_eq!(goal.as_deref(), Some("refactor the parser"));
            }
            other => panic!("expected LaunchWorkflow, got {:?}", other),
        }
    }

    #[test]
    fn workflow_launch_esc_cancels() {
        let mut slots = vec![make_slot()];
        let mut active = 0usize;
        let mut goal = String::new();
        let outcome = handle_workflow_launch_confirm(
            WorkflowLaunchConfirmMut {
                ws_id: "ws-0",
                workflow_name: "feedback",
                slots: &mut slots,
                active_slot: &mut active,
                goal: &mut goal,
                cursor_task_id: None,
            },
            ctx_no_repos(),
            &key(KeyCode::Esc),
        );
        assert_cancel(&outcome);
    }

    // Phase 3 (doc/existing-session-binding.md): an `Existing` selection in the
    // launch modal threads `role -> daemon_session_uid` into the launch; a
    // `New` selection sends no entry for that role. The handler emits the slots
    // on submit; `slots_to_role_sessions` (called inside
    // `launch_workflow_via_daemon`) maps them against the workspace's per-index
    // daemon uids. Asserted on the daemon uid, NOT the local UI handle.
    #[test]
    fn workflow_launch_existing_slot_maps_to_role_sessions() {
        // worker: eligible role offering [New(claude), Existing(0)] with the
        // existing session selected. reviewer: a New-only slot (e.g. an
        // ineligible role) — must contribute no binding.
        let worker = WorkflowSlotChoice {
            role: "worker".to_string(),
            options: vec![
                WorkflowSlotSource::New(Engine::ClaudeCode),
                WorkflowSlotSource::Existing(0),
            ],
            option_index: 1, // Existing(0) selected
        };
        let reviewer = WorkflowSlotChoice {
            role: "reviewer".to_string(),
            options: vec![WorkflowSlotSource::New(Engine::ClaudeCode)],
            option_index: 0, // New selected
        };
        let mut slots = vec![worker, reviewer];
        let mut active = slots.len(); // goal-focused, so Enter submits
        let mut goal = String::new();
        let outcome = handle_workflow_launch_confirm(
            WorkflowLaunchConfirmMut {
                ws_id: "ws-7",
                workflow_name: "feedback",
                slots: &mut slots,
                active_slot: &mut active,
                goal: &mut goal,
                cursor_task_id: None,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        let launched = match outcome {
            InputOutcome::Submit(SubmitAction::LaunchWorkflow { slots, .. }) => slots,
            other => panic!("expected LaunchWorkflow, got {:?}", other),
        };
        // Two daemon-owned sessions in the workspace; index 0 (selected by the
        // worker slot) carries this uid. The map is keyed on the DAEMON uid.
        let session_uids = vec![
            Some("daemon-uid-worker".to_string()),
            Some("daemon-uid-other".to_string()),
        ];
        let map = slots_to_role_sessions(&launched, &session_uids);
        // Exactly the worker is bound, to the daemon uid at the selected index;
        // the New reviewer slot produces no entry.
        assert_eq!(map.len(), 1);
        assert_eq!(map.get("worker").map(String::as_str), Some("daemon-uid-worker"));
        assert!(!map.contains_key("reviewer"));

        // And with NO Existing slots selected (all New), the map is empty —
        // byte-identical to the pre-Phase-3 fresh-spawn launch.
        let all_new = vec![
            WorkflowSlotChoice {
                role: "worker".to_string(),
                options: vec![
                    WorkflowSlotSource::New(Engine::ClaudeCode),
                    WorkflowSlotSource::Existing(0),
                ],
                option_index: 0, // New selected
            },
            WorkflowSlotChoice {
                role: "reviewer".to_string(),
                options: vec![WorkflowSlotSource::New(Engine::ClaudeCode)],
                option_index: 0,
            },
        ];
        assert!(slots_to_role_sessions(&all_new, &session_uids).is_empty());
    }

    // Phase 3: an `Existing(si)` selection pointing at a session WITHOUT a
    // daemon uid (a purely TUI-local session, or an index that no longer
    // resolves) contributes no binding — the daemon then fresh-spawns the role
    // rather than receiving an unbindable uid.
    #[test]
    fn workflow_launch_existing_slot_without_daemon_uid_is_dropped() {
        let slots = vec![WorkflowSlotChoice {
            role: "worker".to_string(),
            options: vec![
                WorkflowSlotSource::New(Engine::ClaudeCode),
                WorkflowSlotSource::Existing(0),
            ],
            option_index: 1, // Existing(0) selected
        }];
        // Session 0 has no daemon uid (local-only); index 1 doesn't exist.
        let session_uids = vec![None];
        assert!(slots_to_role_sessions(&slots, &session_uids).is_empty());

        let slots_oob = vec![WorkflowSlotChoice {
            role: "worker".to_string(),
            options: vec![
                WorkflowSlotSource::New(Engine::ClaudeCode),
                WorkflowSlotSource::Existing(5),
            ],
            option_index: 1,
        }];
        assert!(slots_to_role_sessions(&slots_oob, &session_uids).is_empty());
    }

    // Engine choice ("new claude" vs "new codex"): a `New(engine)` selection that
    // DIFFERS from the role's TOML default (always options[0]) threads a
    // `role -> engine` override; an unchanged default — or an `Existing` binding,
    // which keeps the bound session's own engine — contributes nothing, so a
    // default launch stays byte-identical on the wire.
    #[test]
    fn workflow_launch_engine_override_maps_only_non_default_new_slots() {
        let slots = vec![
            // claude-default role cycled to the codex alternate → override.
            WorkflowSlotChoice {
                role: "worker".to_string(),
                options: vec![
                    WorkflowSlotSource::New(Engine::ClaudeCode),
                    WorkflowSlotSource::New(Engine::Codex),
                ],
                option_index: 1,
            },
            // codex-default role cycled to the claude alternate → override.
            WorkflowSlotChoice {
                role: "reviewer".to_string(),
                options: vec![
                    WorkflowSlotSource::New(Engine::Codex),
                    WorkflowSlotSource::New(Engine::ClaudeCode),
                ],
                option_index: 1,
            },
            // claude-default role left at its default → NO override.
            WorkflowSlotChoice {
                role: "manager".to_string(),
                options: vec![
                    WorkflowSlotSource::New(Engine::ClaudeCode),
                    WorkflowSlotSource::New(Engine::Codex),
                ],
                option_index: 0,
            },
            // Existing binding selected → engine comes from the bound session,
            // never overridden here.
            WorkflowSlotChoice {
                role: "auditor".to_string(),
                options: vec![
                    WorkflowSlotSource::New(Engine::ClaudeCode),
                    WorkflowSlotSource::Existing(0),
                ],
                option_index: 1,
            },
        ];
        let map = slots_to_role_engines(&slots);
        assert_eq!(map.len(), 2);
        assert_eq!(map.get("worker").map(String::as_str), Some("codex"));
        assert_eq!(map.get("reviewer").map(String::as_str), Some("claude-code"));
        assert!(!map.contains_key("manager"));
        assert!(!map.contains_key("auditor"));
    }

    // ── WorkflowPicker ────────────────────────────────────────────

    #[test]
    fn workflow_picker_j_advances_selection_with_wraparound() {
        let names = vec!["a".to_string(), "b".to_string()];
        let mut selected = 1usize;
        let outcome = handle_workflow_picker(
            WorkflowPickerMut {
                ws_id: "ws-0",
                focused_si: None,
                names: &names,
                selected: &mut selected,
                cursor_task_id: None,
            },
            ctx_no_repos(),
            &key(KeyCode::Char('j')),
        );
        assert_consumed(&outcome);
        assert_eq!(selected, 0);
    }

    #[test]
    fn workflow_picker_enter_submits_selected_name() {
        let names = vec!["alpha".to_string(), "beta".to_string()];
        let mut selected = 1usize;
        let outcome = handle_workflow_picker(
            WorkflowPickerMut {
                ws_id: "ws-7",
                focused_si: Some(2),
                names: &names,
                selected: &mut selected,
                cursor_task_id: None,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::EnterWorkflowLaunchConfirm {
                ws_id,
                focused_si,
                workflow_name,
                cursor_task_id: _,
            }) => {
                assert_eq!(ws_id, "ws-7");
                assert_eq!(focused_si, Some(2));
                assert_eq!(workflow_name, "beta");
            }
            other => panic!("expected EnterWorkflowLaunchConfirm, got {:?}", other),
        }
    }

    #[test]
    fn workflow_picker_enter_with_empty_names_submits_none() {
        let names: Vec<String> = vec![];
        let mut selected = 0usize;
        let outcome = handle_workflow_picker(
            WorkflowPickerMut {
                ws_id: "ws-0",
                focused_si: None,
                names: &names,
                selected: &mut selected,
                cursor_task_id: None,
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        // Pre-extraction behavior: out-of-bounds selection still closes
        // the modal, just without firing the side effect.
        assert!(matches!(
            outcome,
            InputOutcome::Submit(SubmitAction::None)
        ));
    }

    // ── WorkflowHistory ───────────────────────────────────────────

    #[test]
    fn workflow_history_q_cancels() {
        let outcome = handle_workflow_history(ctx_no_repos(), &key(KeyCode::Char('q')));
        assert_cancel(&outcome);
    }

    #[test]
    fn workflow_history_other_key_consumes() {
        let outcome = handle_workflow_history(ctx_no_repos(), &key(KeyCode::Char('x')));
        assert_consumed(&outcome);
    }

    // ── Confirm ───────────────────────────────────────────────────

    #[test]
    fn background_recovery_requires_explicit_y_and_preserves_identity() {
        let host = crate::hosts::HostId::new("sessions");
        let identity = serde_json::json!({"uid":"ts-x","native_id":"exact", "pid":42});
        let action = ConfirmAction::BackgroundRecovery { uid: "ts-x".into(), host: host.clone(), identity: identity.clone(), prompt: "details".into() };
        assert_consumed(&handle_confirm(&action, ctx_no_repos(), &key(KeyCode::Enter)));
        assert_cancel(&handle_confirm(&action, ctx_no_repos(), &key(KeyCode::Esc)));
        match handle_confirm(&action, ctx_no_repos(), &key(KeyCode::Char('y'))) {
            InputOutcome::Submit(SubmitAction::BackgroundRecovery { uid, host: got_host, identity: got, .. }) => {
                assert_eq!(uid, "ts-x");
                assert_eq!(got_host, host);
                assert_eq!(got, identity);
            }
            other => panic!("expected confirmed recovery, got {other:?}"),
        }
        let reconcile = ConfirmAction::ReconcileBackground { uid: "ts-x".into(), host, identity, prompt: "details".into() };
        assert_consumed(&handle_confirm(&reconcile, ctx_no_repos(), &key(KeyCode::Enter)));
        assert!(matches!(handle_confirm(&reconcile, ctx_no_repos(), &key(KeyCode::Char('y'))), InputOutcome::Submit(SubmitAction::ReconcileBackground { .. })));
    }

    #[test]
    fn confirm_y_submits_mark_done() {
        let outcome = handle_confirm(
            &ConfirmAction::MarkDone,
            ctx_no_repos(),
            &key(KeyCode::Char('y')),
        );
        assert!(matches!(
            outcome,
            InputOutcome::Submit(SubmitAction::MarkActiveDone)
        ));
    }

    #[test]
    fn confirm_capital_y_submits_delete() {
        let outcome = handle_confirm(
            &ConfirmAction::Delete,
            ctx_no_repos(),
            &key(KeyCode::Char('Y')),
        );
        assert!(matches!(
            outcome,
            InputOutcome::Submit(SubmitAction::DeleteActive)
        ));
    }

    #[test]
    fn confirm_n_cancels() {
        let outcome = handle_confirm(
            &ConfirmAction::MarkDone,
            ctx_no_repos(),
            &key(KeyCode::Char('n')),
        );
        assert_cancel(&outcome);
    }

    #[test]
    fn confirm_esc_cancels() {
        let outcome = handle_confirm(
            &ConfirmAction::MarkDone,
            ctx_no_repos(),
            &key(KeyCode::Esc),
        );
        assert_cancel(&outcome);
    }

    #[test]
    fn confirm_enter_routes_stop_workflow_run_id() {
        let outcome = handle_confirm(
            &ConfirmAction::StopWorkflow {
                run_id: "run-abc".to_string(),
            },
            ctx_no_repos(),
            &key(KeyCode::Enter),
        );
        match outcome {
            InputOutcome::Submit(SubmitAction::StopWorkflow { run_id }) => {
                assert_eq!(run_id, "run-abc");
            }
            other => panic!("expected StopWorkflow, got {:?}", other),
        }
    }
}

#[cfg(test)]
mod past_workspace_search_tests {
    //! A-O picker type-to-filter: matcher ranking + key handling.
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn cand(id: &str, fields: &[&str]) -> PastCandidate {
        PastCandidate {
            ws_id: id.into(),
            display: id.into(),
            worktree_path: None,
            worktree_exists: None,
            last_exited_at: 0.0,
            search_fields: PastCandidate::search_fields_from(fields.iter().copied()),
            note: None,
        }
    }

    /// Newest-first order, as `open_past_workspace_picker` sorts them.
    fn cands() -> Vec<PastCandidate> {
        vec![
            cand("ws-newest", &["Billing-api", "local"]),
            cand("ws-mid", &["scraper", "/home/x/wt/api-gateway", "sessions"]),
            cand("ws-old", &["api-docs", "sessions"]),
            cand("ws-oldest", &["notes", "local"]),
        ]
    }

    fn ev(code: KeyCode, mods: KeyModifiers) -> CrosstermEvent {
        CrosstermEvent::Key(KeyEvent::new(code, mods))
    }

    fn press(
        c: &[PastCandidate],
        q: &mut String,
        sel: &mut usize,
        code: KeyCode,
        mods: KeyModifiers,
    ) -> InputOutcome {
        handle_past_workspace_picker(
            c,
            q,
            sel,
            InputCtx { repo_urls: &[], host_ids: &[], section_ids: &[], antigravity: false },
            &ev(code, mods),
        )
    }

    fn reopened(o: InputOutcome) -> Option<String> {
        match o {
            InputOutcome::Submit(SubmitAction::ReopenPastWorkspace { ws_id }) => Some(ws_id),
            _ => None,
        }
    }

    #[test]
    fn empty_query_keeps_everything_newest_first() {
        assert_eq!(past_workspace_match_indices("", &cands()), vec![0, 1, 2, 3]);
        assert_eq!(past_workspace_match_indices("   ", &cands()), vec![0, 1, 2, 3]);
    }

    #[test]
    fn prefix_ranks_first_then_substring_each_newest_first() {
        // "api": ws-old has a field starting with it (prefix); ws-newest
        // ("billing-api") and ws-mid (path) only contain it.
        assert_eq!(past_workspace_match_indices("api", &cands()), vec![2, 0, 1]);
        // Case-insensitive on both sides; host matches too.
        assert_eq!(past_workspace_match_indices("SESSIONS", &cands()), vec![1, 2]);
        assert!(past_workspace_match_indices("zzz", &cands()).is_empty());
    }

    #[test]
    fn filter_scales_to_thousands_of_rows() {
        let many: Vec<PastCandidate> = (0..3000)
            .map(|i| {
                let name = format!("workspace-{i}");
                cand(&format!("ws-{i}"), &[name.as_str(), "sessions"])
            })
            .collect();
        let hits = past_workspace_match_indices("workspace-299", &many);
        // workspace-299 and workspace-2990..2999, all prefix, in input order.
        assert_eq!(hits.len(), 11);
        assert_eq!(hits[0], 299);
        assert!(hits.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn typing_edits_query_including_letters_that_used_to_be_keys() {
        let c = cands();
        let (mut q, mut sel) = (String::new(), 2usize);
        for ch in ['q', 'j', 'k'] {
            assert!(matches!(
                press(&c, &mut q, &mut sel, KeyCode::Char(ch), KeyModifiers::empty()),
                InputOutcome::Consumed
            ));
        }
        assert_eq!(q, "qjk");
        assert_eq!(sel, 0, "typing resets the selection");
        // Shifted chars type too; Alt-chords don't.
        press(&c, &mut q, &mut sel, KeyCode::Char('X'), KeyModifiers::SHIFT);
        press(&c, &mut q, &mut sel, KeyCode::Char('z'), KeyModifiers::ALT);
        assert_eq!(q, "qjkX");
        press(&c, &mut q, &mut sel, KeyCode::Backspace, KeyModifiers::empty());
        assert_eq!(q, "qjk");
    }

    #[test]
    fn esc_clears_query_first_then_closes() {
        let c = cands();
        let (mut q, mut sel) = ("api".to_string(), 1usize);
        assert!(matches!(
            press(&c, &mut q, &mut sel, KeyCode::Esc, KeyModifiers::empty()),
            InputOutcome::Consumed
        ));
        assert!(q.is_empty());
        assert_eq!(sel, 0);
        assert!(matches!(
            press(&c, &mut q, &mut sel, KeyCode::Esc, KeyModifiers::empty()),
            InputOutcome::Cancel
        ));
    }

    #[test]
    fn movement_wraps_within_filtered_view_and_enter_reopens_it() {
        let c = cands();
        let (mut q, mut sel) = ("api".to_string(), 0usize); // view: [2, 0, 1]
        let none = KeyModifiers::empty();
        press(&c, &mut q, &mut sel, KeyCode::Down, none);
        assert_eq!(sel, 1);
        press(&c, &mut q, &mut sel, KeyCode::Char('j'), KeyModifiers::CONTROL);
        assert_eq!(sel, 2);
        press(&c, &mut q, &mut sel, KeyCode::Down, none);
        assert_eq!(sel, 0, "wraps at the filtered length, not the full list");
        press(&c, &mut q, &mut sel, KeyCode::Up, none);
        assert_eq!(sel, 2);
        press(&c, &mut q, &mut sel, KeyCode::Char('k'), KeyModifiers::CONTROL);
        assert_eq!(sel, 1);
        assert_eq!(q, "api", "Ctrl-j/k move, they don't type");
        assert_eq!(
            reopened(press(&c, &mut q, &mut sel, KeyCode::Enter, none)).as_deref(),
            Some("ws-newest")
        );
    }

    #[test]
    fn enter_with_no_matches_stays_open() {
        let c = cands();
        let (mut q, mut sel) = ("zzz".to_string(), 0usize);
        assert!(matches!(
            press(&c, &mut q, &mut sel, KeyCode::Enter, KeyModifiers::empty()),
            InputOutcome::Consumed
        ));
    }

    #[test]
    fn enter_with_empty_query_reopens_newest() {
        let c = cands();
        let (mut q, mut sel) = (String::new(), 0usize);
        assert_eq!(
            reopened(press(&c, &mut q, &mut sel, KeyCode::Enter, KeyModifiers::empty())).as_deref(),
            Some("ws-newest")
        );
    }
}
