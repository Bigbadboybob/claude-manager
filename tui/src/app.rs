use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use alacritty_terminal::event::Event as TermEvent;
use alacritty_terminal::term::TermMode;
use crossterm::event::{Event as CrosstermEvent, KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};
use ratatui::Frame;

use crate::agent;
use crate::agent_memory;
use crate::api::Task;
use crate::backend::{BackendEvent, BackendHandle};
use crate::config::Config;
use crate::planning::{LaunchEngine, PlanAction, PlanningView};
use crate::session::Session;
use crate::terminal_widget::TerminalWidget;
use crate::theme;
use crate::workflow::{self, toml_schema::Engine, Workflow, WorkflowRun};
// These live in `workflow::observer` now (workflow-observation glue split out
// of this file); re-import so the call sites here read unchanged.
use crate::workflow::observer::{
    drop_inactive_runs_from_in_mem, drop_run_from_in_mem, log_tick,
};
use cm_daemon::worktree;

/// A session UID is only unique within its producing daemon host.
type SessionKey = (cm_daemon::host_id::HostId, String);

fn session_key(host: &cm_daemon::host_id::HostId, uid: &str) -> SessionKey {
    (host.clone(), uid.to_owned())
}

mod archive;
mod backtests;
use backtests::*;
mod sections;
mod sidebar_remote;
use sections::*;
mod tree;
mod sidebar_plan;

mod model;
use model::*;
mod nav;
mod attention;
use nav::*;
mod workflow_ui;
use workflow_ui::*;
mod persist;
mod manifest_writer;
mod remote;
use remote::*;
mod events;
use events::*;
mod lifecycle;
mod plan_launch;
mod reports_to;
pub(crate) mod model_field;
mod remote_create;
mod restart;
mod background;
mod fork;
mod handoff;
mod image_paste;
use lifecycle::*;
mod input;
mod continuous_control;
mod worktree_cleanup;
use input::*;
mod transcripts;
use transcripts::*;
mod draw;
mod messages;
mod global_settings;
mod staffing;
mod availability;
mod usage;
mod agent_state;
mod board;
mod orgchart;
mod orgchart_actions;
mod orgchart_teams;
mod org_model;
mod place;
mod team_view;
mod roster;
pub(crate) mod symbols;
mod owner_blocked;
mod occupancy;
mod maintenance;
mod color_grid;
mod unread;
#[cfg(test)]
mod sidebar_perf_tests;

pub(crate) use lifecycle::{attach_via_daemon, is_open_assistant_row, try_attach_via_daemon_with_deps};

pub(crate) use model::{
    new_workspace_id, parse_worktree_mode, PendingWrite, SessionStatus, TaskEntry, TaskStatus,
    TerminalSession, Workspace, WorktreeMode,
};



mod dirs {
    use std::path::PathBuf;
    pub fn home_dir() -> Option<PathBuf> {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

/// Width of the Sessions-view sidebar in cells. The terminal panel takes the
/// remaining width minus its own border (see `SIDEBAR_WIDTH + 2` in main.rs
/// when sizing the PTY).
pub const SIDEBAR_WIDTH: u16 = 36;
/// Minimum Wakeups within the window to consider a session actively working.
const WAKEUP_BURST_THRESHOLD: usize = 3;

// ── MRU quick-switch (A-;) ──────────────────────────────────────

// ── Fuzzy-find palette (A-p) ────────────────────────────────────

// ── Task-detail peek (A-i) ──────────────────────────────────────

// 10d-3: `apply_stop_workflow_status` relocated to
// `daemon/src/workflow/run.rs` as the shared canonical mutation
// used by BOTH the TUI A-o flow and the daemon's `stop_workflow`
// handler. Re-exported through `crate::workflow::run` (see
// `tui/src/workflow/mod.rs`'s blanket re-export). The function's
// terminal-state guard semantics are identical — round-9's
// behavior is preserved end-to-end.
pub(crate) use crate::workflow::run::apply_stop_workflow_status;


// `ManifestEntry`, `ManifestWorkspace`, `SessionTombstone`, `Manifest`,
// and `TOMBSTONE_RETENTION_SECS` live in the daemon crate (slice
// 10a-types of doc/persistent-host-daemon.md). Module-level `use`
// brings them into scope so existing bare references inside this
// file (`ManifestEntry { ... }`, `SessionTombstone { ... }` etc.)
// resolve unchanged.
//
// Deliberately NOT `pub use` — external modules that need these
// types should import from `cm_daemon::manifest` directly so the
// dependency path is explicit and the eventual slice-10e flip
// (when manifest ownership moves daemon-side) doesn't have to
// chase shim re-exports.
use cm_daemon::manifest::{
    Manifest, ManifestEntry, ManifestWorkspace, SessionTombstone,
    TOMBSTONE_RETENTION_SECS,
};

/// Fire a desktop notification announcing that a session went idle, and play a
/// short sound alongside it. Spawned onto a detached thread so a slow/blocked
/// dbus call (or the ~1s sound playback) can't stall the UI loop. Errors are
/// intentionally swallowed — a missing notification daemon or audio device is
/// not a reason to surface anything to the user.
fn notify_session_idle(label: &str) {
    let label = label.to_string();
    std::thread::spawn(move || {
        let _ = notify_rust::Notification::new()
            .summary("Claude Manager")
            .body(&format!("Session idle: {}", label))
            .show();
        play_notification_sound();
    });
}

/// Fire a desktop notification raised by an agent calling the `notify_user`
/// MCP tool. Same detached-thread, swallow-errors discipline as
/// `notify_session_idle`. `message` is the agent-supplied reason; when empty
/// we fall back to a generic line so the notification still says something
/// useful.
pub(crate) fn notify_user_alert(label: &str, message: &str) {
    let (label, message) = (label.to_string(), message.to_string());
    std::thread::spawn(move || {
        if let Err(e) = show_user_alert(&label, &message) {
            eprintln!("cm-tui: Owner notification failed: {e}");
        }
    });
}

/// Blocking desktop submission; call only on a background thread. Success
/// means the desktop service accepted the notification, not that Owner read it.
pub(crate) fn show_user_alert(label: &str, message: &str) -> Result<(), String> {
    let body = if message.trim().is_empty() {
        format!("{} needs your attention", label)
    } else {
        format!("{}: {}", label, message)
    };
    notify_rust::Notification::new().summary("Claude Manager").body(&body)
        .show().map_err(|e| e.to_string())?;
    play_notification_sound();
    Ok(())
}

/// Best-effort: play a short notification sound. Called from the detached
/// notification thread, so the blocking playback (~1s) never touches the UI
/// loop. We don't rely on the notification daemon honoring sound hints (dunst
/// and others ignore them), so we play the sound ourselves via whichever
/// PipeWire/PulseAudio player is on PATH. Every failure is swallowed.
fn play_notification_sound() {
    use std::process::{Command, Stdio};
    const SOUND: &str = "/usr/share/sounds/freedesktop/stereo/window-attention.oga";
    if !std::path::Path::new(SOUND).exists() {
        return;
    }
    // Try players in turn; `.status()` waits (reaping the child) and returns
    // Err only when the binary is absent, so we fall through to the next.
    for player in ["paplay", "pw-play"] {
        let played = Command::new(player)
            .arg(SOUND)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if played.is_ok() {
            return;
        }
    }
}

// ── Input handler extraction ────────────────────────────────────────
//
// The per-mode arms of `handle_input_event` are implemented as free
// functions (`handle_<mode>`) so each modal can be unit-tested without
// booting an `App`. The functions:
//   - take a `<Mode>Mut<'_>` bag of refs into the `InputMode` variant
//     payload (so they can mutate cursor position, type characters, etc.),
//   - take an `InputCtx<'_>` for the read-only context that's needed
//     across more than one mode (currently just the repo URL list),
//   - return an `InputOutcome` describing the post-condition.
// The dispatcher (`handle_input_event`) translates the outcome into
// app-level state changes (mode swap, side-effect dispatch).

// Per-mode mutable-ref bags. Each handler takes its own bag so the
// dispatcher can split the borrow on `&mut self.input_mode` and pass
// only the variant payload through.

pub struct App {
    pub messages: messages::Messages,
    pub tasks: Vec<TaskEntry>,
    /// Full planning ancestry, including terminal rows excluded from `tasks`.
    /// Retained sessions still need these edges after a worker finishes.
    sidebar_task_parents: HashMap<String, Option<String>>,
    sidebar_done_task_ids: HashSet<String>,
    /// Execution contexts. Sidebar rendering iterates workspaces, not tasks.
    pub workspaces: Vec<Workspace>,
    pub cursor: Cursor,
    /// Which sidebar column the cursor is in. `Main` is the only rendered
    /// column; `Continuous` remains as a compatibility value for old state.
    pub cursor_column: SidebarColumn,
    /// Compatibility cursor storage retained for old serialized state.
    pub saved_main_cursor: Option<Cursor>,
    /// A-; quick-switch: session uids in most-recently-focused-first order
    /// (the CURRENT focus is not in the deque — it's pushed when focus
    /// moves off it). Deduped, capped at [`SESSION_MRU_CAP`]. Fed by the
    /// user-driven nav paths via `note_session_focus_change`; reconcile-
    /// driven cursor shuffles are deliberately NOT recorded (not user
    /// intent). In-memory only.
    pub session_mru: VecDeque<String>,
    /// In-progress A-; walk (frozen ring + position). `None` when no walk
    /// is active; reset by any other key press.
    mru_walk: Option<MruWalk>,
    /// Compatibility cursor storage retained for old serialized state.
    pub saved_continuous_uid: Option<String>,
    pub sidebar_view: SidebarView,
    /// Case-insensitive filter applied to the sessions/tasks sidebar.
    pub sidebar_filter: Option<String>,
    /// A Workspaces/Team task-or-item filter keeps rows and dims unrelated
    /// sessions. Legacy Status/search filters continue to hide nonmatches.
    pub sidebar_filter_dim: bool,
    /// Whether the compact keybinding footer is visible in the main sidebar.
    pub keybinding_helper_visible: bool,
    sidebar_list_state: ListState,
    continuous_list_state: ListState,
    /// Rows the main sidebar list showed on the last draw; A-u / A-d page by
    /// half of the focused one.
    pub(crate) sidebar_page_rows: u16,
    /// The open grid color picker over an A-e form, if any.
    pub(crate) color_grid: Option<color_grid::ColorGrid>,
    pub(crate) continuous_page_rows: u16,
    pub view_mode: ViewMode,
    pub planning: PlanningView,
    pub should_quit: bool,
    pub last_term_size: (u16, u16),
    /// Throttle for `adopt_untracked_daemon_sessions`; bounds the
    /// `list_sessions` RPC frequency in the main tick.
    pub last_adopt_scan: Option<Instant>,
    pub config: Config,
    global_settings: global_settings::GlobalSettings,
    availability: availability::Availability,
    usage: usage::Usage,
    board: board::Board,
    /// F6 org chart overlay (app/orgchart.rs).
    orgchart: orgchart::OrgChart,
    /// The org model snapshot (app/org_model.rs), polled only while a
    /// screen that draws it is open.
    org: org_model::OrgState,
    /// The roster screen (app/roster.rs), opened with `R` in F6.
    roster: roster::Roster,
    place: place::Place,
    /// The viewer's terminal has focus (focus reports; true until a
    /// terminal says otherwise, so one without them polls as before).
    pub(crate) focused: bool,
    owner_blocked: owner_blocked::OwnerBlocked,
    maintenance: maintenance::Maintenance,
    /// Reap requests submitted from the cleanup dialog, tracked after it closed.
    cleanup_jobs: Vec<worktree_cleanup::Menu>,
    unread: unread::Unread,
    pub backend: BackendHandle,
    pub connected: bool,
    pub status_msg: Option<(String, Instant)>,
    pub needs_redraw: bool,
    /// Request a physical screen wipe (`terminal.clear()` → ESC[2J +
    /// reset of ratatui's previous buffer) before the next draw. ratatui's
    /// incremental diff only repaints cells it believes changed, so once
    /// its previous-buffer model desyncs from the physical screen (e.g. a
    /// same-dimension SIGWINCH, or any residual corruption) the artifacts
    /// don't self-heal. The main loop consumes this flag to force a full
    /// repaint. Set on resize and on the `A-r` refresh (the user's manual
    /// "fix my screen" escape hatch).
    pub force_clear: bool,
    input_mode: InputMode,
    snapshot_store: agent_memory::SnapshotStore,
    session_form_host: Option<cm_daemon::host_id::HostId>,
    /// A-n "Reports to" field and its open picker. Kept beside the form
    /// (not in `InputMode::NewSession`) so the snapshot-picker round trip
    /// preserves it; `start_new_session` resets both.
    new_session_reports_to: crate::task_picker::ReportsTo,
    new_session_picker: Option<crate::task_picker::TaskPicker>,
    /// The open launch form's Model field (A-n, A-s, A-f, A-F); each form
    /// re-seeds it when it opens. See `model_field.rs`.
    form_model: model_field::ModelField,
    /// A-n forms with a "Reports to" parent, parked until their task row
    /// exists (`BackendEvent::ReportingTaskCreated`), keyed by request id.
    pending_report_launches: HashMap<String, reports_to::PendingReportLaunch>,
    start_time: Instant,
    sessions_restored: bool,
    /// Task→workspace bindings loaded from the manifest at startup. Consulted
    /// by reconcile_tasks before auto-provisioning so tasks that were already
    /// bound to a workspace don't spawn orphan duplicates when reconcile runs
    /// before restore_sessions populates self.workspaces.
    manifest_bindings: HashMap<String, String>,
    last_session_id_check: Instant,
    /// Last time `tick_workflows` actually ran. The drain loop calls
    /// it every iteration, but each workflow tick does several transcript
    /// reads per active role — throttling to ~10Hz keeps that work off
    /// the keystroke-to-paint path without delaying transitions noticeably.
    last_workflow_tick: Instant,
    /// Workflow definitions loaded from `workflows/*.toml` at startup.
    pub workflows: HashMap<String, Workflow>,
    /// Files in the workflows directory that failed to parse or validate at
    /// startup. Surfaced in the workflow picker so a typo in a TOML doesn't
    /// silently make a workflow disappear without a hint.
    pub workflow_load_errors: Vec<(PathBuf, String)>,
    /// Active + recent workflow runs (persisted per run at ~/.cm/workflow-runs/).
    pub workflow_runs: Vec<WorkflowRun>,
    /// Tails `~/.claude/history.jsonl` for `/clear` and `/compact` events so
    /// we can detect when a bound workflow session rotates its transcript
    /// file. `None` if the history file couldn't be located at startup.
    history_watcher: Option<workflow::history::HistoryWatcher>,
    /// Rotation-trigger entries we've seen but haven't resolved yet because
    /// the new transcript file hadn't been created when we polled. Retry
    /// each tick until resolved or aged out.
    /// Each: (old_sid, timestamp_ms, first_seen_at).
    pending_rotations: Vec<(String, u64, Instant)>,
    /// Mouse capture state. When false, `DisableMouseCapture` has been sent so
    /// the user can use the terminal's native selection (including block-select
    /// chords). Toggle with Alt+M.
    pub mouse_capture_enabled: bool,
    /// Session owning an in-progress local drag, even if Shift is released first.
    terminal_selection: Option<String>,
    /// Pending requests from the control socket. Drained each tick by the
    /// main loop and dispatched to method handlers. The server thread
    /// pushes; the main loop pops + replies. See `tui/src/control/`.
    control_queue: crate::control::queue::Queue,
    subtask_flight: Option<events::SubtaskFlight>,
    // Mutations only set dirty. Ticks snapshot at <=1 Hz; worker completion
    // gates durable sidebar receipts. Watch drains defer snapshot creation.
    defer_manifest_save: std::cell::Cell<bool>,
    manifest_save_pending: std::cell::Cell<bool>,
    manifest_writer: std::cell::RefCell<manifest_writer::ManifestWriter>,
    /// Whether THIS TUI currently owns the control socket (`tui.sock`).
    /// False when another instance held it at bind time. Drives the
    /// degraded-mode banner in the status bar and gates the rebind retry.
    control_bound: bool,
    /// PID of the instance that owns the control socket when we don't
    /// (read from the `<sock>.owner` sidecar; `None` when the holder
    /// predates the sidecar or is gone). Surfaced in the banner so the
    /// user knows exactly which process to kill.
    control_conflict_pid: Option<u32>,
    /// Resolved control-socket path, cached so the rebind retry and the
    /// owner-PID lookup don't re-read the environment each tick.
    control_socket_path: std::path::PathBuf,
    /// Next instant at which `maybe_rebind_control_socket` re-attempts the
    /// bind while degraded. Throttles retries to `CONTROL_REBIND_INTERVAL`.
    control_rebind_at: Instant,
    /// Phase 6 activity feed: ring buffer of agent-initiated mutations
    /// surfaced over the MCP control socket. Read-only methods (list_*,
    /// get_*, ping, read_session_output) are intentionally excluded —
    /// they're high-frequency and uninteresting in a feed. Capped at
    /// `ACTIVITY_LOG_CAP` entries (oldest evicted).
    pub activity_log: VecDeque<ActivityEntry>,
    /// Toggle for the bottom-of-screen activity strip. Off by default;
    /// `Alt-,` flips it.
    pub activity_visible: bool,
    /// Deprecated manifest compatibility flag. Kept so old manifests round-trip
    /// without a schema break; never consulted for rendering.
    pub hide_continuous: bool,
    /// Deprecated continuous-column toggle. It is always false in memory and
    /// on persistence; retained so old manifests deserialize safely.
    pub continuous_column_on: bool,
    /// Legacy accent colors of planning tasks, keyed by task id, from the
    /// task-header era (`Manifest::task_colors`). A workspace header with no
    /// color of its own falls back to its task's; A-e on the workspace row
    /// moves it onto the workspace.
    pub task_colors: HashMap<String, String>,
    /// Folded workspace and division headers of the Task sub-view's work
    /// tree (`app/tree.rs`), by workspace id and initiative id. Persisted in
    /// the manifest (workspace folds in its `folded_tasks` field).
    pub(crate) folded_workspaces: HashSet<String>,
    pub(crate) folded_divisions: HashSet<String>,
    /// Folded Team sub-view headers (app/team_view.rs).
    pub(crate) folded_org: HashSet<String>,
    /// The last `App::session_attachments` result and the key it was
    /// computed for (F6, the Team sidebar and the roster share it).
    pub(crate) attach_cache: std::cell::RefCell<Option<(u64, std::rc::Rc<orgchart_teams::Attachments>)>>,
    /// Cached Task-sidebar tree. The model is immutable between data/fold
    /// changes; keeping it across draws avoids rebuilding the full forest on
    /// every frame when a large group is expanded.
    pub(crate) task_tree_cache: std::cell::RefCell<[Option<(u64, std::rc::Rc<tree::TaskTree>)>; 2]>,
    sidebar_plan_cache: std::cell::RefCell<Option<(u64, std::rc::Rc<sidebar_plan::SidebarPlan>)>>,
    /// The cursor at the last sidebar draw: a draw reveals the cursor's row
    /// only when the cursor moved since (a jump, spawn, fork, restore or an
    /// event), never against Owner's own filter or folds.
    pub(crate) last_drawn_cursor: Option<Cursor>,
    /// Sidebar sections (doc/sidebar-sections.md) in display order.
    /// Persisted as `Manifest::sections`; see `app/sections.rs`.
    pub(crate) sections: Vec<SidebarSection>,
    /// Explicit `workspace_id` → section choice (`SECTION_NONE` = pulled
    /// out to loose). Absent = inherit through the task tree. Persisted as
    /// `Manifest::workspace_sections`.
    pub(crate) workspace_sections: HashMap<String, String>,
    pub(crate) workspace_display_anchors: std::cell::RefCell<HashMap<String, cm_daemon::manifest::WorkspaceDisplayAnchor>>,
    /// Member assignments survive replacing a member's main session.
    pub(crate) member_sections: HashMap<String, String>,
    pub(crate) member_section_migration_done: bool,
    pub(crate) member_section_migration_issues: Vec<(String, String, String)>,
    pub(crate) pending_member_sections: HashMap<String, String>,
    pub(crate) fallback_only_workspace_sections: HashSet<String>,
    pub(crate) member_section_migration_open: bool,
    pub(crate) sidebar_receipts: HashMap<String, cm_daemon::sidebar::Receipt>,
    pub(crate) sidebar_retry_at: Instant,
    pub(crate) sidebar_pending: HashMap<(cm_daemon::host_id::HostId, String), cm_daemon::sidebar::Assignment>,
    /// Adopted agent workspace ids, persisted independently of display names.
    pub(crate) auto_close_workspaces: HashSet<String>,
    /// Workspaces Owner reopened with A-O in this viewer run. A reopen is an
    /// explicit claim: neither the spent sweep nor the agent-marker close
    /// may hide them again (2026-10-12: a reopened cloud workspace whose
    /// restore had failed was auto-closed seconds later). Cleared when Owner
    /// closes the workspace.
    pub(crate) user_reopened: HashSet<String>,
    /// Bash-pane checks in flight for a workspace whose last agent is gone
    /// (`check_and_close_workspace`); drained by `drain_last_agent_closes`.
    last_agent_close_tx: std::sync::mpsc::Sender<lifecycle::LastAgentVerdict>,
    last_agent_close_rx: std::sync::mpsc::Receiver<lifecycle::LastAgentVerdict>,
    /// When to make the one-time bash-only sweep offer; None once made (or
    /// made in an earlier run, per its marker file).
    bash_sweep_due: Option<Instant>,
    /// Cloud backtest runs, rendered in the sidebar's `backtests` group instead
    /// of per-task workspaces (they never hold a local session).
    /// Rebuilt from the API task list by `reconcile_tasks` →
    /// [`backtests::update_backtest_rows`]; in-memory only.
    pub(crate) backtest_rows: Vec<BacktestRow>,
    /// Whether the `backtests` group is collapsed to its header line.
    /// Toggled with Space/Enter while the cursor is on the group. Expanded
    /// by default (the per-run status is the point); in-memory only, like
    /// planning-view fold state.
    pub(crate) backtests_folded: bool,
    /// Fleet stems the user has expanded (fleets default to collapsed —
    /// a perf-bench round is K×N rows the operator usually wants as one
    /// line). In-memory only.
    pub(crate) backtest_unfolded_fleets: HashSet<String>,
    /// Result of the startup memory-cap preflight probe. Cached for
    /// the lifetime of the run; consulted in `spawn_agent_session`
    /// to decide whether to wrap a spawn. See DESIGN_MEMORY_CAP.md
    /// § Components / Preflight.
    pub memory_cap_status: crate::memory_cap::MemoryCapAvailability,
    /// Channel watcher threads use to push `MemoryKillEvent`s back
    /// to the main loop. The receiver is drained each tick by
    /// `drain_memory_kill_events`. The sender is cloned into each
    /// capped session's watcher thread.
    ///
    /// Retained to keep the mpsc channel's sender half alive for the
    /// lifetime of the `App` so `memory_kill_rx` never observes a
    /// spurious `Disconnected`. No current call site clones it (the
    /// local-PTY cap-watcher spawn path that did was removed when
    /// workflow participant spawning moved daemon-side).
    #[allow(dead_code)]
    pub memory_kill_tx: std::sync::mpsc::Sender<crate::session_watch::MemoryKillEvent>,
    pub memory_kill_rx: std::sync::mpsc::Receiver<crate::session_watch::MemoryKillEvent>,
    /// 10e-c: TUI consumer for daemon's `manifest.watch` stream.
    /// `Some` only when daemon mode is opt-in active
    /// (`CM_USE_DAEMON_SOCKET=1`); the consumer thread dials the
    /// daemon socket, subscribes, and forwards
    /// `ManifestEvent`s (snapshot + diffs) through this receiver.
    /// `None` in legacy single-process mode — no consumer
    /// thread spawned.
    ///
    /// 10e-c r1 F1: events were `ManifestDiff` pre-r1 — r1
    /// widened to `ManifestEvent` so the post-disconnect
    /// snapshot reconciliation surfaces in the type system.
    ///
    /// Drained per tick by `drain_manifest_watch_events`. Each
    /// event applies to `TerminalSession.preserved_last_exit`:
    /// Diff(Exited) sets it unconditionally; Snapshot
    /// conservatively only fills it when local is None
    /// (avoids clobbering live broadcasts the TUI processed
    /// pre-disconnect). Unknown uids are silent no-ops (R5).
    pub manifest_watch_rx:
        Option<std::sync::mpsc::Receiver<crate::manifest_watch::ManifestEvent>>,
    /// 10e-c: thread handles for the manifest.watch consumers.
    /// Held for the App's lifetime; threads are reaped by
    /// process exit. 12e-r2 F2: now a `Vec` — one consumer
    /// per host in `hosts.toml`, so multi-host setups stream
    /// manifest events from every daemon in parallel.
    pub _manifest_watch_threads: Vec<std::thread::JoinHandle<()>>,
    /// 11d: receiver from the `events.subscribe` consumer thread.
    /// Drained per tick by [`App::drain_workflow_watch_events`].
    /// Carries either a `Snapshot(WorkflowRun)` (one per active
    /// run on (re)subscribe) or `Event(Event)` (live broadcast).
    pub workflow_watch_rx:
        Option<std::sync::mpsc::Receiver<crate::workflow_watch::WorkflowWatchEvent>>,
    /// 11d: thread handles for the events.subscribe consumers.
    /// Same lifecycle convention as `_manifest_watch_threads`.
    /// 12e-r2 F2: per-host (Vec).
    pub _workflow_watch_threads: Vec<std::thread::JoinHandle<()>>,
    /// Background per-host `list_sessions` poller channel. Drained per
    /// tick into `remote_session_lists`; the adopt scan reads that cache so the
    /// MAIN thread never does a synchronous remote `list_sessions` RPC (that
    /// every-5s round-trip over a slow tunnel was the "TUI freezes" regression).
    pub session_poll_rx: Option<
        std::sync::mpsc::Receiver<(
            cm_daemon::host_id::HostId,
            Vec<crate::client_session::DaemonSessionSummary>,
        )>,
    >,
    /// Thread handles for the per-host session pollers (lifecycle like
    /// `_manifest_watch_threads`).
    pub _session_poll_threads: Vec<std::thread::JoinHandle<()>>,
    /// Latest daemon session list per host, fed off-thread by the
    /// session pollers. The adopt scan reads this instead of a synchronous RPC.
    pub remote_session_lists: std::collections::HashMap<
        cm_daemon::host_id::HostId,
        Vec<crate::client_session::DaemonSessionSummary>,
    >,
    /// Host/uid pairs adopted without authoritative display preferences.
    pub(crate) unknown_session_preferences: HashSet<(cm_daemon::host_id::HostId, String)>,
    /// Conflicting local preferences require an explicit user edit.
    pub(crate) conflicted_session_preferences: HashSet<(cm_daemon::host_id::HostId, String)>,
    /// Background per-host `continuous.dispatch_pending` poller channel
    /// (`spawn_dispatch_pending_pollers`; every host incl. local, 30s).
    /// Drained per tick into `continuous_dispatch_pending`. `None` in tests.
    pub dispatch_pending_rx: Option<
        std::sync::mpsc::Receiver<(
            cm_daemon::host_id::HostId,
            std::collections::HashMap<
                String,
                Vec<cm_daemon::continuous::dispatch_pending::PendingIssue>,
            >,
        )>,
    >,
    /// Thread handles for the dispatch-pending pollers (lifecycle like
    /// `_session_poll_threads`).
    pub _dispatch_pending_threads: Vec<std::thread::JoinHandle<()>>,
    /// Latest dispatch-pending report per host → per continuous task_id:
    /// index issues an operator unblocked (dated OPERATOR directive, cleared
    /// blocked_reason, no ack) that MAY still await orchestrator dispatch.
    /// Replaced wholesale per host on every poller delivery, so cleared
    /// directives drop out. The render path applies the final
    /// planning-liveness filter (`session_dispatch_pending`).
    pub continuous_dispatch_pending: std::collections::HashMap<
        cm_daemon::host_id::HostId,
        std::collections::HashMap<
            String,
            Vec<cm_daemon::continuous::dispatch_pending::PendingIssue>,
        >,
    >,
    /// Off-thread remote-attach worker. `Some` in production; `None` in tests
    /// (which exercise the synchronous inline reattach path). When present, the
    /// deferred-reattach drain DISPATCHES attaches to it instead of blocking the
    /// main thread, and `drain_attach_results` binds the ready sessions.
    pub attach_worker: Option<crate::attach_worker::AttachWorker>,
    /// Remote sessions whose attach is in-flight on the worker (uid → the queued
    /// entry, kept so a failed attach can be re-queued / capped). Prevents
    /// re-dispatching an attach that's already running.
    pub attaching: std::collections::HashMap<SessionKey, PendingRemoteReattach>,
    plan_launches: Vec<plan_launch::PlanLaunchFlight>,
    remote_creates: Vec<remote_create::RemoteCreateFlight>,
    /// When the adopt pass first saw each untracked TASKLESS daemon session
    /// (uid → instant). One is adopted only after `TASKLESS_ADOPT_GRACE`,
    /// so a spawn whose own response is still on its way lands once.
    taskless_seen: HashMap<cm_daemon::host_id::HostId, HashMap<String, Instant>>,
    /// A-R restarts/revives whose daemon RPCs are in flight (`restart.rs`).
    restarts: Vec<restart::RestartFlight>,
    /// A-O remote restores in flight.
    restores: Vec<restart::RestoreFlight>,
    /// Remote A-s adds in flight.
    remote_adds: Vec<restart::AddFlight>,
    /// Keypress-triggered daemon RPCs in flight (`background.rs`).
    background_jobs: Vec<background::BackgroundJob>,
    /// A-F forks in flight (the host provisions a worktree before replying).
    fork_flights: Vec<fork::ForkFlight>,
    image_pastes: Vec<image_paste::ImagePasteFlight>,
    /// 10e-d: per-process de-dup set for cap-kill toasts. A given
    /// session's cap-kill event can reach the TUI through two
    /// side-channels — the attach-stream End frame (immediate,
    /// 10c-e-3b-fix4b) and the manifest.watch diff broadcast
    /// (eventual, 10e-c). Both paths converge on the activity
    /// feed via `try_emit_cap_kill_toast`, which checks this set
    /// first and inserts on emit. The set survives for the
    /// TUI process lifetime; uids generated by `new_session_uid`
    /// are monotonic so production never reuses one. The
    /// `clear_cap_kill_toast_state` helper releases an entry
    /// (defensive: covers test-paths that reuse uids; not
    /// required for production correctness).
    pub cap_kill_toasted: std::collections::HashSet<String>,
    /// A-R force-restart bookkeeping: uids whose next
    /// `ManifestDiff::Exited` is the restart's own kill. By the time
    /// that diff is applied, the slot already holds the revived
    /// incarnation, so the normal exit handling (stamping
    /// `preserved_last_exit`, pruning agent-spawned rows) would act on
    /// the wrong session. Inserted by `start_restart` before the kill is
    /// sent (removed again if the kill fails); consumed one-shot in
    /// `apply_manifest_diff_from_host`.
    pub(crate) restart_suppressed_exit_uids: std::collections::HashSet<SessionKey>,
    /// Sessions whose last A-R failed, with the error: the row stays (no
    /// exit prune) and shows the failure until a later revive succeeds.
    pub(crate) revive_failed: HashMap<SessionKey, String>,
    /// #24/#25: uids CM stopped to bring straight back (a transcript
    /// rotation or a handoff), with when the stop was seen. While fresh, a
    /// NotFound from the daemon is the gap before the new process, not a
    /// gone session, and A-R leaves it to the automatic reattach.
    pub(crate) respawning: HashMap<SessionKey, std::time::Instant>,
    /// Last `session.viewed` report: which session, and when. See
    /// `report_viewed_session`.
    pub(crate) viewed_report: Option<(SessionKey, std::time::Instant)>,
    /// `session.viewed` reports waiting per host. A host present here has a
    /// sender thread running, which sends the latest uid (if any) and exits
    /// when none is left, so quick selection changes cost one RPC at a time.
    viewed_pending: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<cm_daemon::host_id::HostId, Option<String>>>,
    >,
    /// 12a (Phase 3): parsed `~/.cm/hosts.toml`. Synthesized
    /// local-default when the file is missing (A1 in the Phase 3
    /// plan). No consumer yet — 12b adds the field to manifest
    /// entries; 12c wires the connection pool; the load happens
    /// here so a malformed config file surfaces at App::new
    /// rather than at first RPC.
    pub hosts: crate::hosts::HostsConfig,
    /// 12c (Phase 3): host_id → ConnectionHandle pool. Built
    /// once from `hosts` at App::new; every RPC call site that
    /// pre-12c dialed `cm_daemon::default_socket_path()`
    /// directly now routes through `host_pool` instead
    /// (`for_host(&ts.host_id)` for per-session calls,
    /// `default_handle()` for TUI-level pushes).
    ///
    /// 12e: wrapped in `Arc` so the watch-consumer threads can
    /// hold a `SocketPathProvider` closure that refreshes the
    /// path on each reconnect (F2 fix).
    pub host_pool: std::sync::Arc<crate::host_pool::HostPool>,
    /// 12e-r7 F1: manifest entries that were SKIPPED at
    /// restore time because their `host_id` failed the
    /// `guard_local_host_only` check. Keyed by workspace id;
    /// each value is the full set of skipped entries for
    /// that workspace, preserved verbatim so `save_session_manifest`
    /// can round-trip them back to disk.
    ///
    /// Without this, round-6's restore guard caused
    /// permanent data loss: the entry was filtered from live
    /// state at restore, and the next save (which serializes
    /// only `ws.sessions`) dropped it from disk forever.
    /// `~/.cm/tui-sessions.json` round-trips a remote-pinned
    /// entry through TUI restarts on a local active_host (or
    /// post-Phase-3 daemon-side reattach support) just like
    /// it would for a local entry.
    ///
    /// Phase 3 staging area: when daemon-side path resolution
    /// lands (slice 12g), these entries become loadable
    /// again. Until then, they ride along on disk untouched.
    pub skipped_manifest_entries:
        HashMap<String, Vec<cm_daemon::manifest::ManifestEntry>>,
    /// Phase 4 startup-freeze fix: remote manifest entries whose host uses a
    /// blocking transport (`ssh-unix`/`tcp-tls`), deferred out of
    /// `restore_sessions`' synchronous loop so a configured-but-slow remote
    /// no longer freezes the first frame for ~1-3s per host. The per-host
    /// `manifest.watch` consumer warms the tunnel off the main thread;
    /// `drain_deferred_remote_reattach` (per tick) reattaches each entry once
    /// its tunnel is connectable. Until then the raw entry also rides in
    /// `skipped_manifest_entries` so a save during the window round-trips it.
    pending_remote_reattach: Vec<PendingRemoteReattach>,
    /// Background fanout worker for daemon RPC pushes. Main
    /// thread builds owned snapshots and fires them at this
    /// worker; the worker coalesces bursts and does the per-host
    /// RPC. Keeps keystroke handling off the network's RTT
    /// budget (~500ms-1s per push to SSH-tunneled `cm-manager`).
    pub push_worker: crate::push_worker::PushWorker,
    /// Last-drawn `view_mode` for the Clear-on-transition gate.
    /// `None` until the first draw — that draw always clears
    /// (initial paint).
    last_drawn_view_mode: Option<ViewMode>,
    /// Discriminant of the last-drawn `input_mode`. Opening or
    /// closing an input dialog flips the discriminant; sub-field
    /// edits (typing inside the dialog) don't. Used as the
    /// second half of the Clear-on-transition gate.
    last_drawn_input_disc: Option<std::mem::Discriminant<InputMode>>,
    /// Pending attention alerts raised by the `notify_user` MCP tool,
    /// keyed by the alerting session's uid → the agent-supplied message.
    /// Transient + in-memory only (never persisted to the manifest): an
    /// alert is the live "this session wants you" signal that drives the
    /// blinking sidebar indicator, and it's cleared the moment the user
    /// selects that session's row. See `tick_alerts` / `reap_and_clear_alerts`.
    alerts: HashMap<String, String>,
    owner_alerts: HashMap<(crate::hosts::HostId, String), cm_daemon::owner_attention::Alert>,
    notification_health: HashMap<(crate::hosts::HostId, String), serde_json::Value>,
    antigravity_hosts: HashSet<crate::hosts::HostId>,
    /// Engine-reported `agent_state` per (host, uid); see `app/agent_state.rs`.
    agent_states: HashMap<(crate::hosts::HostId, String), agent_state::AgentStateView>,
    owner_alert_rows: HashMap<(crate::hosts::HostId, String), String>,
    dismissed_owner_alerts: HashSet<(crate::hosts::HostId, String, String)>,
    /// When this viewer first saw each open alert (alert id, or `legacy:<uid>`
    /// for TUI-raised ones): the Messages "Open alerts" ages and order.
    owner_alert_since: HashMap<String, SystemTime>,
    /// Fingerprint of every open-workspace idle session's `(uid, age
    /// bucket)` set at the last `tick_idle_ages` evaluation. Idle ages only
    /// matter at bucket granularity (afterglow → settled → stale), and an
    /// idle session produces no PTY events to ride the normal repaint —
    /// this is how a bucket-boundary crossing forces a redraw. Transient.
    idle_bucket_fingerprint: u64,
    /// Throttle stamp for `tick_idle_ages` (re-evaluated at most ~1/s;
    /// buckets move on minute scales so per-iteration checks are waste).
    last_idle_bucket_check: Option<Instant>,
    /// Last alert animation frame we forced a redraw for. An alerting session
    /// is usually idle (no PTY output → no redraws), so the heartbeat can't
    /// ride the normal event-driven repaint; `tick_alerts` flips `needs_redraw`
    /// whenever this frame index advances so the icon keeps animating.
    last_alert_frame: u64,
    /// Remote sessions whose attach I/O stream died (the SSH tunnel
    /// dropped) but whose daemon-side PTY + workflow keep running.
    /// Keyed by session uid. Transient + in-memory only (never
    /// persisted): set in `drain_pty_events` when a REMOTE session's
    /// `daemon_transport_eof` flag fires on exit, and cleared in
    /// `drain_deferred_remote_reattach` once the PTY rebinds (or the
    /// session is found genuinely gone). Drives the `⟳ reconnecting`
    /// sidebar indicator and keeps the session slot alive so no work
    /// is lost while connectivity is restored. Mirrors the transient
    /// per-uid shape of [`Self::alerts`]; the matching reattach
    /// worklist entry rides in [`Self::pending_remote_reattach`].
    reconnecting_sessions: std::collections::HashSet<SessionKey>,
    /// Per-uid record of the host tunnel-generation each ATTACHED remote
    /// session was dialed under (see `HostPool::tunnel_generation`). Written
    /// when a remote attach succeeds (`drain_attach_results` /
    /// `drain_deferred_remote_reattach`); read by the per-tick watchdog
    /// `requeue_stale_generation_remote_sessions`, which re-queues any session
    /// whose recorded generation is now behind the host's current one — i.e.
    /// its tunnel was replaced (died), so its attach stream is dead even if it
    /// never produced a clean EOF (the half-open freeze this closes, S3).
    /// Transient + in-memory only. Cleared when the session is re-queued (and
    /// re-inserted on the next successful attach).
    attached_tunnel_generation: std::collections::HashMap<SessionKey, u64>,
    /// Per-uid reconnect backoff (`remote::ReattachBackoff`).
    reattach_backoff: std::collections::HashMap<SessionKey, remote::ReattachBackoff>,
    /// Scrollback loads Owner asked for by scrolling up in a screen-first
    /// pane (`load_deferred_history`); that pane's next attach replays the
    /// whole ring.
    pub(crate) history_fetches: std::collections::HashMap<SessionKey, remote::HistoryFetch>,
    /// Panes whose scrollback just loaded: scroll them up a page once the
    /// replay has been read, so the gesture that asked for it takes effect.
    scroll_after_load: std::collections::HashMap<SessionKey, Instant>,
}

/// Phase 6 activity-feed entry. Logged from each mutating control-socket
/// method handler via `App::log_activity`. Each entry is one observable
/// mutation (start_session, send_input, kill_session, start/stop_workflow,
/// create_subtask, mark_subtask_done, propose_task).
#[derive(Clone, Debug)]
pub struct ActivityEntry {
    /// Wall-clock timestamp the mutation landed (used for the leading
    /// `HH:MM:SS` column in the rendered strip).
    pub ts: std::time::SystemTime,
    /// Human-friendly caller label. For workflow participants this is
    /// the role name (`worker`/`reviewer`/`manager`); otherwise the
    /// session's sidebar label (e.g. `survey-claude`). Falls back to
    /// the caller's session_uid prefix if neither is available.
    pub caller_label: String,
    /// Compact one-line summary of the mutation, formatted by the
    /// caller. Example: `start_session(refactor-helpers, codex)` or
    /// `mark_subtask_done(b4264d86, close_worktree=true)`.
    pub summary: String,
}

/// How many activity entries to retain. ~50 covers a few minutes of busy
/// orchestration while keeping the buffer cheap. The strip itself only
/// renders the last few; the rest exist for a future scrollable view.
const ACTIVITY_LOG_CAP: usize = 50;

/// 10e-d: unified activity-feed summary for daemon-path
/// cap-kills. Used by both the attach-stream End-frame path and
/// the manifest.watch Exited-diff path so the user sees the same
/// string whether they were attached at kill time or not. (The
/// local-spawn path in `drain_memory_kill_events` keeps its
/// richer PID/comm/RSS format — different concern, different
/// surface.)
pub(crate) const CAP_KILL_TOAST_MESSAGE: &str =
    "killed by memory cap (daemon session)";

impl App {
    pub fn new(config: Config) -> Self {
        let backend = BackendHandle::spawn(&config);
        let manifest = Self::load_manifest();
        let sidebar_view = match manifest.view.as_deref() {
            Some("task") => SidebarView::Task,
            Some("team") => SidebarView::Team,
            _ => SidebarView::Status,
        };
        let hide_continuous = manifest.hide_continuous;
        // A persisted pre-phase-5 `true` value must load harmlessly. The
        // dedicated pane is retired, so never restore the old toggle.
        let continuous_column_on = false;
        let keybinding_helper_visible = !manifest.hide_keybinding_helper;
        let mut planning = PlanningView::new();
        planning.keybinding_helper_visible = keybinding_helper_visible;
        let task_colors = manifest.task_colors.clone();
        let folded_workspaces = tree::migrate_workspace_folds(&manifest.folded_tasks, manifest.workspaces.keys());
        let folded_divisions: HashSet<String> = manifest.folded_divisions.iter().cloned().collect();
        let folded_org: HashSet<String> = manifest.folded_org.iter().cloned().collect();
        let sections = manifest.sections.clone();
        // Only keep bindings whose target workspace still exists in the
        // manifest — otherwise we'd set workspace_id to a dangling id that
        // nothing resolves to.
        let known_ws_ids: HashSet<&String> = manifest.workspaces.keys().collect();
        let (last_agent_close_tx, last_agent_close_rx) = std::sync::mpsc::channel();
        let auto_close_workspaces = manifest.auto_close_workspaces.iter()
            .filter(|id| known_ws_ids.contains(id))
            .cloned().collect();
        let manifest_bindings: HashMap<String, String> = manifest
            .bindings
            .iter()
            .filter(|(_, ws_id)| known_ws_ids.contains(ws_id))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        // Section assignments: drop ones whose workspace is gone; a
        // dangling section id is kept (the resolver treats it as auto) so
        // a hand-edited manifest degrades rather than silently rewrites.
        let workspace_sections: HashMap<String, String> = manifest
            .workspace_sections
            .iter()
            .filter(|(ws_id, _)| known_ws_ids.contains(ws_id))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let workflows_dir = workflow::toml_schema::workflows_dir();
        let (workflows, load_errs) = workflow::toml_schema::load_all(&workflows_dir);
        let workflow_load_errors = filter_real_workflow_load_errors(&workflows_dir, load_errs);
        for (path, err) in &workflow_load_errors {
            eprintln!("workflow load failed: {}: {}", path.display(), err);
        }
        let workflow_runs = workflow::run::load_all()
            .into_iter()
            .filter(|r| r.is_active())
            .collect();
        // Start the control socket. Failures aren't fatal — the TUI runs
        // fine without it; only MCP-driven control becomes unavailable.
        // When another instance already owns the socket we DON'T steal it
        // (that would clobber a legit second TUI); instead we record the
        // degraded state, surface a banner, and retry the bind each tick
        // (`maybe_rebind_control_socket`) so this instance self-heals the
        // moment the holder exits.
        let control_queue = crate::control::queue::Queue::new();
        let control_socket_path = crate::control::server::default_socket_path();
        let (control_bound, control_conflict_pid) =
            match crate::control::server::start(control_queue.clone()) {
                Ok(path) => {
                    eprintln!("control socket bound at {}", path.display());
                    (true, None)
                }
                Err(e) => {
                    let owner = crate::control::server::read_owner_pid(&control_socket_path);
                    eprintln!(
                        "control socket NOT bound ({}) — running WITHOUT a control plane; \
                         MCP/agent control won't reach this instance{}. Retrying every {}s.",
                        e,
                        owner
                            .map(|p| format!(" (held by PID {p})"))
                            .unwrap_or_default(),
                        CONTROL_REBIND_INTERVAL.as_secs(),
                    );
                    (false, owner)
                }
            };
        // Memory-cap preflight: run once at startup, cache the result.
        // Subsequent `spawn_agent_session` calls consult this synchronously
        // — no per-spawn probing.
        let memory_cap_status = crate::preflight::probe();
        let mut activity_log: VecDeque<ActivityEntry> = VecDeque::new();
        if let crate::memory_cap::MemoryCapAvailability::Unavailable { reason } = &memory_cap_status
        {
            activity_log.push_back(ActivityEntry {
                ts: std::time::SystemTime::now(),
                caller_label: "preflight".into(),
                summary: format!("memory cap disabled: {}", reason),
            });
        }
        let (memory_kill_tx, memory_kill_rx) = std::sync::mpsc::channel();

        // 12a (Phase 3): load `~/.cm/hosts.toml`. Synthesizes the
        // local-default entry when the file is missing (the common
        // case for users who haven't opted into multi-host).
        // Load failures (malformed TOML, validation errors) print
        // to stderr and fall through to the synthesized default so
        // the TUI still launches — the operator can fix the file
        // and restart. No RPC consumer yet (12c wires that).
        //
        // Reviewer-round (12a): the fallback uses
        // `HostsConfig::synthesized_local_default()` directly — a
        // pure constructor with no filesystem touch — rather than
        // re-loading from a sentinel path. The old shape used
        // `/dev/null/hosts.toml-nonexistent` as the "missing"
        // sentinel, but opening a child path of `/dev/null` returns
        // `NotADirectory`, not `NotFound`, so the sentinel hit the
        // I/O-error branch and the `.expect` panicked — exactly
        // the lockout we were trying to prevent.
        let hosts = match crate::hosts::HostsConfig::load(
            &crate::hosts::default_path(),
        ) {
            Ok(cfg) => cfg,
            Err(e) => {
                eprintln!(
                    "cm-tui: hosts.toml load failed: {} — \
                     falling back to synthesized local default",
                    e,
                );
                crate::hosts::HostsConfig::synthesized_local_default()
            }
        };
        // 12c (Phase 3): build the host_id → ConnectionHandle
        // pool from the loaded HostsConfig. Every runtime RPC
        // site below routes through this pool; pre-12c they
        // each called `cm_daemon::default_socket_path()`
        // directly. Local-only behavior is byte-identical to
        // pre-12c because the pool's local-host entry holds
        // exactly that path (verified by
        // `host_pool::tests::synthesized_default_pool_local_path_matches_daemon_default`).
        // 12e-r3 F3: when pool construction fails, the
        // synthesized-local-default pool MUST also replace
        // `hosts` — otherwise `active_host` (derived below
        // from `hosts.default_host()`) points to a host that
        // isn't in the pool, every subsequent
        // `host_pool.for_host(&active_host)` returns
        // `Err(NotFound)`, and the operator's A-H cycles
        // produce "unknown host" errors. Re-bind both `hosts`
        // AND `host_pool` together so the App's view is
        // self-consistent.
        // 12e-r3 F3: when pool construction fails, the
        // synthesized-local-default pool MUST also replace
        // `hosts` — otherwise `active_host` (derived below
        // from `hosts.default_host()`) points to a host that
        // isn't in the pool, every subsequent
        // `host_pool.for_host(&active_host)` returns
        // `Err(NotFound)`, and the operator's A-H cycles
        // produce "unknown host" errors. Re-bind both `hosts`
        // AND `host_pool` together so the App's view is
        // self-consistent.
        let (hosts, host_pool) =
            match crate::host_pool::HostPool::from_config(&hosts) {
                Ok(pool) => (hosts, pool),
                Err(e) => {
                    eprintln!(
                        "cm-tui: HostPool::from_config failed: {} — \
                         falling back to local-only default (the \
                         configured multi-host setup is not \
                         currently usable; check tunnel-dir perms / \
                         XDG_RUNTIME_DIR / hosts.toml)",
                        e,
                    );
                    let local = crate::hosts::HostsConfig::synthesized_local_default();
                    let pool = crate::host_pool::HostPool::from_config(&local)
                        .expect("local-only default is infallible (no ssh hosts)");
                    (local, pool)
                }
            };
        let host_pool = std::sync::Arc::new(host_pool);
        // 12e-r2 F2 (Option A): per-host watch consumers. One
        // manifest.watch + one events.subscribe consumer per
        // entry in `hosts.toml`, each bound to that host's path
        // via the path provider. Single-host setups still get one
        // consumer; multi-host setups stream events from every
        // daemon in parallel — every configured host is always
        // live (which is what makes the always-show-all-hosts,
        // no-global-active-host model work).
        // 10e-c: spawn the manifest.watch consumer. Without
        // daemon there's no manifest to subscribe to; spawning
        // a consumer that tight-loops trying to dial a non-
        // existent socket would be wasted work + log noise.
        let (manifest_watch_rx, _manifest_watch_threads) =
            crate::manifest_watch::spawn_per_host(&host_pool, &hosts);
        // 11d: spawn the events.subscribe consumer alongside
        // manifest_watch. Same reconnect-with-backoff shape;
        // delivers WorkflowEvent broadcasts to the main loop.
        let (workflow_watch_rx, _workflow_watch_threads) =
            crate::workflow_watch::spawn_per_host(&host_pool, &hosts);
        // Per-host session-list pollers: fetch `list_sessions` OFF the
        // main thread so the adopt scan never blocks the UI on a remote RPC.
        let (session_poll_rx, _session_poll_threads) = if cfg!(test) {
            (None, Vec::new())
        } else {
            crate::client_session::spawn_session_pollers(&host_pool, &hosts)
        };
        // Per-host dispatch-pending pollers (continuous status ○ indicator).
        // Skipped under cfg(test) — like `attach_worker` — so unit tests never
        // spawn a thread that dials the developer's real local daemon socket.
        let (dispatch_pending_rx, _dispatch_pending_threads) = if cfg!(test) {
            (None, Vec::new())
        } else {
            crate::client_session::spawn_dispatch_pending_pollers(&host_pool, &hosts)
        };

        // Push fanout worker. Owns its own thread; receives
        // owned snapshots from the main thread via mpsc and
        // does the per-host daemon RPC fanout off the keystroke
        // path. See `push_worker` module doc for design.
        let push_worker =
            crate::push_worker::PushWorker::spawn(std::sync::Arc::clone(&host_pool));
        // Off-thread remote-attach worker (production). The deferred-reattach
        // drain dispatches to it so a slow tunnel attach never blocks the UI.
        // Tests use the SYNCHRONOUS inline reattach path (no worker) so the
        // deferred-reattach assertions stay deterministic — no real background
        // attach thread to race.
        if !cfg!(test) { crate::network_watch::spawn(&host_pool); }
        let attach_worker = if cfg!(test) {
            None
        } else {
            Some(crate::attach_worker::AttachWorker::spawn(std::sync::Arc::clone(
                &host_pool,
            )))
        };

        App {
            messages: messages::Messages::load(),            tasks: Vec::new(),
            sidebar_task_parents: HashMap::new(),
            sidebar_done_task_ids: HashSet::new(),
            workspaces: Vec::new(),
            cursor: Cursor::Workspace(0),
            cursor_column: SidebarColumn::Main,
            saved_main_cursor: None,
            session_mru: VecDeque::new(),
            mru_walk: None,
            saved_continuous_uid: None,
            sidebar_view,
            sidebar_filter: None,
            sidebar_filter_dim: false,
            keybinding_helper_visible,
            sidebar_list_state: ListState::default(),
            continuous_list_state: ListState::default(),
            sidebar_page_rows: 0,
            color_grid: None,
            continuous_page_rows: 0,
            view_mode: ViewMode::Sessions,
            planning,
            should_quit: false,
            last_term_size: (80, 24),
            last_adopt_scan: None,
            config,
            global_settings: global_settings::GlobalSettings::load(),
            availability: availability::Availability::load(),
            usage: usage::Usage::default(),
            board: board::Board::default(),
            orgchart: orgchart::OrgChart::default(),
            org: org_model::OrgState::default(),
            roster: roster::Roster::default(),
            place: place::Place::default(),
            focused: true,
            owner_blocked: owner_blocked::OwnerBlocked::default(),
            maintenance: maintenance::Maintenance::load(),
            cleanup_jobs: Vec::new(),
            unread: unread::Unread::default(),
            backend,
            connected: false,
            status_msg: None,
            needs_redraw: true,
            force_clear: false,
            input_mode: InputMode::Normal,
            snapshot_store: agent_memory::SnapshotStore::Local,
            session_form_host: None,
            new_session_reports_to: Default::default(),
            new_session_picker: None,
            form_model: Default::default(),
            pending_report_launches: HashMap::new(),
            start_time: Instant::now(),
            sessions_restored: false,
            manifest_bindings,
            last_session_id_check: Instant::now(),
            last_workflow_tick: Instant::now(),
            workflows,
            workflow_load_errors,
            workflow_runs,
            history_watcher: workflow::history::HistoryWatcher::new(),
            pending_rotations: Vec::new(),
            mouse_capture_enabled: true,
            terminal_selection: None,
            control_queue,
            subtask_flight: None,
            defer_manifest_save: std::cell::Cell::new(false),
            manifest_save_pending: std::cell::Cell::new(false),
            manifest_writer: std::cell::RefCell::new(manifest_writer::ManifestWriter::new(manifest.sidebar_receipts.clone())),
            control_bound,
            control_conflict_pid,
            control_socket_path,
            control_rebind_at: Instant::now() + CONTROL_REBIND_INTERVAL,
            activity_log,
            activity_visible: false,
            hide_continuous,
            continuous_column_on,
            task_colors,
            folded_workspaces,
            folded_divisions,
            folded_org,
            attach_cache: Default::default(),
            task_tree_cache: Default::default(),
            sidebar_plan_cache: Default::default(),
            last_drawn_cursor: None,
            sections,
            workspace_sections,
            workspace_display_anchors: std::cell::RefCell::new(manifest.workspace_display_anchors.clone()),
            member_sections: manifest.member_sections.clone(),
            member_section_migration_done: manifest.member_section_migration_done,
            member_section_migration_issues: manifest.member_section_migration_issues.clone(),
            pending_member_sections: manifest.pending_member_sections.clone(),
            fallback_only_workspace_sections: manifest.fallback_only_workspace_sections.iter().cloned().collect(),
            member_section_migration_open: false,
            sidebar_receipts: manifest.sidebar_receipts.clone(),
            sidebar_pending: HashMap::new(),
            sidebar_retry_at: Instant::now(),
            auto_close_workspaces,
            user_reopened: HashSet::new(),
            last_agent_close_tx,
            last_agent_close_rx,
            bash_sweep_due: (!lifecycle::bash_sweep_marker().exists())
                .then(|| Instant::now() + lifecycle::BASH_SWEEP_DELAY),
            backtest_rows: Vec::new(),
            backtests_folded: false,
            backtest_unfolded_fleets: HashSet::new(),
            memory_cap_status,
            memory_kill_tx,
            memory_kill_rx,
            manifest_watch_rx,
            _manifest_watch_threads,
            workflow_watch_rx,
            _workflow_watch_threads,
            session_poll_rx,
            _session_poll_threads,
            remote_session_lists: std::collections::HashMap::new(),
            unknown_session_preferences: manifest.unknown_session_preferences.iter()
                .chain(manifest.conflicted_session_preferences.iter())
                .map(|(host, uid)| (cm_daemon::host_id::HostId::new(host), uid.clone())).collect(),
            conflicted_session_preferences: manifest.conflicted_session_preferences.iter()
                .map(|(host, uid)| (cm_daemon::host_id::HostId::new(host), uid.clone())).collect(),
            dispatch_pending_rx,
            _dispatch_pending_threads,
            continuous_dispatch_pending: std::collections::HashMap::new(),
            cap_kill_toasted: std::collections::HashSet::new(),
            restart_suppressed_exit_uids: std::collections::HashSet::new(),
            revive_failed: HashMap::new(),
            respawning: HashMap::new(),
            viewed_report: None,
            viewed_pending: Default::default(),
            hosts,
            host_pool,
            skipped_manifest_entries: HashMap::new(),
            pending_remote_reattach: Vec::new(),
            attach_worker,
            attaching: HashMap::new(),
            plan_launches: Vec::new(),
            remote_creates: Vec::new(),
            taskless_seen: HashMap::new(),
            restarts: Vec::new(),
            restores: Vec::new(),
            remote_adds: Vec::new(),
            background_jobs: Vec::new(),
            fork_flights: Vec::new(),
            image_pastes: Vec::new(),
            push_worker,
            last_drawn_view_mode: None,
            last_drawn_input_disc: None,
            alerts: HashMap::new(),
            owner_alerts: HashMap::new(),
            notification_health: HashMap::new(),
            antigravity_hosts: HashSet::new(),
            agent_states: HashMap::new(),
            owner_alert_rows: HashMap::new(),
            dismissed_owner_alerts: HashSet::new(),
            owner_alert_since: HashMap::new(),
            last_alert_frame: 0,
            idle_bucket_fingerprint: 0,
            last_idle_bucket_check: None,
            reconnecting_sessions: std::collections::HashSet::new(),
            attached_tunnel_generation: std::collections::HashMap::new(),
            reattach_backoff: std::collections::HashMap::new(),
            history_fetches: std::collections::HashMap::new(),
            scroll_after_load: std::collections::HashMap::new(),
        }
    }

    /// 10e-d: idempotent cap-kill toast emission. Both the
    /// attach-stream End-frame path (10c-e-3b-fix4b) and the
    /// manifest.watch Exited-diff path (10e-c) converge here,
    /// so a session that's daemon-attached at kill time gets a
    /// single activity-feed entry regardless of which path
    /// arrives first.
    ///
    /// De-dup is per-uid for the TUI process lifetime via
    /// `cap_kill_toasted`. Production uids are monotonic
    /// (`new_session_uid`), so the set entry stays valid for
    /// the session's whole existence. `clear_cap_kill_toast_state`
    /// is the defensive escape hatch for uid reuse (test paths).
    ///
    /// Returns `true` if a toast was actually emitted this call.
    /// Useful for tests that pin the call-vs-suppress contract.
    pub fn try_emit_cap_kill_toast(&mut self, uid: &str) -> bool {
        if self.cap_kill_toasted.contains(uid) {
            return false;
        }
        self.cap_kill_toasted.insert(uid.to_string());
        self.log_activity(uid, CAP_KILL_TOAST_MESSAGE.to_string());
        true
    }

    /// 10e-d: release the cap-kill de-dup entry for a uid so a
    /// re-spawned session under the same uid can toast again.
    /// In production `new_session_uid()` returns fresh monotonic
    /// ids so this is a no-op; the helper exists for test-paths
    /// that simulate the re-spawn case, and as a defensive hook
    /// for spawn sites.
    pub fn clear_cap_kill_toast_state(&mut self, uid: &str) {
        self.cap_kill_toasted.remove(uid);
    }




    // ── Cursor helpers ──────────────────────────────────────────────

    /// Return the workspace index the cursor is currently on.
    fn active_workspace_index(&self) -> Option<usize> {
        if self.workspaces.is_empty() {
            return None;
        }
        let wi = match &self.cursor {
            Cursor::Workspace(wi) => *wi,
            Cursor::Session(wi, _) => *wi,
            Cursor::Backtest(_) | Cursor::Section(_) | Cursor::Division(_) | Cursor::Org(_) => return None,
        };
        (wi < self.workspaces.len()).then_some(wi)
    }

    /// Return the task_id of the session the cursor is on, if any:
    ///   - Cursor::Session → the session's task_id (may be None)
    ///   - Cursor::Workspace → None: A-x there deletes the whole workspace.
    ///     Actions that take the workspace row as its task use
    ///     [`App::cursor_scope_task_id`].
    fn cursor_task_id(&self) -> Option<String> {
        match &self.cursor {
            Cursor::Session(wi, si) => self
                .workspaces
                .get(*wi)
                .and_then(|w| w.sessions.get(*si))
                .and_then(|ts| ts.task_id.clone()),
            Cursor::Workspace(_) => None,
            // Deliberately None even on a Run row: task-scoped actions
            // (A-D done, A-x delete) must not act on a backtest task from
            // the sidebar — the dispatch daemon owns its lifecycle.
            Cursor::Backtest(_) => None,
            // A section header is a display grouping, not a task; nor is a
            // division header (task actions there would hit its root task).
            Cursor::Section(_) | Cursor::Division(_) | Cursor::Org(_) => None,
        }
    }

    /// The task the cursor's row stands for: a session's task, or on a
    /// workspace row the workspace's task when exactly one is bound
    /// (`App::workspace_task`; the workspace row replaced the task header,
    /// 2026-11-05). A-d, A-s and A-f launch use it.
    fn cursor_scope_task_id(&self) -> Option<String> {
        match &self.cursor {
            Cursor::Workspace(wi) => self.workspace_task(*wi),
            _ => self.cursor_task_id(),
        }
    }

    /// Return a reference to the active terminal session (workspace + session).
    fn active_session(&self) -> Option<(&Workspace, &TerminalSession)> {
        match &self.cursor {
            Cursor::Session(wi, si) => {
                let ws = self.workspaces.get(*wi)?;
                let ts = ws.sessions.get(*si)?;
                Some((ws, ts))
            }
            // In the Task sub-view a workspace header is a tree row
            // (app/tree.rs): Space/Enter fold it, and no keys reach a
            // terminal from it, even when the workspace has a single
            // session (that session is one row down).
            Cursor::Workspace(_) if self.workspace_header_is_tree_row() => None,
            Cursor::Workspace(wi) => {
                let ws = self.workspaces.get(*wi)?;
                if ws.sessions.len() == 1 {
                    Some((ws, &ws.sessions[0]))
                } else {
                    None
                }
            }
            // No PTY behind backtest rows — plain keys fall through to the
            // fold toggle in input.rs instead of a terminal.
            Cursor::Backtest(_) | Cursor::Section(_) | Cursor::Division(_) | Cursor::Org(_) => None,
        }
    }

    /// Return a mutable reference to the active terminal session.
    fn active_session_mut(&mut self) -> Option<&mut TerminalSession> {
        match &self.cursor {
            Cursor::Session(wi, si) => {
                let ws = self.workspaces.get_mut(*wi)?;
                ws.sessions.get_mut(*si)
            }
            Cursor::Workspace(_) if self.workspace_header_is_tree_row() => None,
            Cursor::Workspace(wi) => {
                let ws = self.workspaces.get_mut(*wi)?;
                if ws.sessions.len() == 1 {
                    Some(&mut ws.sessions[0])
                } else {
                    None
                }
            }
            Cursor::Backtest(_) | Cursor::Section(_) | Cursor::Division(_) | Cursor::Org(_) => None,
        }
    }

    // ── Workspace / task lookup helpers ─────────────────────────────

    fn workspace_index_by_id(&self, id: &str) -> Option<usize> {
        self.workspaces.iter().position(|w| w.id == id)
    }
}

/// Resolve a `(workspace_id, session_uid)` pair to current `(ws_index,
/// session_index)`. Returns `None` if either has been removed since the
/// IDs were captured. Free function so it can be unit-tested against a
/// hand-rolled `&[Workspace]` without building a full `App`.
fn resolve_session_by_ids(
    workspaces: &[Workspace],
    workspace_id: &str,
    session_uid: &str,
) -> Option<(usize, usize)> {
    let wi = workspaces.iter().position(|w| w.id == workspace_id)?;
    let si = workspaces[wi]
        .sessions
        .iter()
        .position(|s| s.uid == session_uid)?;
    Some((wi, si))
}

impl App {

    /// First task bound to the given workspace, if any. Used by push/pull
    /// (which need *a* representative task) and the detail panel (shows one
    /// prompt). Multi-task workspaces have no canonical ordering; first-
    /// insertion-wins.
    fn first_task_for_ws(&self, ws_id: &str) -> Option<&TaskEntry> {
        self.tasks
            .iter()
            .find(|t| t.workspace_id.as_deref() == Some(ws_id))
    }

    /// A workspace is "past" if it's been put away but its worktree may still
    /// be on disk. Cloud workspaces never qualify — there's no worktree to
    /// reopen and the VM may be gone. Local workspaces qualify when either:
    ///   - `is_closed = true` (explicit A-W close), or
    ///   - they have no live sessions AND every bound task is done.
    /// An unbound, sessionless, open workspace is NOT past — it's a fresh
    /// workspace waiting for sessions.
    fn is_past_workspace(&self, wi: usize) -> bool {
        let Some(ws) = self.workspaces.get(wi) else {
            return false;
        };
        if ws.is_cloud {
            return false;
        }
        if ws.is_closed {
            return true;
        }
        if !ws.sessions.is_empty() {
            return false;
        }
        let bound: Vec<&TaskEntry> = self
            .tasks
            .iter()
            .filter(|t| t.workspace_id.as_deref() == Some(&ws.id))
            .collect();
        !bound.is_empty()
            && bound
                .iter()
                .all(|t| matches!(t.api_status, TaskStatus::Done))
    }

    /// Compute effective task status: derived from its workspace's sessions
    /// when bound (`ws`, found by the caller from an index: the manifest
    /// holds thousands of workspaces), otherwise falls back to api_status.
    fn task_status_in(task: &TaskEntry, ws: Option<&Workspace>) -> TaskStatus {
        if let Some(ws) = ws {
            if ws.sessions.iter().any(|s| s.status == SessionStatus::Running) {
                return TaskStatus::Running;
            }
            if ws.sessions.iter().any(|s| s.status == SessionStatus::Idle) {
                return TaskStatus::Blocked;
            }
            if ws.worker_vm.as_deref().is_some_and(|s| !s.is_empty()) {
                return task.api_status.clone();
            }
        }
        task.api_status.clone()
    }

    // ── MRU quick-switch (A-;) + palette jump plumbing ──────────────

    // ── Fuzzy-find palette (A-p) ────────────────────────────────────

    // ── Task-detail peek (A-i) ──────────────────────────────────────

    // ── Event processing ────────────────────────────────────────────

    fn set_status_msg(&mut self, msg: &str) {
        self.status_msg = Some((msg.to_string(), Instant::now()));
    }

    // ── Input handling ──────────────────────────────────────────────

    // ── Session management ──────────────────────────────────────────


    // (Retired: `cycle_active_host` / `A-H` — the global active_host is gone;
    // host is a per-workspace attribute. See DESIGN_REMOVE_GLOBAL_HOST.md.)

    /// Kitty graphics passthrough: handle each pane's image commands and
    /// queries, queueing outer-terminal bytes (flushed by the main loop
    /// between frames) and writing replies into the panes.
    pub fn pump_graphics(&mut self) {
        let Some(caps) = crate::graphics::outer::caps() else {
            return;
        };
        let cell = crate::graphics::outer::cell_pixels();
        for ws in &mut self.workspaces {
            for ts in &mut ws.sessions {
                let session = &mut ts.session;
                let Some(graphics) = session.graphics.as_mut() else {
                    continue;
                };
                let term = &session.term;
                let out = graphics.pump(|| {
                    use alacritty_terminal::grid::Dimensions;
                    let term = term.lock();
                    crate::graphics::PaneCtx {
                        cols: term.columns() as u16,
                        rows: term.screen_lines() as u16,
                        cell,
                        version: &caps.version,
                    }
                });
                crate::graphics::outer::queue(&out.outer);
                if !out.pane.is_empty() && !session.exited {
                    let _ = session.write(&out.pane);
                }
            }
        }
    }

    /// Handle terminal resize.
    pub fn resize_terminals(&mut self, cols: u16, rows: u16) {
        crate::graphics::outer::refresh_cell_size();
        self.last_term_size = (cols, rows);
        for ws in &mut self.workspaces {
            for ts in &mut ws.sessions {
                ts.session.resize(cols, rows);
            }
        }
    }

    // ── Drawing ──────────────────────────────────────────────────────

}

// ═══════════════════════════════════════════════════════════════════════════
//                            Workflow integration
// ═══════════════════════════════════════════════════════════════════════════

// ═══════════════════════════════════════════════════════════════════════════
//                         Workflow modal rendering
// ═══════════════════════════════════════════════════════════════════════════

// `drop_run_from_in_mem` + `drop_inactive_runs_from_in_mem` (the run-mirror
// lifecycle GC) moved to `crate::workflow::observer` (re-imported at the top of
// this file).

// Append a diagnostic line for a workflow run to its `tick.log`.
//
// Lives in `~/.cm/workflow-runs/<run_id>/tick.log`. Rate-limited to at most
// one distinct message per run per second to avoid spamming the file on every
// tick of the main loop. Best-effort — ignores all I/O errors.
// `log_tick` + its `TICK_LOG_MAX_BYTES` cap moved to
// `crate::workflow::observer` (re-exported below) as the first extraction of
// workflow-observation glue out of this file.

/// Concatenated source of the `app` module tree, for the migration guard
/// tests that assert invariants by scanning the source text. Pre-split these
/// scans read the single monolithic app.rs; the corpus now spans the
/// extracted submodules as well.
// NOTE: extracted submodules come FIRST so that real definitions precede
// the guard tests' own string literals (which live in the later files) in
// `find()` scans, mirroring the pre-split file order.
#[cfg(test)]
const APP_SRC_FOR_SCAN: &str = concat!(
    include_str!("app/backtests.rs"),
    include_str!("app/sections.rs"),
    include_str!("app/model.rs"),
    include_str!("app/nav.rs"),
    include_str!("app/workflow_ui.rs"),
    include_str!("app/persist.rs"),
    include_str!("app/draw.rs"),
    include_str!("app.rs"),
    // Ordering rule: a file whose test-mod literals collide with a
    // find()-scanned definition must come AFTER the file holding that
    // definition. events/remote/input collided with root definitions
    // during the split; new submodules must be placed by the same rule.
    include_str!("app/input.rs"),
    include_str!("app/events.rs"),
    include_str!("app/remote.rs"),
    include_str!("app/lifecycle.rs"),
);

/// Per-file view of the same corpus, for scans that must separate production
/// from test code. Layout invariant (keep it): every app source file — this
/// root included — carries ALL its `#[cfg(test)]` items at the tail, so
/// production text is exactly the prefix before the first line-anchored
/// `#[cfg(test)]`. No brace tracking: test string literals defeat it.
#[cfg(test)]
const APP_SRC_FILES: &[&str] = &[
    include_str!("app/backtests.rs"),
    include_str!("app/model.rs"),
    include_str!("app/nav.rs"),
    include_str!("app/workflow_ui.rs"),
    include_str!("app/persist.rs"),
    include_str!("app/draw.rs"),
    include_str!("app.rs"),
    include_str!("app/input.rs"),
    include_str!("app/events.rs"),
    include_str!("app/remote.rs"),
    include_str!("app/lifecycle.rs"),
];

/// Production-only text of the app module tree: each file truncated at its
/// first line-anchored `#[cfg(test)]`, for guards that pin "no such call
/// site in production code".
#[cfg(test)]
fn app_prod_src() -> String {
    let mut out = String::new();
    let attr = "\n#[cfg(test)]";
    for src in APP_SRC_FILES {
        match src.find(attr) {
            Some(i) => out.push_str(&src[..i]),
            None => out.push_str(src),
        }
        out.push('\n');
    }
    out
}
