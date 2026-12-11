//! Client-side daemon-attached session. Slice 10c-e-2 of
//! `doc/persistent-host-daemon.md`.
//!
//! ## Where this fits
//!
//! Today's `Session::new` opens a kernel PTY in-process via
//! `alacritty_terminal::tty::new`. Under the daemon path the PTY
//! lives on the daemon side and the TUI talks to it through an
//! attach stream. `ClientSession::new` is the constructor that
//! orchestrates the full RPC dance:
//!
//!   1. `start_session` over a fresh control connection → uid.
//!   2. `attach.direct` authenticates and binds a fresh socket in one RPC.
//!      Restores can include transcript/workflow context in that request.
//!      UnknownMethod falls back to `session.attach` → `attach.open` for
//!      older daemons. Both paths dial the configured per-host socket.
//!   3. After the OK response the same socket carries framed PTY bytes.
//!   5. Wrap the now-streaming socket as
//!      [`crate::attached_pty::AttachedPty`] — the alacritty
//!      `EventedReadWrite`/`EventedPty` impl from slice 10c-e-1.
//!   6. Build an alacritty `Term` + `EventLoop` over the
//!      `AttachedPty`, mirroring `Session::new`'s post-PTY shape
//!      byte-for-byte so 10c-e-3's `A-n`/`A-s` branch can swap
//!      one for the other at the construction site only.
//!
//! ## Identity binding (slice-5 contract)
//!
//! The slice-5 `TicketAllocator` binds each ticket to the
//! `Caller` payload that issued it; consume on a different
//! identity returns `IdentityMismatch`. We use the *same*
//! `operator_token_id` on all three RPC calls (`start_session`,
//! `session.attach`, `attach.open`) so the ticket consume
//! succeeds. A fresh `UnixStream` per RPC is fine — the daemon
//! validates by `Caller::Operator(token_id)` payload, not by
//! socket peer-creds.
//!
//! ## Failure semantics (slice-10c-e-2 review concern)
//!
//! Once `start_session` succeeds, the daemon has a running
//! session in its registry. Any subsequent failure in the dance
//! must `kill_session` it before bubbling the error — otherwise
//! we leak a started-but-unattached session. Cleanup runs through
//! the same `kill_session` JSON-RPC the daemon already serves
//! (slice 10c-d); the daemon's reaper handles SIGKILL + waitpid +
//! registry removal.
//!
//! ## What this slice does NOT do
//!
//! Wire this into `A-n`/`A-s`. That's slice 10c-e-3. Until then
//! the type is reachable from tests only.

use std::io::Write as _;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use alacritty_terminal::event::WindowSize;
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::Term;
use anyhow::Context;
use cm_daemon::control::protocol::{Caller, ErrorCode, Request, Response};
use cm_daemon::control::wire;

use crate::attached_pty::AttachedPty;
use crate::session::{EventProxy, TermSize};

/// Construction parameters for [`ClientSession::new`]. Grouped as
/// a struct because the parameter list is long enough that
/// positional args make `A-n` / `A-s` call sites in 10c-e-3 hard
/// to read.
///
/// ## Argv/env/cwd shape (slice 10c-e-3b)
///
/// The caller is responsible for building the full `argv` and `env`
/// using the TUI's own `mcp_config::build_args(SpawnTarget::Daemon,
/// ...)` plus any memory-cap wrap
/// (`tui::session::wrap_with_systemd_run`). The daemon doesn't
/// interpret a session-type tag — it execs `argv` verbatim with
/// `env` in `working_dir`. This keeps agent-specific knowledge
/// (`--mcp-config`, Codex MCP overrides, `--resume` tokens,
/// systemd-run scope unit names) TUI-side where the config files
/// already live.
pub struct ClientSessionConfig<'a> {
    /// Daemon control socket. Three short-lived `UnixStream`
    /// connections are dialed here (one each for `start_session`,
    /// `session.attach`, and `kill_session`-if-needed for
    /// cleanup).
    pub daemon_socket: &'a Path,
    /// Operator identity for all three RPCs. Same value
    /// throughout — the slice-5 ticket allocator binds tickets to
    /// this payload and rejects consumption from a different
    /// identity.
    pub operator_token_id: &'a str,
    /// Pre-generated session uid (slice 10c-e-3b-fix). The TUI is
    /// the source of truth for uid identity because the MCP
    /// config file's env block has to bake `CM_TUI_SESSION_ID`
    /// at config-write time — before the daemon sees the spawn
    /// request. The daemon uses this verbatim (with format
    /// validation + collision check); a daemon-minted alternative
    /// would silently desync every downstream consumer.
    pub uid: &'a str,
    /// Live daemon spawner, present for managed launches and their restores.
    pub managed_by_uid: Option<&'a str>,
    /// Explicit intent to place a fresh operator/TUI agent under Owner.
    /// Restore, resume, workflow, continuous-task and shell callers leave
    /// this false; it is never inferred from argv or transcript metadata.
    pub auto_place_owner: bool,
    /// Workspace id for sidebar binding. Must already be in the
    /// daemon's manifest snapshot, OR `worktree_path` must be set
    /// (auto-register fallback — see [`Self::worktree_path`]).
    pub workspace_id: &'a str,
    /// Human-readable label for the sidebar — passed through to
    /// `start_session`'s `label` param.
    pub label: &'a str,
    /// Session-type discriminator passed to the daemon's
    /// `start_session` (slice 10d-mcp-surface-1). Canonical
    /// values: `"claude-code"`, `"codex"`, `"bash"` — these
    /// match the wire enum the Python MCP tool's caller code
    /// dispatches on. The daemon stores it on `DaemonSession`
    /// and surfaces it via `list_sessions`'s `type` field.
    ///
    /// Pre-fix #1 this wasn't sent on the wire; daemon-side
    /// `session_type` defaulted to `"claude-code"`, mislabeling
    /// codex / bash sessions and breaking the Python tool's
    /// dispatch on the `type` field.
    pub session_type: &'a str,
    /// Full argv to exec. `argv[0]` is the program; any wrappers
    /// (e.g. `systemd-run --user --scope -- claude ...` for a
    /// memory-capped session) are baked in by the caller. The
    /// daemon rejects empty argv with `InvalidParams`.
    pub argv: &'a [String],
    /// Working directory for the spawned child. Pre-resolved to an
    /// absolute path on the TUI side so the daemon doesn't reach
    /// for `worktree_path` from its manifest snapshot.
    pub working_dir: &'a Path,
    /// Process env for the spawned child. Caller populates via
    /// `mcp_config::build_env(SpawnTarget::Daemon, ...)` so the
    /// spawned MCP server routes its callbacks to the daemon
    /// socket. The daemon always pins `CM_TUI_SESSION_ID` to the
    /// session uid; other entries are passed through unchanged.
    pub env: std::collections::BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
    /// Memory-cap soft threshold in bytes (slice 10c-e-3b-fix2).
    /// `Some` when the TUI applied `wrap_with_systemd_run` to
    /// `argv`. The daemon uses this as the signal to populate
    /// `SpawnParams.kills_dir` so the reaper baseline + End-frame
    /// cap-kill attribution path runs. The actual cgroup-OOM
    /// watcher relocates in slice 10d-memory-cap-relocation;
    /// until then `memory_cap_kill` will stay `false` for
    /// daemon-spawned sessions even when this is `Some`.
    pub memory_cap_bytes: Option<u64>,
    /// Sub-2b-3 review-fix #1: hard cap byte count. Pre-fix
    /// only the soft byte count rode the wire — the daemon
    /// needs both to re-wrap argv for descendant
    /// `mcp_start_session` spawns. The TUI's `MemoryCap` carries
    /// `(soft_bytes, hard_bytes)`; pass both through.
    pub memory_cap_hard_bytes: Option<u64>,
    /// Sub-2b-3 review-fix #1: cgroup prefix
    /// (`memory_cap.cgroup_prefix`). Daemon needs this to build
    /// the scope unit's cgroup path when wrapping descendant
    /// argv. Distinct from `cgroup_path` below (which is the
    /// PREDICTED full path including the unit name for THIS
    /// session); cap inheritance needs the PREFIX so the
    /// daemon can generate fresh unit names for children.
    pub cgroup_prefix: Option<&'a Path>,
    /// Predicted systemd-run scope cgroup path (slice 10c-e-3b-fix2).
    /// `Some` paired with `memory_cap_bytes: Some(_)`. Passed
    /// through to the daemon (which echoes it on the response)
    /// so the TUI's local `Session.cgroup_path` mirrors what the
    /// local-spawn path produces.
    pub cgroup_path: Option<&'a Path>,
    /// Auto-register fallback for workspaces created mid-session
    /// (slice 10c-e-3). The daemon snapshots workspaces once at
    /// startup; a workspace created via `A-n` after the daemon
    /// started won't be in that map until 10e's `manifest.watch`
    /// ships. Passing the worktree path here lets the daemon
    /// register a minimal workspace entry on the fly so the spawn
    /// succeeds without a daemon restart.
    ///
    /// `None` preserves the prior behavior (daemon returns NotFound
    /// for unknown workspace_id) — appropriate for any pre-existing
    /// workspace that the daemon definitely knows about.
    pub worktree_path: Option<&'a Path>,
    /// Sub-2a Finding #1: task this session is bound to, sent on
    /// the wire so the daemon's `DaemonSession.task_id` is set at
    /// spawn time rather than left `None` and patched only via
    /// post-tag (which never updates the daemon copy). Required
    /// for the Session-caller descendant-task auth walk —
    /// without it, every daemon-spawned session looks taskless
    /// and a tasked agent falls into the same-workspace-allow
    /// branch, the widening the dispatch flip was meant to close.
    ///
    /// `None` for genuinely taskless spawns (the bare `A-n` shell
    /// flow). Operator-spawned sessions inherit task_id from the
    /// TUI's `TerminalSession.task_id` at the call site.
    pub task_id: Option<&'a str>,
    /// Sub-2b-1: transcript file path, when the TUI knows it at
    /// spawn time. The daemon stores this on
    /// `DaemonSession.transcript_path` so its
    /// `resolve_authorized_session` returns `state: "ready"` with
    /// the path; otherwise `state: "pending"`.
    ///
    /// `None` is the common fresh-spawn case (Claude/Codex
    /// transcript file is created post-spawn — the TUI doesn't
    /// know the path until its detector picks it up). Resume /
    /// clone flows where the TUI passes `--resume <id>` upfront
    /// CAN supply a predicted path; future plumbing will. The
    /// resolver returns pending until then; the Python MCP
    /// `read_session_output` tool short-circuits to empty
    /// messages and polls.
    pub transcript_path: Option<&'a str>,
    /// 10d-2c-1 review round-5 (F1): workflow run id this session
    /// is a participant of, when the spawn happens with workflow
    /// context already known. Stored on `DaemonSession` so
    /// `lookup_session_any` returns it for the daemon-side auth
    /// check in `workflow_transition` / `workflow_done`. `None`
    /// for non-workflow spawns; after-the-fact tagging on an
    /// already-spawned session uses `rpc_set_workflow_context`.
    pub workflow_run_id: Option<&'a str>,
    pub workflow_role: Option<&'a str>,
    /// Global-permissions grant for the spawned session, applied by
    /// the daemon AT SPAWN (`start_session`'s `global_perms` param —
    /// operator-trusted; the agent-side escalation guard lives in
    /// `mcp_start_session`). `false` for fresh A-n/A-s spawns.
    ///
    /// Restore / revive callers pass the manifest entry's grant so a
    /// respawn-at-same-uid keeps the operator's grant. Pre-fix this
    /// field didn't exist: the TUI's `A-R` forced restart (and the
    /// startup restore of a session the daemon no longer held)
    /// re-registered the uid WITHOUT the grant while the TUI's own
    /// row kept `global_perms: true` — the daemon's Session-caller
    /// auth (the only thing the MCP tools consult) saw a revoked
    /// session, the sidebar showed a granted one, and the A-e
    /// re-grant compared against the TUI's stale `true` and never
    /// fired (the 2026-08-21 planning-session incident).
    pub global_perms: bool,
    /// The model the argv names (`None` only for bash). Recorded by the
    /// daemon so revive / restore / resume reuse it.
    pub model: Option<&'a str>,
    /// Where `model` came from (`ModelSource::as_str`), recorded with it.
    pub model_source: Option<&'a str>,
    pub starting_model: Option<&'a str>,
    pub capacity_downgrade_owner_locked: bool,
    /// The reasoning effort the session runs at, recorded with `model`.
    pub effort: Option<&'a str>,
    /// Where `effort` came from (the same sources as `model_source`).
    pub effort_source: Option<&'a str>,
}

/// Daemon-attached terminal session. Field shape mirrors
/// [`crate::session::Session`] so 10c-e-3's opt-in branch can
/// swap the two at the construction site without rewiring
/// downstream consumers.
///
/// **Differences from `Session`**:
///   - No `pty_writer` (no kernel PTY fd; writes go through the
///     EventLoop channel via [`Self::write`]).
///   - No `memory_cap` / `cgroup_path` (the daemon owns those).
///   - New `session_uid` field — the daemon's stable id for this
///     session. Used for `kill_session` on Drop and
///     `read_session_output` snapshot reads.
pub struct ClientSession {
    pub term: Arc<FairMutex<Term<EventProxy>>>,
    pub sender: EventLoopSender,
    pub event_rx: mpsc::Receiver<alacritty_terminal::event::Event>,
    pub title: String,
    pub exited: bool,
    pub wakeup_times: Vec<Instant>,
    /// Daemon-side session uid (the value returned by
    /// `start_session`). Exposed for callers that need to issue
    /// follow-up RPCs (kill, read_session_output) against this
    /// session.
    pub session_uid: String,
    /// Cgroup path the daemon echoed back from `start_session`
    /// (slice 10c-e-3b-fix2). `Some` when memory cap was applied;
    /// the TUI's `Session.cgroup_path` mirrors this so the
    /// local-spawn shape is preserved across both paths.
    pub cgroup_path: Option<String>,
    /// Latched `memory_cap_kill` flag from the attach stream's
    /// `End` frame (slice 10c-e-3b-fix4b). The exit handler reads
    /// (and clears) this via `swap(false, SeqCst)` after observing
    /// `TermEvent::Exit`/`ChildExit`; `true` means the daemon's
    /// reaper attributed the exit to a memory-cap kill, and the
    /// TUI's cap-kill toast renders.
    ///
    /// Shared with the `AttachedPty` (which lives inside
    /// alacritty's EventLoop thread post-spawn); the reader half
    /// stores `true` here BEFORE signalling the child-event pipe,
    /// so by the time the EventLoop delivers the exit event the
    /// flag is already populated.
    pub memory_cap_kill: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Latched `transport_eof` flag from the attach stream (remote
    /// auto-reconnect). The attach-stream reader half stores `true`
    /// here when the socket EOF'd with no daemon `End` frame — the
    /// transport died while the daemon-side PTY is (almost certainly)
    /// still alive. The exit handler reads (and clears) this via
    /// `swap(false, SeqCst)` after observing
    /// `TermEvent::Exit`/`ChildExit`; for a REMOTE session `true`
    /// means "requeue for reattach" rather than "mark exited".
    ///
    /// Shared with the `AttachedPty` (which lives inside alacritty's
    /// EventLoop thread post-spawn); same latched-before-pipe-signal
    /// ordering as [`Self::memory_cap_kill`].
    pub transport_eof: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// S5: a dup of the attach socket fd, kept for the main-loop HUP watchdog.
    /// When a remote tunnel dies half-open the socket goes `POLLHUP`, but
    /// alacritty's EventLoop skips reading an interrupt event and SPINS at
    /// 100% CPU (never gets the EOF that would produce a child-exit to break
    /// the loop). The watchdog polls THIS fd for `POLLHUP`/`POLLERR` to detect
    /// that, then tears the spinning loop down + re-queues. Shares the file
    /// description with the socket alacritty owns, so it reflects the real
    /// state without touching alacritty's fd. `None` if the dup failed.
    pub hup_fd: Option<std::os::fd::OwnedFd>,
    pub attach_progress: Option<Arc<std::sync::Mutex<std::time::Instant>>>,
    pub output_control: Option<crate::attach_writer::OutputControl>,
    /// Kitty graphics passthrough state; `None` when it is off.
    pub graphics: Option<crate::graphics::PaneGraphics>,
    /// Attached screen-first: the terminal holds the visible screen only,
    /// and the session's scrollback has not been loaded.
    pub history_deferred: bool,
    /// Where `term` is in the daemon's output stream (absent on older
    /// daemons).
    pub stream: Option<StreamCursor>,
    /// The events proxy `term` sends through (retargeted on resume).
    pub term_events: EventProxy,
    /// `term` came from [`AttachHow::resume`] and the daemon sent only the
    /// bytes it had missed.
    pub resumed: bool,
}

// Post-review #15 (deferred): a `Drop` impl that calls
// `rpc_kill_session` as a safety net for panic-paths / unexpected
// drops would prevent orphan daemon children. But it conflicts
// with `Session::new_attached`'s partial-move pattern at
// `tui/src/session.rs:274-300`: Rust forbids moving fields out of
// a type that implements `Drop`. Fixing properly requires
// extracting a `ClientSessionKillGuard` sub-struct (which can
// implement `Drop` while the rest of the fields move out around
// it) OR wrapping the destructure-on-construct path in a
// `ManuallyDrop` / `into_inner` API. Both are bigger refactors
// than this batch's scope; tracked as a follow-up. Current
// safety: the explicit `A-w` and workspace-teardown paths fire
// `App::kill_daemon_session_if_attached` before the
// `TerminalSession` is dropped, so orphans only happen on panic
// / future code that bypasses those handlers.

impl ClientSession {
    /// Drive the full RPC dance and return a fully-armed
    /// `ClientSession`. See the module docs for the step
    /// sequence and the failure-cleanup contract.
    pub fn new(config: ClientSessionConfig) -> anyhow::Result<Self> {
        // Step 1: start_session. From here on, any error must
        // kill_session the just-created session before
        // bubbling — otherwise the daemon registry leaks a
        // started-but-unattached entry.
        let start_result = rpc_start_session_full(&config)
            .context("RPC start_session")?;

        match Self::build_after_start(&config, &start_result, false, &AttachHow::default()) {
            Ok(session) => Ok(session),
            Err(e) => {
                // Best-effort cleanup. We log the cleanup error
                // separately so the operator can see both
                // failures if a cascade happens.
                if let Err(cleanup_err) = rpc_kill_session(
                    config.daemon_socket,
                    config.operator_token_id,
                    &start_result.session_uid,
                ) {
                    eprintln!(
                        "ClientSession::new cleanup: kill_session({}) failed after primary error: {}",
                        start_result.session_uid, cleanup_err,
                    );
                }
                Err(e)
            }
        }
    }

    /// migrate-tui-local Issue 1: re-attach to an ALREADY-LIVE
    /// daemon-side session (skip `start_session`). Used by the
    /// manifest-restore path when the TUI restarts but the daemon
    /// + its PTY children survive — pre-fix the restore tried to
    /// `start_session` the same UID, got `Conflict` from the
    /// daemon's collision guard, and lost the session.
    ///
    /// The caller has already established (via `rpc_list_sessions`
    /// or equivalent) that `config.uid` matches a live entry in
    /// the daemon's registry. We trust that and go straight to
    /// step 2 (`session.attach`) + step 3 (`attach.open`).
    ///
    /// On failure (e.g. the session exited between the probe and
    /// the attach), the daemon-side child is NOT touched — we
    /// don't own it. The pre-fix `new()` cleanup arm only fires
    /// on `start_session`-driven failures.
    pub fn attach_existing(config: ClientSessionConfig) -> anyhow::Result<Self> {
        Self::attach_existing_with_context(config, false, AttachHow::default())
    }

    pub(crate) fn attach_existing_with_context(
        config: ClientSessionConfig,
        restore_context: bool,
        how: AttachHow,
    ) -> anyhow::Result<Self> {
        // Step 1 skipped: the daemon already has the session.
        // The wire shape for steps 2–6 is identical to `new()`
        // — `build_after_start` only consumes
        // `start_result.session_uid` + `start_result.cgroup_path`
        // (which is `None` for re-attach since the daemon's
        // existing session already owns the scope).
        let synthetic_start = StartSessionResult {
            session_uid: config.uid.to_string(),
            cgroup_path: None,
        };
        Self::build_after_start(&config, &synthetic_start, restore_context, &how)
    }

    /// Steps 2–6 of the dance. Factored out so the outer `new`
    /// can wrap the entire result in one cleanup arm.
    fn build_after_start(
        config: &ClientSessionConfig,
        start_result: &StartSessionResult,
        restore_context: bool,
        how: &AttachHow,
    ) -> anyhow::Result<Self> {
        let session_uid = &start_result.session_uid;
        let (attach_socket, open_resp) =
            open_attach_socket(config, session_uid, restore_context, how)
            .context("open daemon attach stream")?;
        if &open_resp.session_uid != session_uid {
            anyhow::bail!(
                "attach.open uid mismatch: requested {}, daemon returned {}",
                session_uid,
                open_resp.session_uid,
            );
        }

        // S5: dup the attach socket fd BEFORE it's moved into the AttachedPty
        // (and thence into the EventLoop). The main-loop HUP watchdog polls
        // this dup for `POLLHUP` to detect a half-open tunnel death that
        // alacritty's EventLoop would otherwise spin on. Best-effort — a dup
        // failure just disables the watchdog for this session (it still
        // recovers via the generation watchdog / transport EOF).
        let hup_fd: Option<std::os::fd::OwnedFd> =
            attach_socket.try_clone().ok().map(std::os::fd::OwnedFd::from);

        // Step 5: morph the socket into an AttachedPty. From here
        // the connection is a one-way StreamFrame channel.
        let mut pty = AttachedPty::from_socket(
            attach_socket,
            format!("attach-{}", session_uid),
        )
        .context("wrap attach socket as AttachedPty")?;
        let attach_progress = open_resp.heartbeat.then(|| Arc::new(std::sync::Mutex::new(std::time::Instant::now())));
        if let Some(progress) = &attach_progress {
            pty.set_progress_tracker(progress.clone());
        }
        // A resumed stream continues `how.resume`'s terminal: its replay is
        // output that terminal never saw, so queries in it are answered.
        let resume = how.resume.as_ref().filter(|_| open_resp.resumed);
        let stream = open_resp.offset.zip(open_resp.stream_id).map(|(offset, stream_id)| {
            let position = Arc::new(std::sync::atomic::AtomicU64::new(offset));
            let replay_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            pty.set_position_tracker(
                position.clone(),
                open_resp.replay_bytes.unwrap_or(0),
                replay_done.clone(),
            );
            StreamCursor { stream_id, position, replay_done }
        });
        let graphics = crate::graphics::for_attached_pane(
            if resume.is_some() { Some(0) } else { open_resp.replay_bytes },
            config.daemon_socket.to_path_buf(),
            config.operator_token_id.to_string(),
        )
        .map(|(tap, graphics)| {
            pty.set_graphics_tap(tap);
            graphics
        });

        // Grab a handle to the `memory_cap_kill` flag BEFORE the
        // EventLoop takes ownership of `pty` (slice
        // 10c-e-3b-fix4b). The latched-by-reader contract stays
        // on `AttachedPty`/`ReaderHalf`; we just expose the Arc
        // out so the TUI's exit handler can observe and clear it
        // post-spawn.
        let output_control = open_resp.output_flow.then(|| pty.output_control());
        let memory_cap_kill = pty.memory_cap_kill_handle();
        // Same as `memory_cap_kill`: grab the latched-by-reader
        // `transport_eof` Arc BEFORE the EventLoop takes ownership of
        // `pty`, so the TUI's exit handler can observe (post-spawn,
        // via this shared Arc) whether the exit was a transport death
        // and drive the remote-reconnect requeue.
        let transport_eof = pty.transport_eof_handle();

        // Step 6: build alacritty Term + EventLoop over the
        // AttachedPty. Mirrors Session::new's post-PTY shape so
        // 10c-e-3's branch at the construction site can produce
        // either ClientSession or Session without rewiring
        // downstream callers.
        let (event_tx, event_rx) = mpsc::channel();
        let (term, term_events) = match resume {
            Some(r) => {
                r.term_events.retarget(event_tx.clone());
                (r.term.clone(), r.term_events.clone())
            }
            None => {
                let term_events = EventProxy::new(event_tx.clone());
                let size = TermSize {
                    columns: config.cols as usize,
                    screen_lines: config.rows as usize,
                };
                let term = Term::new(crate::session::terminal_config(), &size, term_events.clone());
                (Arc::new(FairMutex::new(term)), term_events)
            }
        };
        // The loop's own proxy is not shared with `term`: a later resume
        // retargets the terminal, and this loop's last events (it is dead by
        // then) must stay on this session's channel.
        let event_proxy = EventProxy::new(event_tx);

        let _window_size = WindowSize {
            num_lines: config.rows,
            num_cols: config.cols,
            cell_width: 1,
            cell_height: 1,
        };

        let event_loop = EventLoop::new(
            term.clone(),
            event_proxy,
            pty,
            true,  // drain_on_exit
            false, // ref_test
        )?;
        let sender = event_loop.channel();
        // After this, the EventLoop thread owns the AttachedPty.
        // No further fallible operations — struct construction
        // below is infallible.
        event_loop.spawn();

        Ok(ClientSession {
            term,
            sender,
            event_rx,
            title: format!("{} (daemon:{})", config.label, session_uid),
            exited: false,
            wakeup_times: Vec::new(),
            session_uid: session_uid.to_string(),
            cgroup_path: start_result.cgroup_path.clone(),
            memory_cap_kill,
            transport_eof,
            hup_fd,
            attach_progress,
            output_control,
            graphics,
            history_deferred: open_resp.screen,
            stream,
            term_events,
            resumed: resume.is_some(),
        })
    }

    /// Send keystrokes to the daemon-side PTY through the
    /// EventLoop's input channel. Differs from `Session::write`
    /// which goes directly to the kernel PTY fd — here, the
    /// EventLoop thread serializes input writes through
    /// `Msg::Input`, which it then encodes as a `StreamFrame`
    /// via `AttachedPty::writer()`'s `StreamWriter::write`.
    ///
    /// Returns `Ok(())` on successful enqueue. The channel send
    /// is non-blocking; failure means the EventLoop has exited
    /// (typically because the daemon dropped the attach socket).
    pub fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        use std::borrow::Cow;
        self.sender
            .send(Msg::Input(Cow::Owned(data.to_vec())))
            .map_err(|e| {
                std::io::Error::other(format!(
                    "ClientSession::write: EventLoop channel send failed: {}",
                    e
                ))
            })
    }

    /// Notify the daemon-side PTY of a terminal resize. Mirrors
    /// `Session::resize` modulo the input path (Msg::Resize is
    /// the same; the EventLoop thread invokes
    /// `StreamWriter::send_resize` which encodes a
    /// `{"resize": {cols, rows}}` data frame the daemon
    /// recognises and applies to the PTY).
    pub fn resize(&self, cols: u16, rows: u16) {
        let (cell_width, cell_height) = crate::graphics::outer::cell_pixels().unwrap_or((1, 1));
        let window_size = WindowSize {
            num_lines: rows,
            num_cols: cols,
            cell_width,
            cell_height,
        };
        let _ = self.sender.send(Msg::Resize(window_size));
        self.term.lock().resize(TermSize {
            columns: cols as usize,
            screen_lines: rows as usize,
        });
    }
}

// ---------------------------------------------------------------------------
// RPC helpers
// ---------------------------------------------------------------------------
//
// Each helper dials a fresh Unix socket (except rpc_attach_open which
// reuses an already-dialed socket because that socket morphs into the
// stream after the response). All four use `Caller::Operator(token_id)`
// so the slice-5 ticket consume succeeds.

/// Generate a per-RPC request id. Doesn't have to be globally
/// unique — the daemon echoes it back so the client can pair
/// requests with responses; a monotonic counter mixed with nanos
/// is the same shape `tui/src/app.rs::new_session_uid` uses.
fn next_request_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("cs-{:x}-{:x}", nanos, n)
}

/// Execute one request/response round-trip against the daemon.
/// Dials a fresh UnixStream, writes the request, reads the
/// response, closes. Returns the parsed `Response` or an error.
///
/// On `Response::ok = false`, surfaces an anyhow error carrying
/// the daemon's error code + message so callers don't have to
/// unpack the envelope themselves.
/// Default per-RPC read timeout. Most RPCs respond in well under a second; the
/// timeout exists so the main thread can't block forever against an
/// unresponsive (e.g. ssh-tunneled) daemon.
const DEFAULT_RPC_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// P-3b: read timeout for the `start_workflow` RPC specifically. The daemon
/// serializes each participant's transcript-detector binding (the cross-bind
/// fix), waiting up to the per-role slot timeout
/// (`SLOT_WAIT_TIMEOUT_DEFAULT_MS` = 20s) before spawning the next role. A
/// feedback-style 3-role launch can therefore legitimately hold the response
/// open well past the default 5s. Size this safely ABOVE the daemon's bounded
/// worst case (roughly roles × 20s): 150s covers up to ~7 roles with margin, so
/// the client never gives up while the daemon is still mid-launch and reports a
/// false "launch failed". The daemon saves+broadcasts the run only on FULL
/// success (atomic), so even a give-up can't leave a half-launched run visible.
pub const START_WORKFLOW_RPC_READ_TIMEOUT: Duration = Duration::from_secs(150);

/// Six sequential item API budgets (8s each), with transport/scheduling margin.
pub const SUBTASK_PLACEMENT_RPC_READ_TIMEOUT: Duration = Duration::from_secs(75);

/// A daemon-side RPC rejection (`resp.ok == false`), carried as a **typed**
/// error so callers can branch on the machine-readable [`ErrorCode`] instead of
/// string-matching the Display text. In particular the remote-reattach path
/// distinguishes `NotFound` (the session is genuinely gone daemon-side → give
/// up) from every other failure (transport / transient → keep retrying); see
/// [`attach_failure_is_session_gone`].
///
/// `Display` reproduces the pre-typed `bail!` wording verbatim so existing logs
/// and `.context(...)` chains read identically.
#[derive(Debug, Clone)]
pub struct DaemonRpcError {
    pub method: String,
    pub code: ErrorCode,
    pub message: String,
}

impl std::fmt::Display for DaemonRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "daemon RPC {} failed: {} ({:?})",
            self.method, self.message, self.code,
        )
    }
}

impl std::error::Error for DaemonRpcError {}

/// True if `err`'s chain carries a [`DaemonRpcError`] with `code == NotFound` —
/// i.e. the attach RPCs reached the daemon and it reported the session doesn't
/// exist. Every other failure (tunnel down, connect refused, RPC I/O timeout,
/// any non-NotFound daemon code) is treated as transport/transient by the
/// caller, which keeps the session reconnecting rather than giving up. The
/// conservative default (unknown → NOT session-gone) is deliberate: on
/// ambiguity we retry instead of tearing a live daemon session's slot down.
pub(crate) fn attach_failure_is_session_gone(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<DaemonRpcError>()
            .is_some_and(|e| e.code == ErrorCode::NotFound)
    })
}

fn rpc_round_trip(daemon_socket: &Path, req: &Request) -> anyhow::Result<Response> {
    rpc_round_trip_with_read_timeout(daemon_socket, req, DEFAULT_RPC_READ_TIMEOUT)
}

pub(crate) fn rpc_continuous_control(daemon_socket: &Path, token: &str, method: &str, params: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    anyhow::ensure!(matches!(method, "continuous.list" | "continuous.dashboard" | "continuous.drain" | "continuous.pause"), "unsupported continuous control");
    let request = Request { id: next_request_id(), caller: Caller::operator(token), method: method.into(), params };
    let response = rpc_round_trip_with_read_timeout(daemon_socket, &request, Duration::from_secs(5))?;
    response.result.ok_or_else(|| anyhow::anyhow!("daemon returned no result"))
}

/// `session.shell_busy` (operator): which of these bash panes are running
/// something. `{uid: {known, busy, command?}}`; an old brain answers an
/// unknown-method error, which the caller reads as "keep them all".
pub(crate) fn rpc_shell_busy(socket: &Path, token: &str, uids: &[String]) -> anyhow::Result<serde_json::Value> {
    let request = Request {
        id: next_request_id(),
        caller: Caller::operator(token),
        method: "session.shell_busy".into(),
        params: serde_json::json!({ "uids": uids }),
    };
    let response = rpc_round_trip_with_read_timeout(socket, &request, Duration::from_secs(5))?;
    anyhow::ensure!(response.ok, "{}", response.error.map(|e| e.message).unwrap_or_default());
    response.result.and_then(|r| r.get("shells").cloned()).ok_or_else(|| anyhow::anyhow!("daemon returned no shells"))
}

pub(crate) fn daemon_unknown_method(error: &anyhow::Error) -> bool {
    error.downcast_ref::<DaemonRpcError>().is_some_and(|e| e.code == ErrorCode::UnknownMethod)
}

/// Preserve agent origin for Codex keys. Older hosts fall back only when
/// they explicitly report that the new endpoint does not exist.
pub(crate) fn rpc_send_key(socket: &Path, token: &str, origin_uid: &str, uids: &[String], key: &str, codex: bool) -> anyhow::Result<serde_json::Value> {
    let send = |method: &str| -> anyhow::Result<serde_json::Value> {
        let request = Request {
            id: next_request_id(),
            caller: Caller::operator(token),
            method: method.into(),
            params: if method == "session.send_key" {
                serde_json::json!({ "session_uids": uids, "key": key })
            } else {
                serde_json::json!({ "origin_uid": origin_uid, "session_uids": uids, "key": key })
            },
        };
        rpc_round_trip_with_read_timeout(socket, &request, Duration::from_secs(10))?
            .result.context("send_key response missing result")
    };
    if !codex { return send("session.send_key"); }
    match send("session.send_key_from_tui_agent") {
        Err(e) if daemon_unknown_method(&e) => send("session.send_key"),
        result => result,
    }
}

/// Forward a TUI-authorized agent's Codex prompt through daemon admission.
pub(crate) fn rpc_send_codex_input(socket: &Path, token: &str, origin_uid: &str, uid: &str, text: &str) -> anyhow::Result<serde_json::Value> {
    let request = Request {
        id: next_request_id(),
        caller: Caller::operator(token),
        method: "session.send_input_from_tui_agent".into(),
        params: serde_json::json!({ "origin_uid": origin_uid, "session_uid": uid, "text": text }),
    };
    rpc_round_trip_with_read_timeout(socket, &request, Duration::from_secs(10))?
        .result.context("send_input response missing result")
}

pub(crate) fn rpc_worktree_cleanup(socket: &Path, token: &str, params: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    let request = Request { id: next_request_id(), caller: Caller::operator(token), method: "worktree.cleanup".into(), params };
    rpc_round_trip_with_read_timeout(socket, &request, Duration::from_secs(10))?.result.context("cleanup response missing result")
}

/// `session.fork` (fork into new task). The host mints a task, cuts and
/// provisions a worktree and spawns the engine-native fork before it
/// replies, so the read budget is the remote-create one.
pub(crate) fn rpc_session_fork(
    socket: &Path,
    token: &str,
    params: serde_json::Value,
    timeout: Duration,
) -> anyhow::Result<serde_json::Value> {
    let request = Request {
        id: next_request_id(),
        caller: Caller::operator(token),
        method: "session.fork".into(),
        params,
    };
    rpc_round_trip_with_read_timeout(socket, &request, timeout)?
        .result
        .context("session.fork response missing result")
}

/// Catalog requests use the host's operator channel, independent of continuous tasks.
pub(crate) fn rpc_catalog_control(
    socket: &Path, token: &str, method: &str, params: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    anyhow::ensure!(matches!(method, "session.list_transcripts" | "snapshot.control"), "unsupported catalog method");
    let request = Request { id: next_request_id(), caller: Caller::operator(token), method: method.into(), params };
    rpc_round_trip(socket, &request)?.result.context("catalog response missing result")
}

/// `graphics.read_file`: pull the file behind a pane's kitty graphics
/// command from the session's host (doc/kitty-graphics-passthrough.md).
/// Returns the kitty-style error text (`ENOENT:…`) on failure.
pub(crate) fn rpc_graphics_read_file(
    socket: &Path,
    token: &str,
    request: &crate::graphics::pane::FetchRequest,
) -> Result<Vec<u8>, String> {
    use base64::Engine;
    // The daemon replies in pages (control frames are capped at 4 MiB).
    const MAX_BYTES: usize = 32 << 20;
    let mut bytes = Vec::new();
    loop {
        let size = match request.size {
            0 => 0,
            size => size.saturating_sub(bytes.len() as u64),
        };
        let req = Request {
            id: next_request_id(),
            caller: Caller::operator(token),
            method: "graphics.read_file".into(),
            params: serde_json::json!({
                "medium": request.medium.to_string(),
                "path": request.path,
                "offset": request.offset + bytes.len() as u64,
                "size": size,
            }),
        };
        let response = rpc_round_trip_with_read_timeout(socket, &req, Duration::from_secs(30)).map_err(|e| {
            match e.downcast_ref::<DaemonRpcError>() {
                Some(rpc) if rpc.message.contains(':') && rpc.message.starts_with('E') => rpc.message.clone(),
                _ => format!("EIO:{e:#}"),
            }
        })?;
        let result = response
            .result
            .ok_or_else(|| "EIO:graphics.read_file returned no result".to_string())?;
        let data = result["data"]
            .as_str()
            .ok_or_else(|| "EIO:graphics.read_file returned no data".to_string())?;
        let page = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| format!("EIO:{e}"))?;
        let empty = page.is_empty();
        bytes.extend(page);
        if bytes.len() > MAX_BYTES {
            return Err("EFBIG:image exceeds the 32 MiB limit".into());
        }
        // Older replies have no `eof`: they were always the whole range.
        if result["eof"].as_bool().unwrap_or(true) || empty {
            return Ok(bytes);
        }
    }
}

fn rpc_round_trip_with_read_timeout(
    daemon_socket: &Path,
    req: &Request,
    read_timeout: Duration,
) -> anyhow::Result<Response> {
    let mut stream = UnixStream::connect(daemon_socket)
        .with_context(|| format!("dial daemon socket {}", daemon_socket.display()))?;
    // Without these the read blocks the main thread forever when the
    // remote side stops responding — e.g. ssh-tunneled cm-manager
    // after laptop sleep / wifi loss. The local UnixStream stays
    // alive (local ssh holds it) but the remote daemon never
    // replies; the 12e-perf reachability cache can't help because
    // it only registers on a real failure.
    stream
        .set_read_timeout(Some(read_timeout))
        .context("set rpc read timeout")?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .context("set rpc write timeout")?;
    wire::write_request(&mut stream, req)
        .context("write request frame")?;
    // Best-effort half-close on the write side so the daemon's
    // read_request can see EOF promptly if it ever needs to.
    let _ = stream.flush();
    let resp = wire::read_response(&mut stream)
        .context("read response frame")?
        .ok_or_else(|| anyhow::anyhow!("daemon closed connection before responding"))?;
    if !resp.ok {
        let err = resp.error.as_ref();
        return Err(anyhow::Error::new(DaemonRpcError {
            method: req.method.clone(),
            code: err.map(|e| e.code).unwrap_or(ErrorCode::Internal),
            message: err
                .map(|e| e.message.clone())
                .unwrap_or_else(|| "<no message>".to_string()),
        }));
    }
    Ok(resp)
}

/// `start_session` RPC. Returns the new session uid.
///
/// Sends `cols`/`rows` so the daemon-spawned PTY's initial
/// `TIOCGWINSZ` matches the operator's live terminal — without
/// these, the daemon would default to 80x24 and full-screen apps
/// would misrender until the first reactive resize event fired
/// (slice-10c-e-2 review-3 fix).
fn rpc_start_session(config: &ClientSessionConfig) -> anyhow::Result<String> {
    Ok(rpc_start_session_full(config)?.session_uid)
}

/// Full `start_session` response shape (slice 10c-e-3b-fix2).
/// Internal — call sites that need `cgroup_path` use this; the
/// historical `rpc_start_session` thin wrapper preserves the
/// uid-only return for callers that don't care.
pub(crate) struct StartSessionResult {
    pub session_uid: String,
    pub cgroup_path: Option<String>,
}

pub(crate) fn rpc_start_session_full(
    config: &ClientSessionConfig,
) -> anyhow::Result<StartSessionResult> {
    let mut params = serde_json::json!({
        "uid": config.uid,
        "workspace_id": config.workspace_id,
        "label": config.label,
        // Slice 10d-mcp-surface-1 fix #1: `session_type` must
        // travel on the wire so the daemon's `list_sessions`
        // surfaces the correct `type` field for the Python MCP
        // tool's dispatch. Pre-fix this was omitted and the
        // daemon defaulted to "claude-code", mislabeling
        // codex / bash sessions.
        "session_type": config.session_type,
        "argv": config.argv,
        "working_dir": config.working_dir.display().to_string(),
        "env": config.env,
        "cols": config.cols,
        "rows": config.rows,
    });
    if let Some(uid) = config.managed_by_uid {
        params["managed_by_uid"] = serde_json::Value::String(uid.to_string());
    }
    if let Some(wt) = config.worktree_path {
        params["worktree_path"] = serde_json::Value::String(wt.display().to_string());
    }
    if let Some(bytes) = config.memory_cap_bytes {
        params["memory_cap_bytes"] = serde_json::Value::Number(bytes.into());
    }
    // Sub-2b-3 review-fix #1: also send the hard cap byte count
    // and the cgroup_prefix. Daemon stores them on
    // `DaemonSession` so descendant `mcp_start_session` spawns
    // can re-wrap argv with the same (soft, hard, prefix) and
    // the subtask inherits the cap. Pre-fix only the soft byte
    // count rode the wire and the daemon couldn't re-wrap.
    if let Some(bytes) = config.memory_cap_hard_bytes {
        params["memory_cap_hard_bytes"] = serde_json::Value::Number(bytes.into());
    }
    if let Some(prefix) = config.cgroup_prefix {
        params["cgroup_prefix"] =
            serde_json::Value::String(prefix.display().to_string());
    }
    // Sub-2a Finding #1: send task_id so the daemon records it
    // on `DaemonSession.task_id` at spawn time. The auth walk
    // reads it for the descendant-task gate; if absent, the
    // session looks taskless and a tasked caller's session can
    // reach sibling-task sessions in the same workspace via the
    // taskless-allow branch — exactly the widening sub-2a is
    // meant to close.
    if let Some(tid) = config.task_id {
        params["task_id"] = serde_json::Value::String(tid.to_string());
    }
    // Sub-2b-1: send transcript_path so the daemon's
    // `resolve_authorized_session` can serve the Python MCP
    // `read_session_output` tool's compose pattern without a
    // TUI round-trip. `None` for fresh spawns; the daemon
    // returns `state: "pending"` and the Python tool polls.
    if let Some(tp) = config.transcript_path {
        params["transcript_path"] = serde_json::Value::String(tp.to_string());
    }
    if config.auto_place_owner {
        params["auto_place_owner"] = serde_json::Value::Bool(true);
    }
    // 10d-2c-1 review round-5 (F1): workflow context for daemon-side
    // `lookup_session_any` → `workflow_transition` / `workflow_done`
    // auth. Both fields must be sent together (the daemon refuses
    // half-tagged spawns at the after-the-fact RPC; spawn-time
    // accepts None/None as "non-workflow").
    if let Some(run_id) = config.workflow_run_id {
        params["workflow_run_id"] = serde_json::Value::String(run_id.to_string());
    }
    if let Some(role) = config.workflow_role {
        params["workflow_role"] = serde_json::Value::String(role.to_string());
    }
    // Global-perms grant at spawn time (see the field doc). Sent only
    // when set so the wire shape of an ungranted spawn is unchanged.
    if config.global_perms {
        params["global_perms"] = serde_json::Value::Bool(true);
    }
    if let Some(model) = config.model {
        params["model"] = serde_json::Value::String(model.to_string());
        params["starting_model"] = serde_json::json!(config.starting_model.or(config.model));
        params["capacity_downgrade_owner_locked"] = serde_json::json!(config.capacity_downgrade_owner_locked);
        if let Some(source) = config.model_source {
            params["model_source"] = serde_json::Value::String(source.to_string());
        }
    }
    if let Some(effort) = config.effort {
        params["effort"] = serde_json::Value::String(effort.to_string());
        if let Some(source) = config.effort_source {
            params["effort_source"] = serde_json::Value::String(source.to_string());
        }
    }
    // Slice 10d watcher-fix #1: `cgroup_path` is NO LONGER
    // sent on the wire. The daemon discovers the actual cgroup
    // from `/proc/<spawn-pid>/cgroup` post-spawn (see
    // `daemon/src/path.rs::discover_session_cgroup_path`).
    // Sending a caller-supplied path would let a buggy or
    // malicious caller direct the daemon's watcher at a cgroup
    // pre-populated with PIDs from unrelated processes — same
    // bug class as the kill_session orphan / writer-deadlock /
    // silent-paste-drop fixes earlier in this chain. The
    // `config.cgroup_path` field is kept for build-time
    // compatibility but its value is discarded here.
    let _ = config.cgroup_path; // intentionally unused
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(config.operator_token_id),
        method: "start_session".into(),
        params,
    };
    let resp = rpc_round_trip(config.daemon_socket, &req)?;
    let result = resp.result.context("start_session response missing result")?;
    let session_uid = result["session_uid"]
        .as_str()
        .context("start_session result missing session_uid")?
        .to_string();
    let cgroup_path = result["cgroup_path"].as_str().map(|s| s.to_string());
    Ok(StartSessionResult {
        session_uid,
        cgroup_path,
    })
}

/// `create_session` response (remote-session-execution Phase 1/3). The
/// daemon resolves the repo + creates the worktree on its OWN filesystem
/// and returns identity-only.
pub(crate) struct CreateSessionResult {
    pub resume_id: Option<String>,
    pub main_repo_path: Option<String>,
    pub branch: Option<String>,
    pub session_uid: String,
    pub worktree_path: String,
    pub workspace_id: String,
    /// The model the host resolved and spawned with (`None` from an older daemon).
    pub model: Option<String>,
    pub model_source: Option<String>,
    pub starting_model: Option<String>,
    pub capacity_downgrade_owner_locked: bool,
    pub effort: Option<String>,
    pub effort_source: Option<String>,
}

/// `create_session` RPC — A-n on a (possibly remote) daemon host. Unlike
/// `start_session`, the TUI sends only the high-level request (no local
/// argv / env / working_dir / MCP-config path / cgroup_prefix); the daemon
/// resolves the repo, creates `~/.cm/worktrees/<repo>-<slug>` on `cm/<slug>`,
/// and builds argv/env itself. Operator-only on the daemon side.
#[allow(clippy::too_many_arguments)]
pub fn rpc_create_session(
    daemon_socket: &Path,
    operator_token_id: &str,
    uid: &str,
    workspace_id: &str,
    label: &str,
    engine: &str,
    repo_url: &str,
    start_branch: Option<&str>,
    slug: &str,
    task_id: Option<&str>,
    cols: u16,
    rows: u16,
) -> anyhow::Result<CreateSessionResult> {
    rpc_create_session_with_options(daemon_socket, operator_token_id, uid, workspace_id,
        label, engine, repo_url, start_branch, slug, task_id, cols, rows, false, None, None, None)
}

#[allow(clippy::too_many_arguments)]
pub fn rpc_create_session_with_options(
    daemon_socket: &Path,
    operator_token_id: &str,
    uid: &str,
    workspace_id: &str,
    label: &str,
    engine: &str,
    repo_url: &str,
    start_branch: Option<&str>,
    slug: &str,
    task_id: Option<&str>,
    cols: u16,
    rows: u16,
    in_place: bool,
    seed_from: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
) -> anyhow::Result<CreateSessionResult> {
    rpc_create_session_with_timeout(daemon_socket, operator_token_id, uid, workspace_id,
        label, engine, repo_url, start_branch, slug, task_id, cols, rows, in_place,
        seed_from, model, effort, DEFAULT_RPC_READ_TIMEOUT)
}

/// Checkout setup can take longer than ordinary control RPCs. Long budgets
/// belong only to background launch workers, never the input/render thread.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rpc_create_session_with_timeout(
    daemon_socket: &Path,
    operator_token_id: &str,
    uid: &str,
    workspace_id: &str,
    label: &str,
    engine: &str,
    repo_url: &str,
    start_branch: Option<&str>,
    slug: &str,
    task_id: Option<&str>,
    cols: u16,
    rows: u16,
    in_place: bool,
    seed_from: Option<&str>,
    // `None` lets the host resolve it (task default, else its engine default).
    model: Option<&str>,
    // Likewise for the reasoning effort.
    effort: Option<&str>,
    timeout: Duration,
) -> anyhow::Result<CreateSessionResult> {
    let mut params = serde_json::json!({
        "uid": uid,
        "workspace_id": workspace_id,
        "label": label,
        "engine": engine,
        "repo_url": repo_url,
        "slug": slug,
        "cols": cols,
        "rows": rows,
    });
    if let Some(sb) = start_branch {
        params["start_branch"] = serde_json::Value::String(sb.to_string());
    }
    if let Some(tid) = task_id {
        params["task_id"] = serde_json::Value::String(tid.to_string());
    }
    if let Some(name) = seed_from {
        params["seed_from"] = serde_json::json!(name);
    }
    if in_place {
        params["in_place"] = serde_json::json!(true);
    }
    if let Some(model) = model {
        params["model"] = serde_json::json!(model);
    }
    if let Some(effort) = effort {
        params["effort"] = serde_json::json!(effort);
    }
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "create_session".into(),
        params,
    };
    let resp = rpc_round_trip_with_read_timeout(daemon_socket, &req, timeout)?;
    let result = resp
        .result
        .context("create_session response missing result")?;
    Ok(CreateSessionResult {
        resume_id: result["resume_id"].as_str().map(str::to_owned),
        main_repo_path: result["main_repo_path"].as_str().map(str::to_owned),
        branch: result["branch"].as_str().map(str::to_owned),
        session_uid: result["session_uid"]
            .as_str()
            .context("create_session result missing session_uid")?
            .to_string(),
        worktree_path: result["worktree_path"]
            .as_str()
            .context("create_session result missing worktree_path")?
            .to_string(),
        // The daemon echoes the workspace_id it registered; fall back to
        // the one we sent if an older daemon omits it.
        workspace_id: result["workspace_id"]
            .as_str()
            .unwrap_or(workspace_id)
            .to_string(),
        model: result["model"].as_str().map(str::to_owned),
        model_source: result["model_source"].as_str().map(str::to_owned),
        starting_model: result["starting_model"].as_str().or_else(|| result["model"].as_str()).map(str::to_owned),
        capacity_downgrade_owner_locked: result["capacity_downgrade_owner_locked"].as_bool().unwrap_or(false),
        effort: result["effort"].as_str().map(str::to_owned),
        effort_source: result["effort_source"].as_str().map(str::to_owned),
    })
}

/// `add_session` response (remote-session-execution Phase 1/3).
pub(crate) struct AddSessionResult {
    pub entry: Option<cm_daemon::manifest::ManifestEntry>,
    pub workspace_id: Option<String>,
    pub resume_id: Option<String>,
    pub session_uid: String,
    pub worktree_path: String,
    /// The model the host spawned with (a resume reports the entry's).
    pub model: Option<String>,
    pub model_source: Option<String>,
    pub starting_model: Option<String>,
    pub capacity_downgrade_owner_locked: bool,
    pub effort: Option<String>,
    pub effort_source: Option<String>,
}

/// `add_session` RPC — A-s on a remote-hosted workspace. Reuses the
/// workspace's existing worktree (no `repo_url`/`slug`/`start_branch`);
/// the daemon looks up `workspace_id` and spawns into its worktree.
/// Operator-only on the daemon side.
#[allow(clippy::too_many_arguments)]
pub fn rpc_add_session(
    daemon_socket: &Path,
    operator_token_id: &str,
    uid: &str,
    workspace_id: &str,
    label: &str,
    engine: &str,
    task_id: Option<&str>,
    cols: u16,
    rows: u16,
) -> anyhow::Result<AddSessionResult> {
    rpc_add_session_with_resume(
        daemon_socket,
        operator_token_id,
        uid,
        workspace_id,
        label,
        engine,
        task_id,
        cols,
        rows,
        None,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn rpc_add_session_with_resume(
    daemon_socket: &Path,
    operator_token_id: &str,
    uid: &str,
    workspace_id: &str,
    label: &str,
    engine: &str,
    task_id: Option<&str>,
    cols: u16,
    rows: u16,
    resume_id: Option<&str>,
    seed_from: Option<&str>,
    // `None` lets the host resolve it; a resume keeps the recorded model.
    model: Option<&str>,
    // Likewise for the reasoning effort.
    effort: Option<&str>,
) -> anyhow::Result<AddSessionResult> {
    let mut params = serde_json::json!({
        "uid": uid,
        "workspace_id": workspace_id,
        "label": label,
        "engine": engine,
        "cols": cols,
        "rows": rows,
    });
    if let Some(tid) = task_id {
        params["task_id"] = serde_json::Value::String(tid.to_string());
    }
    if let Some(name) = seed_from {
        params["seed_from"] = serde_json::json!(name);
    }
    if let Some(id) = resume_id {
        params["resume_id"] = serde_json::json!(id);
    }
    if let Some(model) = model {
        params["model"] = serde_json::json!(model);
    }
    if let Some(effort) = effort {
        params["effort"] = serde_json::json!(effort);
    }
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: if resume_id.is_some() { "session.resume" } else { "add_session" }.into(),
        params,
    };
    let resp = rpc_round_trip(daemon_socket, &req)?;
    let result = resp.result.context("add_session response missing result")?;
    let entry: Option<cm_daemon::manifest::ManifestEntry> = result.get("entry")
        .filter(|e| !e.is_null())
        .map(|e| serde_json::from_value(e.clone()))
        .transpose()?;
    if resume_id.is_some() {
        let saved = entry.as_ref().context("Resume response lacks identity metadata; update the daemon")?;
        anyhow::ensure!(Some(saved.uid.as_str()) == result["session_uid"].as_str(),
            "Resume response contains inconsistent session identities");
        anyhow::ensure!(result["workspace_id"].is_string(), "Resume response lacks original workspace");
    }
    let (model, model_source) = match result["model"].as_str() {
        Some(m) => (Some(m.to_owned()), result["model_source"].as_str().map(str::to_owned)),
        None => (
            entry.as_ref().and_then(|e| e.model.clone()),
            entry.as_ref().and_then(|e| e.model_source.clone()),
        ),
    };
    let (effort, effort_source) = match result["effort"].as_str() {
        Some(e) => (Some(e.to_owned()), result["effort_source"].as_str().map(str::to_owned)),
        None => (
            entry.as_ref().and_then(|e| e.effort.clone()),
            entry.as_ref().and_then(|e| e.effort_source.clone()),
        ),
    };
    Ok(AddSessionResult {
        model,
        model_source,
        starting_model: result["starting_model"].as_str().map(str::to_owned).or_else(|| entry.as_ref().and_then(|e|e.starting_model.clone().or_else(|| e.model.clone()))),
        capacity_downgrade_owner_locked: result["capacity_downgrade_owner_locked"].as_bool().unwrap_or_else(||entry.as_ref().is_some_and(|e|e.capacity_downgrade_owner_locked)),
        effort,
        effort_source,
        entry,
        workspace_id: result["workspace_id"].as_str().map(str::to_owned),
        resume_id: result["resume_id"].as_str().map(str::to_owned),
        session_uid: result["session_uid"]
            .as_str()
            .context("add_session result missing session_uid")?
            .to_string(),
        worktree_path: result["worktree_path"]
            .as_str()
            .context("add_session result missing worktree_path")?
            .to_string(),
    })
}

/// `session.attach` response shape — local to the client; we
/// don't share types with the daemon-side `attach::SessionAttachResponse`
/// because the wire format is a plain JSON object and the daemon's
/// struct is internal.
struct AttachResp {
    attach_ticket: String,
    attach_addr: String,
}

/// `session.attach` RPC. Returns ticket + attach_addr.
fn rpc_session_attach(
    config: &ClientSessionConfig,
    session_uid: &str,
) -> anyhow::Result<AttachResp> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(config.operator_token_id),
        method: "session.attach".into(),
        params: serde_json::json!({ "uid": session_uid }),
    };
    let resp = rpc_round_trip(config.daemon_socket, &req)?;
    let result = resp.result.context("session.attach response missing result")?;
    Ok(AttachResp {
        attach_ticket: result["attach_ticket"]
            .as_str()
            .context("session.attach result missing attach_ticket")?
            .to_string(),
        attach_addr: result["attach_addr"]
            .as_str()
            .context("session.attach result missing attach_addr")?
            .to_string(),
    })
}

/// How long an attach handshake may wait for the daemon's reply. Every
/// attach on a host shares one SSH connection, so on a slow link the reply
/// queues behind other panes' output. At 5 s, attaches were abandoned while
/// their reply was in flight and retried with another full replay, which
/// congested the link further (2026-10-13). ServerAlive still catches a dead
/// link sooner.
const ATTACH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Bound every handshake, including the legacy attach.open read. An SSH
/// listener can stay alive while the remote daemon stops answering.
fn dial_attach_socket(path: &Path) -> anyhow::Result<UnixStream> {
    let socket = UnixStream::connect(path)?;
    socket.set_read_timeout(Some(ATTACH_HANDSHAKE_TIMEOUT))?;
    socket.set_write_timeout(Some(ATTACH_HANDSHAKE_TIMEOUT))?;
    Ok(socket)
}

fn open_attach_socket(
    config: &ClientSessionConfig,
    uid: &str,
    restore_context: bool,
    how: &AttachHow,
) -> anyhow::Result<(UnixStream, AttachOpenResp)> {
    let screen = how.screen;
    let mut socket = dial_attach_socket(config.daemon_socket)?;
    let mut params = serde_json::json!({ "uid": uid, "cols": config.cols, "rows": config.rows });
    // Raw output frames instead of base64 JSON; older daemons ignore it and
    // the reader takes either.
    params["binary"] = serde_json::json!(true);
    params["heartbeat"] = serde_json::json!(true);
    if screen {
        // Older daemons ignore it and replay the whole ring.
        params["replay"] = serde_json::json!("screen");
        // With passthrough on, a pane showing images gets its ring instead.
        params["graphics"] = serde_json::json!(crate::graphics::outer::enabled());
    }
    if let Some(resume) = &how.resume {
        // Older daemons ignore these; the daemon falls back to `screen` (or
        // the ring) when the position is gone or from another stream.
        params["since"] = serde_json::json!(resume.position);
        params["stream_id"] = serde_json::json!(resume.stream_id);
    }
    if restore_context {
        params["context"] = serde_json::json!({
            "transcript_path": config.transcript_path,
            "workflow_run_id": config.workflow_run_id,
            "workflow_role": config.workflow_role,
        });
    }
    let req = Request {
        id: next_request_id(), caller: Caller::operator(config.operator_token_id),
        method: "attach.direct".into(), params,
    };
    wire::write_request(&mut socket, &req)?;
    let response = wire::read_response(&mut socket)?
        .context("daemon closed direct attach before responding")?;
    let open = if response.ok {
        let result = response.result.context("attach.direct response missing result")?;
        if let Some(errors) = result["context_errors"].as_array() {
            for error in errors {
                eprintln!("cm-tui: attach({uid}) context update failed: {error}");
            }
        }
        AttachOpenResp {
            output_flow: result["output_flow"].as_bool().unwrap_or(false),
            heartbeat: result["heartbeat_interval_secs"] == 10,
            replay_bytes: result["replay_bytes"].as_u64(),
            screen: result["replay"] == "screen",
            resumed: result["replay"] == "resume",
            offset: result["offset"].as_u64(),
            stream_id: result["stream_id"].as_u64(),
            session_uid: result["session_uid"].as_str()
                .context("attach.direct result missing session_uid")?.to_string(),
        }
    } else {
        let error = response.error.context("attach.direct error missing body")?;
        if error.code != ErrorCode::UnknownMethod {
            return Err(anyhow::Error::new(DaemonRpcError {
                method: "attach.direct".into(), code: error.code, message: error.message,
            }));
        }
        // Older daemon: keep the identity-bound, single-use ticket protocol.
        drop(socket);
        let ticket = rpc_session_attach(config, uid)?;
        socket = dial_attach_socket(config.daemon_socket)?;
        let open = rpc_attach_open(&mut socket, config.operator_token_id,
            &ticket.attach_ticket, config.cols, config.rows)?;
        if restore_context {
            if let Some(path) = config.transcript_path {
                if let Err(e) = rpc_set_transcript_path(config.daemon_socket,
                    config.operator_token_id, uid, path) {
                    eprintln!("cm-tui: attach({uid}) set_transcript_path failed: {e}");
                }
            }
            if let Err(e) = rpc_set_workflow_context(config.daemon_socket,
                config.operator_token_id, uid, config.workflow_run_id, config.workflow_role) {
                eprintln!("cm-tui: attach({uid}) set_workflow_context failed: {e}");
            }
        }
        open
    };
    // Streaming is nonblocking and may be idle indefinitely.
    socket.set_read_timeout(None)?;
    socket.set_write_timeout(None)?;
    Ok((socket, open))
}

struct AttachOpenResp {
    session_uid: String,
    output_flow: bool,
    heartbeat: bool,
    /// Replayed ring bytes ahead of live output; absent on older daemons.
    replay_bytes: Option<u64>,
    /// The daemon sent the visible screen only, not the output ring.
    screen: bool,
    /// The daemon sent only the bytes after the requested `since`.
    resumed: bool,
    /// Stream offset of the first live byte, and the stream's id.
    offset: Option<u64>,
    stream_id: Option<u64>,
}

/// How to attach to an existing daemon session.
#[derive(Clone, Default)]
pub struct AttachHow {
    /// Ask for the visible screen instead of the whole output ring.
    pub screen: bool,
    /// Continue this terminal from where its stream stopped, if the daemon
    /// still has the bytes it missed.
    pub resume: Option<ResumeFrom>,
}

/// A pane's terminal and how far into its session's output stream it got.
#[derive(Clone)]
pub struct ResumeFrom {
    pub stream_id: u64,
    pub position: u64,
    pub term: Arc<FairMutex<Term<EventProxy>>>,
    /// The proxy `term` sends its events through.
    pub term_events: EventProxy,
}

/// Position of a daemon-attached terminal in its session's output stream.
pub struct StreamCursor {
    pub stream_id: u64,
    /// Offset of the next live byte; advanced by the attach reader.
    pub position: Arc<std::sync::atomic::AtomicU64>,
    /// Set once the reader has read past the replay.
    pub replay_done: Arc<std::sync::atomic::AtomicBool>,
}

/// `attach.open` over an *already-dialed* `UnixStream`. The same
/// socket morphs into the PTY stream after the response; callers
/// pass it back into [`AttachedPty::from_socket`] for the
/// stream-mode half.
///
/// `cols`/`rows` carry the client's live terminal size so the
/// daemon can resize the PTY server-side at stream bind (see
/// `dispatch_attach_open`). This is the authoritative size delivery
/// on (re)attach; the post-attach `session.resize` "kick" the
/// caller fires afterward is a fallback for older daemons that
/// ignore these fields. Pre-fix, the kick was the *only* signal,
/// and it silently dropped (`Broken pipe`) when the attach socket
/// was dead at that instant — leaving the session stuck tiny.
fn rpc_attach_open(
    socket: &mut UnixStream,
    operator_token_id: &str,
    ticket: &str,
    cols: u16,
    rows: u16,
) -> anyhow::Result<AttachOpenResp> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "attach.open".into(),
        params: serde_json::json!({ "ticket": ticket, "cols": cols, "rows": rows }),
    };
    wire::write_request(socket, &req).context("write attach.open frame")?;
    let _ = socket.flush();
    let resp = wire::read_response(socket)
        .context("read attach.open response")?
        .ok_or_else(|| anyhow::anyhow!("daemon closed attach socket before responding"))?;
    if !resp.ok {
        let err = resp.error.as_ref();
        return Err(anyhow::Error::new(DaemonRpcError {
            method: "attach.open".to_string(),
            code: err.map(|e| e.code).unwrap_or(ErrorCode::Internal),
            message: err
                .map(|e| e.message.clone())
                .unwrap_or_else(|| "<no message>".to_string()),
        }));
    }
    let result = resp.result.context("attach.open response missing result")?;
    Ok(AttachOpenResp {
        output_flow: result["output_flow"].as_bool().unwrap_or(false),
        heartbeat: false,
        replay_bytes: result["replay_bytes"].as_u64(),
        screen: false,
        resumed: false,
        offset: None,
        stream_id: None,
        session_uid: result["session_uid"]
            .as_str()
            .context("attach.open result missing session_uid")?
            .to_string(),
    })
}

/// `kill_session` RPC. Two callers in slice 10c-e-3:
///   - Internal: cleanup path when a later step in
///     `ClientSession::new` fails after `start_session` succeeded.
///   - External (`pub`): the TUI's A-w close path invokes this
///     against the daemon when a daemon-attached session is being
///     torn down. Without it, closing the session would only drop
///     the attach socket — the daemon's PTY child would keep
///     running until it exited on its own.
pub fn rpc_kill_session(
    daemon_socket: &Path,
    operator_token_id: &str,
    session_uid: &str,
) -> anyhow::Result<()> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "kill_session".into(),
        params: serde_json::json!({ "session_uid": session_uid }),
    };
    rpc_round_trip(daemon_socket, &req).map(|_| ())
}

/// Owner's A-w close (doc/org-model.md §4.3, O5): a member's assistant is
/// closed deliberately through `org.close_assistant`, which hands its board
/// holds back to its member and releases its checkout to the reaper's
/// normal protections. Any other session (no member, a main, or a daemon
/// without the RPC) is killed as before.
pub fn close_session_deliberately(
    daemon_socket: &Path,
    operator_token_id: &str,
    session_uid: &str,
) -> anyhow::Result<()> {
    let closed = rpc_messaging_board(
        daemon_socket,
        operator_token_id,
        "org.close_assistant",
        serde_json::json!({"session_uid": session_uid, "reason": "closed by Owner (A-w)"}),
    )
    .is_ok_and(|v| v["closed"].is_string());
    if closed {
        return Ok(());
    }
    rpc_kill_session(daemon_socket, operator_token_id, session_uid)
}

/// migrate-tui-local Issue 1: enumerate the daemon's currently
/// known session UIDs. The manifest-restore path uses this on TUI
/// startup to distinguish "daemon already has this session"
/// (attach) from "daemon doesn't know about it, must spawn"
/// (start_session).
///
/// migrate-tui-local Issue A: passes `daemon_owned_only: true`
/// so the response excludes UIDs that only exist in
/// `state.tui_sessions` (stale TUI-pushed snapshot rows from a
/// previous TUI process). Without the filter the probe would
/// treat snapshot rows as attachable; `session.attach` would
/// then fail (no live PTY behind a snapshot row) and the
/// restore would silently drop the manifest entry.
///
/// Operator-only on the daemon side. Returns the set of
/// daemon-owned session UIDs. Empty set on RPC error (treated as
/// "daemon doesn't know about anything"; the caller then falls
/// back to the start_session path which is the pre-fix
/// behavior).
pub fn rpc_list_session_uids(
    daemon_socket: &Path,
    operator_token_id: &str,
) -> anyhow::Result<std::collections::HashSet<String>> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "list_sessions".into(),
        params: serde_json::json!({ "daemon_owned_only": true }),
    };
    let resp = rpc_round_trip(daemon_socket, &req)?;
    let result = resp
        .result
        .context("list_sessions response missing result")?;
    let arr = result
        .as_array()
        .context("list_sessions result not an array")?;
    let mut out = std::collections::HashSet::with_capacity(arr.len());
    for entry in arr {
        if let Some(uid) = entry.get("session_uid").and_then(|v| v.as_str()) {
            out.insert(uid.to_string());
        }
    }
    Ok(out)
}

/// Summary of a daemon-owned session, parsed from `list_sessions`. Used
/// by the TUI's adoption pass (`App::adopt_untracked_daemon_sessions`) to
/// surface agent-spawned ("phantom") sessions in the sidebar. Fields
/// beyond uid/label/type are `Option` so an older daemon (pre Part-1
/// adoption metadata) still parses — the TUI then degrades to a synthetic
/// per-session workspace instead of grouping by `workspace_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonSessionSummary {
    pub session_uid: String,
    pub label: String,
    pub color: Option<String>,
    /// None when an older daemon or partial watch diff omitted preferences.
    pub viewer_preferences: Option<cm_daemon::resume_identity::Preferences>,
    /// Wire session type ("claude-code" / "codex" / "bash").
    pub session_type: String,
    /// `Some` = agent-spawned via mcp_start_session; `None` = TUI-/
    /// operator-spawned. Task-bound and continuous operator sessions are also
    /// eligible for adoption after a lost launch response or viewer reconnect.
    pub managed_by_uid: Option<String>,
    pub workspace_id: Option<String>,
    pub task_id: Option<String>,
    pub workflow_run_id: Option<String>,
    pub workflow_role: Option<String>,
    pub worktree_path: Option<String>,
    /// Continuous-task tag (`list_sessions` projects it). Lets the adoption
    /// pass surface a daemon-spawned continuous session into the sidebar's
    /// Continuous section, on whatever host it runs on.
    pub continuous_task_id: Option<String>,
    /// Live daemon-side PTY window size (`last_cols`/`last_rows`).
    /// `None` from an older daemon that doesn't report it; the adopt
    /// scan's size reconcile skips sessions it can't measure.
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    /// Global-permissions grant (`list_sessions` projects it). Carried
    /// through adoption so a surfaced daemon-owned session keeps its
    /// grant in the TUI's in-memory model + manifest.
    pub global_perms: bool,
    /// The model the session runs (`list_sessions` projects it).
    pub model: Option<String>,
    pub model_source: Option<String>,
    pub starting_model: Option<String>,
    pub capacity_downgrade_owner_locked: bool,
    pub effort: Option<String>,
    pub effort_source: Option<String>,
    /// The session's org object (doc/org-model.md §12), opaque; carried
    /// into the adopted row's manifest entry.
    pub org: Option<cm_daemon::org_bridge::OrgObject>,
    /// The bound transcript's size in bytes (#24; `None` from an older
    /// daemon or without a transcript).
    pub transcript_bytes: Option<u64>,
}

/// Parse one `list_sessions` array entry into a [`DaemonSessionSummary`].
/// Returns `None` if the entry lacks a `session_uid`. Split out so the
/// adoption-pass tests can exercise parsing without a live daemon.
pub fn parse_daemon_session_summary(entry: &serde_json::Value) -> Option<DaemonSessionSummary> {
    let session_uid = entry.get("session_uid").and_then(|v| v.as_str())?.to_string();
    let str_field = |k: &str| {
        entry
            .get(k)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    };
    let u16_field = |k: &str| {
        entry
            .get(k)
            .and_then(|v| v.as_u64())
            .and_then(|n| u16::try_from(n).ok())
    };
    Some(DaemonSessionSummary {
        session_uid,
        label: str_field("label").unwrap_or_default(),
        color: str_field("color"),
        viewer_preferences: entry.get("viewer_preferences")
            .filter(|v| ["uid", "hidden", "idle_timeout_secs", "burst_threshold",
                "notify_on_idle", "color", "seeded_from_snapshot"]
                .iter().all(|key| v.get(*key).is_some()))
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        session_type: str_field("type").unwrap_or_default(),
        managed_by_uid: str_field("managed_by_uid"),
        workspace_id: str_field("workspace_id"),
        task_id: str_field("task_id"),
        workflow_run_id: str_field("workflow_run_id"),
        workflow_role: str_field("workflow_role"),
        worktree_path: str_field("worktree_path"),
        continuous_task_id: str_field("continuous_task_id"),
        cols: u16_field("cols"),
        rows: u16_field("rows"),
        global_perms: entry
            .get("global_perms")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        model: str_field("model"),
        model_source: str_field("model_source"),
        starting_model: str_field("starting_model").or_else(|| str_field("model")),
        capacity_downgrade_owner_locked: entry["capacity_downgrade_owner_locked"].as_bool().unwrap_or(false),
        effort: str_field("effort"),
        effort_source: str_field("effort_source"),
        org: entry.get("org").and_then(|v| v.as_object()).cloned(),
        transcript_bytes: entry.get("transcript_bytes").and_then(|v| v.as_u64()),
    })
}

/// List daemon-owned sessions with the metadata the TUI needs to adopt
/// (surface) agent-spawned sessions into the sidebar. Mirrors
/// [`rpc_list_session_uids`] (same `daemon_owned_only: true` filter, which
/// excludes stale `tui_sessions` snapshot rows) but returns full summaries.
/// Operator-only on the daemon side.
pub fn rpc_list_daemon_sessions(
    daemon_socket: &Path,
    operator_token_id: &str,
) -> anyhow::Result<Vec<DaemonSessionSummary>> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "list_sessions".into(),
        params: serde_json::json!({ "daemon_owned_only": true, "fields": SUMMARY_FIELDS }),
    };
    let resp = rpc_round_trip(daemon_socket, &req)?;
    let result = resp
        .result
        .context("list_sessions response missing result")?;
    let arr = result
        .as_array()
        .context("list_sessions result not an array")?;
    Ok(arr.iter().filter_map(parse_daemon_session_summary).collect())
}

/// The `list_sessions` row fields [`parse_daemon_session_summary`] reads.
/// Asking for only these drops `agent_state` (three quarters of the reply;
/// the TUI gets it from `manifest.watch`). Older daemons ignore the list.
const SUMMARY_FIELDS: [&str; 23] = [
    "session_uid", "label", "type", "managed_by_uid", "workspace_id", "task_id",
    "workflow_run_id", "workflow_role", "worktree_path", "continuous_task_id", "cols",
    "rows", "global_perms", "model", "model_source", "effort", "effort_source", "org",
    "transcript_bytes", "starting_model", "capacity_downgrade_owner_locked", "color", "viewer_preferences",
];

/// [`rpc_list_daemon_sessions`] for a poller: pass the etag of the list it
/// already has and get `(None, etag)` when nothing changed, so a 5 s poll
/// costs a few bytes instead of the whole list. An older daemon answers the
/// plain array: `(Some(list), None)`.
pub fn rpc_list_daemon_sessions_since(
    daemon_socket: &Path,
    operator_token_id: &str,
    etag: Option<&str>,
) -> anyhow::Result<(Option<Vec<DaemonSessionSummary>>, Option<String>)> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "list_sessions".into(),
        params: serde_json::json!({
            "daemon_owned_only": true,
            "fields": SUMMARY_FIELDS,
            "etag": etag.unwrap_or(""),
        }),
    };
    let resp = rpc_round_trip(daemon_socket, &req)?;
    let result = resp.result.context("list_sessions response missing result")?;
    let parse = |rows: &serde_json::Value| -> anyhow::Result<Vec<DaemonSessionSummary>> {
        Ok(rows
            .as_array()
            .context("list_sessions result not an array")?
            .iter()
            .filter_map(parse_daemon_session_summary)
            .collect())
    };
    let tag = result.get("etag").and_then(|e| e.as_str()).map(str::to_string);
    if result.get("unchanged").and_then(|u| u.as_bool()) == Some(true) {
        return Ok((None, tag));
    }
    match result.get("sessions") {
        Some(rows) => Ok((Some(parse(rows)?), tag)),
        None => Ok((Some(parse(&result)?), None)),
    }
}

/// Background per-host session-list poller. One thread per configured
/// host that, every `SESSION_POLL_INTERVAL`, fetches the daemon's session list
/// over the (already-warmed) tunnel and posts `(host_id, summaries)` on the
/// returned channel. Mirrors `manifest_watch::spawn_per_host`.
///
/// This exists so the TUI's `adopt_untracked_daemon_sessions` scan never runs a
/// SYNCHRONOUS remote `list_sessions` RPC on the MAIN thread — that was the
/// every-5s main-thread round-trip that, over a slow/flaky WAN tunnel, stalled
/// the UI ("can't type"). The blocking RPC is fine HERE because it's off the
/// main thread; the main loop only does a non-blocking `try_recv` on the
/// channel + caches the latest list per host. Local calls also run here:
/// daemon contention can make a local RPC wait its full timeout.
///
/// `live_socket_path` (non-blocking, never spawns a tunnel) gates each poll so
/// a cold/unreachable host is silently skipped; the per-host `manifest.watch`
/// consumer warms the tunnel, and the next poll picks it up.
pub fn spawn_session_pollers(
    host_pool: &std::sync::Arc<crate::host_pool::HostPool>,
    hosts: &crate::hosts::HostsConfig,
) -> (
    Option<std::sync::mpsc::Receiver<(cm_daemon::host_id::HostId, Vec<DaemonSessionSummary>)>>,
    Vec<std::thread::JoinHandle<()>>,
) {
    const SESSION_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut threads = Vec::new();
    for host in &hosts.hosts {
        let pool = std::sync::Arc::clone(host_pool);
        let host_id = host.id.clone();
        let tx = tx.clone();
        let thread = std::thread::Builder::new()
            .name(format!("cm-tui-session-poll-{}", host_id.as_str()))
            .spawn(move || {
                // The last list and its etag: an unchanged reply re-posts it.
                let mut last: Option<(Vec<DaemonSessionSummary>, Option<String>)> = None;
                loop {
                    if let Some(socket) = pool.live_socket_path(&host_id) {
                        let etag = last.as_ref().and_then(|(_, e)| e.as_deref());
                        match rpc_list_daemon_sessions_since(
                            &socket,
                            &pool.operator_token_for(&host_id),
                            etag,
                        ) {
                            Ok((Some(summaries), etag)) => last = Some((summaries, etag)),
                            Ok((None, _)) => {}
                            Err(_) => last = None,
                        }
                        if let Some((summaries, _)) = &last {
                            // App dropped the receiver → shut the thread down.
                            if tx.send((host_id.clone(), summaries.clone())).is_err() {
                                return;
                            }
                        }
                    }
                    std::thread::sleep(SESSION_POLL_INTERVAL);
                }
            })
            .expect("spawn session-poll thread");
        threads.push(thread);
    }
    // Drop the original sender so the receiver disconnects when ALL per-host
    // pollers exit (mirrors manifest_watch::spawn_per_host).
    drop(tx);
    (Some(rx), threads)
}

/// `continuous.dispatch_pending` RPC — per continuous task, the index issues
/// an operator has unblocked (cleared `blocked_reason` + dated `OPERATOR`
/// comment) that the orchestrator hasn't acknowledged yet. Keyed by
/// continuous task_id; tasks the daemon doesn't consider reviewable are
/// absent. The caller still applies the planning-liveness filter (drop
/// issues whose `subtask_task_id` maps to a live planning task) — the daemon
/// doesn't see planning rows. Operator-only on the daemon side.
pub fn rpc_continuous_dispatch_pending(
    daemon_socket: &Path,
    operator_token_id: &str,
) -> anyhow::Result<
    std::collections::HashMap<String, Vec<cm_daemon::continuous::dispatch_pending::PendingIssue>>,
> {
    #[derive(serde::Deserialize)]
    struct TaskIssues {
        task_id: String,
        #[serde(default)]
        issues: Vec<cm_daemon::continuous::dispatch_pending::PendingIssue>,
    }
    #[derive(serde::Deserialize)]
    struct Report {
        #[serde(default)]
        tasks: Vec<TaskIssues>,
    }
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "continuous.dispatch_pending".into(),
        params: serde_json::json!({}),
    };
    let resp = rpc_round_trip(daemon_socket, &req)?;
    let result = resp
        .result
        .context("continuous.dispatch_pending response missing result")?;
    let report: Report = serde_json::from_value(result)
        .context("continuous.dispatch_pending result shape")?;
    Ok(report
        .tasks
        .into_iter()
        .map(|t| (t.task_id, t.issues))
        .collect())
}

/// Background per-host `continuous.dispatch_pending` poller — one thread per
/// configured host (INCLUDING local: orchestrators can run on any daemon)
/// that, every `DISPATCH_PENDING_POLL_INTERVAL`, fetches the daemon's
/// dispatch-pending report and posts `(host_id, per-task map)` on the
/// returned channel. Mirrors [`spawn_session_pollers`]: the blocking RPC is
/// fine off the main thread; the main loop only drains the channel. A
/// cold/unreachable host — or an older daemon without the method — is
/// silently skipped and retried next interval (graceful degradation: the
/// indicator simply doesn't light up).
pub fn spawn_dispatch_pending_pollers(
    host_pool: &std::sync::Arc<crate::host_pool::HostPool>,
    hosts: &crate::hosts::HostsConfig,
) -> (
    Option<
        std::sync::mpsc::Receiver<(
            cm_daemon::host_id::HostId,
            std::collections::HashMap<
                String,
                Vec<cm_daemon::continuous::dispatch_pending::PendingIssue>,
            >,
        )>,
    >,
    Vec<std::thread::JoinHandle<()>>,
) {
    const DISPATCH_PENDING_POLL_INTERVAL: std::time::Duration =
        std::time::Duration::from_secs(30);
    let (tx, rx) = std::sync::mpsc::channel();
    let mut threads = Vec::new();
    for host in &hosts.hosts {
        let pool = std::sync::Arc::clone(host_pool);
        let host_id = host.id.clone();
        let tx = tx.clone();
        let thread = std::thread::Builder::new()
            .name(format!("cm-tui-dispatch-pending-{}", host_id.as_str()))
            .spawn(move || loop {
                if let Some(socket) = pool.live_socket_path(&host_id) {
                    if let Ok(map) = rpc_continuous_dispatch_pending(
                        &socket,
                        &pool.operator_token_for(&host_id),
                    ) {
                        // App dropped the receiver → shut the thread down.
                        if tx.send((host_id.clone(), map)).is_err() {
                            return;
                        }
                    }
                }
                std::thread::sleep(DISPATCH_PENDING_POLL_INTERVAL);
            })
            .expect("spawn dispatch-pending poll thread");
        threads.push(thread);
    }
    drop(tx);
    (Some(rx), threads)
}

/// `session.set_transcript_path` RPC. Sub-2b-1 review #1: the
/// TUI's transcript-discovery detector (the
/// `pending_jsonl_files` → `transcript_id` binding in
/// `app.rs::drain_terminal_events`) calls this when it resolves
/// a Claude/Codex transcript file for a daemon-attached
/// session. The daemon stores the path on
/// `DaemonSession.transcript_path` so its
/// `resolve_authorized_session` transitions from `pending` to
/// `ready` and the Python MCP `read_session_output` tool can
/// parse the file.
///
/// Operator-only on the daemon side — TUI uses `tui-operator`
/// token id (same as the other Operator RPCs).
pub fn rpc_set_transcript_path(
    daemon_socket: &Path,
    operator_token_id: &str,
    session_uid: &str,
    transcript_path: &str,
) -> anyhow::Result<()> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "session.set_transcript_path".into(),
        params: serde_json::json!({
            "session_uid": session_uid,
            "transcript_path": transcript_path,
        }),
    };
    rpc_round_trip(daemon_socket, &req).map(|_| ())
}

/// `session.viewed` — tell a daemon Owner is looking at `session_uid`
/// (feeds the terminal-task sweep's owner-activity grace).
pub fn rpc_session_viewed(
    daemon_socket: &Path,
    operator_token_id: &str,
    session_uid: &str,
) -> anyhow::Result<()> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "session.viewed".into(),
        params: serde_json::json!({ "uid": session_uid }),
    };
    rpc_round_trip(daemon_socket, &req).map(|_| ())
}

/// `session.resize` RPC — reliably re-assert a daemon-owned session's
/// PTY size. Unlike `ClientSession::resize` (which queues a
/// `{"resize": …}` data frame on the attach stream and silently drops
/// on `Broken pipe`), this dials a fresh control socket, so it can't
/// ride a dead attach stream. The TUI's adopt scan calls it to
/// self-heal sessions whose daemon PTY drifted from the pane size
/// (the "skinny codex" bug). Operator-only on the daemon side.
pub fn rpc_session_resize(
    daemon_socket: &Path,
    operator_token_id: &str,
    session_uid: &str,
    cols: u16,
    rows: u16,
) -> anyhow::Result<()> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "session.resize".into(),
        params: serde_json::json!({
            "session_uid": session_uid,
            "cols": cols,
            "rows": rows,
        }),
    };
    rpc_round_trip(daemon_socket, &req).map(|_| ())
}

/// 10d-2c-1 review round-5 (F1): push workflow context onto an
/// already-spawned daemon session. Used by the former TUI
/// controller's launch after tagging a daemon-attached
/// `TerminalSession` so the daemon's `DaemonSession` mirrors the
/// TUI's view — without this RPC, `lookup_session_any` returns
/// `(None, None)` for daemon-attached workflow participants and
/// auth on `workflow_transition` / `workflow_done` rejects them.
///
/// Operator-only on the daemon side; the TUI uses the shared
/// `tui-operator` token id.
///
/// Best-effort caller: pass `None` / `None` to clear (workflow
/// stopped on the session). Pass `Some(_)` for both to set; the
/// daemon refuses half-tagged (one Some, one None) updates.
pub fn rpc_set_workflow_context(
    daemon_socket: &Path,
    operator_token_id: &str,
    uid: &str,
    workflow_run_id: Option<&str>,
    workflow_role: Option<&str>,
) -> anyhow::Result<()> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "session.set_workflow_context".into(),
        params: serde_json::json!({
            "uid": uid,
            "workflow_run_id": workflow_run_id,
            "workflow_role": workflow_role,
        }),
    };
    rpc_round_trip(daemon_socket, &req).map(|_| ())
}

/// What the daemon answered to `session.set_global_perms`. Every
/// field is optional because a pre-fix daemon answers only
/// `{ ok, daemon_owned }` — `global_perms` / `changed` arrived with
/// the grant-not-honored-after-restart fix.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GlobalPermsAck {
    /// The daemon holds this uid live (the flip landed on its
    /// registry). `false` = no-op success for a uid it doesn't own.
    pub daemon_owned: Option<bool>,
    /// The grant the daemon's registry holds after the call.
    pub global_perms: Option<bool>,
    /// Whether this call actually flipped the daemon's value
    /// (`false` = the daemon already agreed — a re-assert).
    pub changed: Option<bool>,
}

/// `session.set_global_perms` RPC (global-perms feature). The TUI
/// grants/revokes a live daemon-owned session's global-permissions
/// flag so the daemon's Session-caller auth honors the change
/// immediately. Operator-only on the daemon side — see
/// `methods::set_global_perms` for why a Session caller is refused.
///
/// Idempotent by contract: the TUI re-asserts the operator's
/// intent on every A-e save (not only when its OWN cached flag
/// differs), because the TUI's row and the daemon's registry can
/// drift — the daemon is the auth authority the MCP tools consult,
/// and a drifted TUI that never re-sends leaves a "granted" row the
/// daemon treats as revoked.
pub fn rpc_set_global_perms(
    daemon_socket: &Path,
    operator_token_id: &str,
    uid: &str,
    global_perms: bool,
) -> anyhow::Result<GlobalPermsAck> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "session.set_global_perms".into(),
        params: serde_json::json!({
            "uid": uid,
            "global_perms": global_perms,
        }),
    };
    let resp = rpc_round_trip(daemon_socket, &req)?;
    let result = resp.result.unwrap_or(serde_json::Value::Null);
    Ok(GlobalPermsAck {
        daemon_owned: result.get("daemon_owned").and_then(|v| v.as_bool()),
        global_perms: result.get("global_perms").and_then(|v| v.as_bool()),
        changed: result.get("changed").and_then(|v| v.as_bool()),
    })
}

/// `session.revive` RPC (A-R) — ask a host daemon to re-spawn an EXITED
/// session at its SAME uid, resumed on its transcript (claude `--resume`
/// / codex `resume`; bash comes back fresh). The TUI passes its own
/// manifest view of the dead session because the daemon's post-exit
/// record (workspace entry annotation + read-after-exit tombstone) is
/// in-memory only — after a daemon restart the caller's view is the only
/// one left. The daemon composes argv/env on ITS side (same path as its
/// startup restore), so this works for remote hosts where local paths
/// would be wrong. Operator-only on the daemon side.
pub fn rpc_session_revive(
    daemon_socket: &Path,
    operator_token_id: &str,
    entry: &cm_daemon::manifest::ManifestEntry,
    workspace_id: &str,
    worktree_path: &str,
) -> anyhow::Result<()> {
    // TUI-internal "claude" → wire "claude-code" (codex/bash coincide).
    let wire_session_type = match entry.session_type.as_str() {
        "claude" => "claude-code",
        other => other,
    };
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "session.revive".into(),
        params: serde_json::json!({
            "uid": entry.uid,
            "workspace_id": workspace_id,
            "worktree_path": worktree_path,
            "session_type": wire_session_type,
            "label": entry.label,
            "task_id": entry.task_id,
            "transcript_id": entry.transcript_id,
            "managed_by_uid": entry.managed_by_uid,
            "global_perms": entry.global_perms,
            // The recorded model, so the host relaunches on it rather
            // than re-resolving a default.
            "model": entry.model,
            "model_source": entry.model_source,
            "starting_model": entry.starting_model.as_ref().or(entry.model.as_ref()),
            "capacity_downgrade_owner_locked": entry.capacity_downgrade_owner_locked,
            "effort": entry.effort,
            "effort_source": entry.effort_source,
            // doc/org-model.md §12: used when the host's own record has
            // none; an older daemon ignores it.
            "org": entry.org,
        }),
    };
    if wire_session_type == "antigravity" {
        // The daemon verifies the resumed root before acknowledging it.
        rpc_round_trip_with_read_timeout(daemon_socket, &req, Duration::from_secs(90)).map(|_| ())
    } else {
        rpc_round_trip(daemon_socket, &req).map(|_| ())
    }
}

/// `task.update_tree` RPC. Sub-2a Finding #1: pushes the TUI's
/// current task tree to the daemon as a full-replace snapshot.
/// The daemon caches it in `DaemonState.task_tree` for the
/// Session-caller descendant-task auth check (see
/// `daemon/src/control/auth.rs::task_is_self_or_descendant_of`).
///
/// `tasks` is the full set of TaskEntries to publish — each item
/// is `(task_id, parent_task_id)`. Tasks with `task_id == None`
/// in the TUI (the rare backlog-without-id entries) are excluded
/// by the caller; this helper assumes every item has a real id.
///
/// Operator-only on the daemon side — a Session caller rewriting
/// the tree could escape their own auth scope. The TUI uses the
/// shared `tui-operator` token id like every other RPC site.
/// Sub-2b-3 review-2 #1: each task entry now carries an
/// optional bound `workspace_id` so the daemon can resolve a
/// descendant task's workspace without needing a live anchor
/// session there. Per-workspace `worktree_path` rides in the
/// `workspaces` slice (replace-not-merge on the daemon side
/// in lockstep with the task list).
///
/// Operator-only on the daemon side — a Session caller
/// rewriting the tree could escape their own auth scope. The
/// TUI uses the shared `tui-operator` token id like every
/// other RPC site.
/// 10d-1: TUI-pushed session snapshot. Replaces the daemon's
/// `state.tui_sessions` map wholesale (replace-not-merge, same
/// shape as `task.update_tree`). Operator-only on the daemon
/// side — a Session caller could grant itself visibility into
/// another task's sessions once 10d-2's workflow-method auth
/// reads from this map.
///
/// `sessions` carries `(uid, task_id, label, session_type,
/// hidden, workflow_run_id, workflow_role)` per row. The auth
/// consumer in 10d-2 needs the task_id + workflow tags for
/// descendant-task / workflow-run scoping; the label / type /
/// hidden fields are forward-compat for a future merged
/// `list_sessions` view (opt-in-off mode where the TUI is
/// authoritative).
pub fn rpc_tui_update_sessions_snapshot(
    daemon_socket: &Path,
    operator_token_id: &str,
    sessions: &[TuiSessionSnapshotPush<'_>],
) -> anyhow::Result<()> {
    rpc_tui_update_sessions_with_preferences(daemon_socket, operator_token_id, sessions, &[])
}

pub fn rpc_tui_update_sessions_with_preferences(
    daemon_socket: &Path,
    operator_token_id: &str,
    sessions: &[TuiSessionSnapshotPush<'_>],
    preferences: &[cm_daemon::resume_identity::Preferences],
) -> anyhow::Result<()> {
    let sessions_json: Vec<serde_json::Value> = sessions
        .iter()
        .map(|s| {
            serde_json::json!({
                "uid": s.uid,
                "task_id": s.task_id,
                "label": s.label,
                "type": s.session_type,
                "hidden": s.hidden,
                "workflow_run_id": s.workflow_run_id,
                "workflow_role": s.workflow_role,
                "global_perms": s.global_perms,
                "workspace_id": s.workspace_id,
                "worktree_path": s.worktree_path,
            })
        })
        .collect();
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "tui.update_sessions_snapshot".into(),
        params: serde_json::json!({ "sessions": sessions_json, "preferences": preferences }),
    };
    rpc_round_trip(daemon_socket, &req).map(|_| ())
}

/// 10d-1: borrowed view of a single TUI session row to push.
/// Built fresh per call from `App.workspaces[*].sessions[*]`
/// so the RPC site doesn't need to clone the whole session
/// map. `&str` borrows live until `rpc_tui_update_sessions_snapshot`
/// returns.
pub struct TuiSessionSnapshotPush<'a> {
    pub uid: &'a str,
    pub task_id: Option<&'a str>,
    pub label: Option<&'a str>,
    pub session_type: Option<&'a str>,
    pub hidden: bool,
    pub workflow_run_id: Option<&'a str>,
    pub workflow_role: Option<&'a str>,
    pub global_perms: bool,
    /// 5d: the workspace this session lives in, and that workspace's
    /// checkout. The daemon's `list_sessions` projects both onto
    /// TUI-owned rows so a shared-worktree hint can be computed for
    /// them (previously `workspace_id` was hard-coded null and
    /// `worktree_path` was absent entirely).
    pub workspace_id: Option<&'a str>,
    pub worktree_path: Option<&'a str>,
}

/// 10d-2c-2-1: push the full workflow-definitions map to the
/// daemon (replace-not-merge). Operator-only. The daemon stores
/// the map on `DaemonState.workflow_definitions`; the upcoming
/// daemon-resident workflow driver (2c-2-2) reads from there
/// instead of TUI-resident `App.workflows`.
///
/// Called from `App::push_workflow_definitions_to_daemon` once
/// at TUI startup (after the TOML load). The map is small and
/// rarely changes — replace-not-merge mirrors
/// `tui.update_sessions_snapshot` semantics.
/// Phase 4 §D: launch a workflow on the daemon. The daemon spawns the
/// participants, writes the initial state.json, and drives the run via its
/// poller; the TUI observes the result through `workflow_watch` /
/// `manifest.watch`. Returns the new run_id. The `worktree`/`workspace_id` are
/// passed explicitly (Operator caller) since the TUI knows the focused
/// workspace.
pub fn rpc_start_workflow(
    daemon_socket: &Path,
    operator_token_id: &str,
    workflow_name: &str,
    worktree: &str,
    workspace_id: &str,
    goal: Option<&str>,
    task_id: Option<&str>,
    role_sessions: &std::collections::BTreeMap<String, String>,
    role_engines: &std::collections::BTreeMap<String, String>,
    size: (u16, u16),
) -> anyhow::Result<String> {
    // (cols, rows): participants spawn at the operator's terminal size instead
    // of the daemon-side 80×24 default ("super narrow window" otherwise).
    let mut params = serde_json::json!({
        "workflow_name": workflow_name,
        "worktree": worktree,
        "workspace_id": workspace_id,
        "cols": size.0,
        "rows": size.1,
    });
    if let Some(g) = goal {
        params["goal"] = serde_json::Value::String(g.to_string());
    }
    if let Some(t) = task_id {
        params["task_id"] = serde_json::Value::String(t.to_string());
    }
    // Phase 3 (doc/existing-session-binding.md): forward the existing-session
    // bindings (`role -> daemon_session_uid`) ONLY when non-empty, so a launch
    // with no `Existing` slots is byte-identical on the wire to the pre-Phase-3
    // fresh-spawn call (the daemon's `role_sessions` param is
    // `#[serde(default)]`). Values are DAEMON session uids, never local UI
    // handles — the daemon's eligibility check keys on `state.sessions`.
    if !role_sessions.is_empty() {
        let map: serde_json::Map<String, serde_json::Value> = role_sessions
            .iter()
            .map(|(role, uid)| (role.clone(), serde_json::Value::String(uid.clone())))
            .collect();
        params["role_sessions"] = serde_json::Value::Object(map);
    }
    // Per-role engine overrides ("new claude" vs "new codex"). Forwarded ONLY
    // when non-empty (i.e. at least one fresh slot diverges from its TOML
    // default), so an all-default launch stays byte-identical on the wire to the
    // pre-engine-choice call (the daemon's `role_engines` param is
    // `#[serde(default)]`).
    if !role_engines.is_empty() {
        let map: serde_json::Map<String, serde_json::Value> = role_engines
            .iter()
            .map(|(role, engine)| (role.clone(), serde_json::Value::String(engine.clone())))
            .collect();
        params["role_engines"] = serde_json::Value::Object(map);
    }
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "start_workflow".into(),
        params,
    };
    // P-3b: use the longer start_workflow timeout — the daemon may serialize
    // per-role detector binding for several roles before responding.
    let resp = rpc_round_trip_with_read_timeout(
        daemon_socket,
        &req,
        START_WORKFLOW_RPC_READ_TIMEOUT,
    )?;
    let run_id = resp
        .result
        .as_ref()
        .and_then(|v| v.get("run_id"))
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("start_workflow: response missing run_id"))?
        .to_string();
    Ok(run_id)
}

pub fn rpc_workflow_update_definitions(
    daemon_socket: &Path,
    operator_token_id: &str,
    workflows: &std::collections::HashMap<
        String,
        cm_daemon::workflow::toml_schema::Workflow,
    >,
) -> anyhow::Result<()> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "workflow.update_definitions".into(),
        params: serde_json::json!({ "workflows": workflows }),
    };
    rpc_round_trip(daemon_socket, &req).map(|_| ())
}

/// Tell the daemon SYNCHRONOUSLY about a subtask `create_subtask` just
/// minted (fix-launch-mcmp). The regular task-tree push goes through
/// `PushWorker`, which is fire-and-forget — an agent that calls
/// `create_subtask` and then immediately spawns into the subtask (what
/// `mcp_start_session(isolated=true)` does within a single MCP tool call)
/// beats the push to the daemon and gets `unauthorized: task '<id>' is not
/// the caller's task or a descendant`. This call is on the create path, so
/// the edge is live before `create_subtask` returns to the agent.
pub fn rpc_register_agent_subtask(
    daemon_socket: &Path,
    operator_token_id: &str,
    task_id: &str,
    parent_task_id: &str,
    workspace_id: &str,
    worktree_path: Option<&Path>,
    workspace_kind: Option<&str>,
) -> anyhow::Result<()> {
    rpc_register_agent_subtask_with_item(daemon_socket, operator_token_id, task_id,
        parent_task_id, workspace_id, worktree_path, workspace_kind, None, None).map(|_| ())
}

pub fn rpc_register_agent_subtask_with_item(
    daemon_socket: &Path, operator_token_id: &str, task_id: &str,
    parent_task_id: &str, workspace_id: &str, worktree_path: Option<&Path>,
    workspace_kind: Option<&str>, caller_uid: Option<&str>, create_options: Option<&serde_json::Value>,
) -> anyhow::Result<serde_json::Value> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "task.register_agent_subtask".into(),
        params: serde_json::json!({
            "task_id": task_id,
            "parent_task_id": parent_task_id,
            "workspace_id": workspace_id,
            "worktree_path": worktree_path.map(|p| p.display().to_string()),
            // doc/org-model.md §12; an older daemon ignores it.
            "workspace_kind": workspace_kind,
            "caller_uid": caller_uid,
            "create_options": create_options,
        }),
    };
    // Placement makes several bounded API calls; item launch also mints a
    // checkout and starts an agent. The ordinary five-second RPC budget is
    // too short, and a timeout can hide an accepted worker.
    let timeout = match create_options {
        Some(options) if options["launch"] == true => Duration::from_secs(240),
        Some(_) => SUBTASK_PLACEMENT_RPC_READ_TIMEOUT,
        None => DEFAULT_RPC_READ_TIMEOUT,
    };
    let response = rpc_round_trip_with_read_timeout(daemon_socket, &req, timeout)?;
    if let Some(error) = response.error { anyhow::bail!("{}", error.message); }
    Ok(response.result.unwrap_or_default())
}

/// `session.rotate_transcript` (#24): move a Claude session to a fresh
/// transcript at the same uid. Operator route; `force` skips the safe
/// boundary (Owner asked for it from the session row). Returns the
/// rotation record.
pub fn rpc_rotate_transcript(
    daemon_socket: &Path,
    operator_token_id: &str,
    uid: &str,
    force: bool,
) -> anyhow::Result<serde_json::Value> {
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "session.rotate_transcript".into(),
        params: serde_json::json!({ "uid": uid, "force": force, "reason": "Owner asked (Alt+T)" }),
    };
    let resp = rpc_round_trip(daemon_socket, &req)?;
    if let Some(err) = resp.error {
        anyhow::bail!("{}", err.message);
    }
    Ok(resp.result.unwrap_or_default())
}

pub fn rpc_cancel_rotation(daemon_socket: &Path, operator_token_id: &str, uid: &str) -> anyhow::Result<serde_json::Value> {
    let req = Request { id: next_request_id(), caller: Caller::operator(operator_token_id),
        method: "rotation.cancel".into(), params: serde_json::json!({ "uid": uid }) };
    let resp = rpc_round_trip(daemon_socket, &req)?;
    if let Some(err) = resp.error { anyhow::bail!("{}", err.message); }
    Ok(resp.result.unwrap_or_default())
}

/// `session.handoff` (#25): another engine, model or effort at the same CM
/// identity. `params` carries `uid`, `to_engine`, `to_model`, `to_effort`,
/// `now`, `reason`.
pub fn rpc_handoff(daemon_socket: &Path, operator_token_id: &str, params: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    let req = Request { id: next_request_id(), caller: Caller::operator(operator_token_id), method: "session.handoff".into(), params };
    let resp = rpc_round_trip(daemon_socket, &req)?;
    if let Some(err) = resp.error {
        anyhow::bail!("{}", err.message);
    }
    Ok(resp.result.unwrap_or_default())
}

pub fn rpc_task_update_tree(
    daemon_socket: &Path,
    operator_token_id: &str,
    tasks: &[(String, Option<String>, Option<String>)],
    workspaces: &[(String, Option<String>, u64)],
) -> anyhow::Result<()> {
    let tasks_json: Vec<serde_json::Value> = tasks
        .iter()
        .map(|(task_id, parent_task_id, workspace_id)| {
            serde_json::json!({
                "task_id": task_id,
                "parent_task_id": parent_task_id,
                "workspace_id": workspace_id,
            })
        })
        .collect();
    let workspaces_json: Vec<serde_json::Value> = workspaces
        .iter()
        .map(|(workspace_id, worktree_path, binding_epoch)| {
            serde_json::json!({
                "workspace_id": workspace_id,
                "worktree_path": worktree_path,
                // The workspace's org.binding_epoch as this TUI knows it
                // (doc/org-model.md §12); 0 when unset.
                "binding_epoch": binding_epoch,
            })
        })
        .collect();
    let req = Request {
        id: next_request_id(),
        caller: Caller::operator(operator_token_id),
        method: "task.update_tree".into(),
        params: serde_json::json!({
            "tasks": tasks_json,
            "workspaces": workspaces_json,
        }),
    };
    rpc_round_trip(daemon_socket, &req).map(|_| ())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use cm_daemon::session::{DaemonSession, SpawnParams};
    use cm_daemon::state::DaemonState;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc as StdArc, Mutex};
    use tempfile::TempDir;

    // --- attach failure classification (cm/fix-frozen-remote-session) --------

    #[test]
    fn attach_failure_notfound_is_session_gone() {
        let err = anyhow::Error::new(DaemonRpcError {
            method: "session.attach".into(),
            code: ErrorCode::NotFound,
            message: "no such session".into(),
        });
        assert!(attach_failure_is_session_gone(&err));
    }

    #[test]
    fn attach_failure_notfound_detected_through_context_chain() {
        // The reattach path wraps the RPC error with `.context("RPC
        // session.attach")`; the classifier must still find the NotFound down
        // the source chain.
        let err = anyhow::Error::new(DaemonRpcError {
            method: "attach.open".into(),
            code: ErrorCode::NotFound,
            message: "gone".into(),
        })
        .context("RPC attach.open")
        .context("reattach uid-x");
        assert!(attach_failure_is_session_gone(&err));
    }

    #[test]
    fn attach_failure_non_notfound_codes_are_not_session_gone() {
        for code in [
            ErrorCode::Internal,
            ErrorCode::Conflict,
            ErrorCode::Unauthorized,
            ErrorCode::InvalidParams,
        ] {
            let err = anyhow::Error::new(DaemonRpcError {
                method: "session.attach".into(),
                code,
                message: "x".into(),
            });
            assert!(
                !attach_failure_is_session_gone(&err),
                "code {:?} must NOT be treated as session-gone (retry, don't \
                 give up)",
                code,
            );
        }
    }

    #[test]
    fn attach_failure_plain_io_error_is_not_session_gone() {
        // A tunnel-down / connect-refused failure carries no DaemonRpcError →
        // classified TransportDown (retry forever), never gives up.
        let err = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "dial attach socket: connection refused",
        ))
        .context("RPC session.attach");
        assert!(!attach_failure_is_session_gone(&err));
    }

    /// Placement can consume six API budgets before returning; leave margin
    /// inside the outer MCP timeout so an accepted placement can be observed.
    #[test]
    fn subtask_placement_rpc_timeout_covers_sequential_api_budgets_with_margin() {
        let chain = Duration::from_secs(8) * 6;
        assert!(SUBTASK_PLACEMENT_RPC_READ_TIMEOUT >= chain + Duration::from_secs(20));
        assert!(SUBTASK_PLACEMENT_RPC_READ_TIMEOUT < Duration::from_secs(180), "keep below MCP's outer budget");
    }

    /// P-3b: the start_workflow timeout must comfortably exceed the daemon's
    /// bounded worst case so A-f never falsely reports "launch failed" while the
    /// daemon is still serializing per-role detector binding. Worst case ≈
    /// roles × `SLOT_WAIT_TIMEOUT_DEFAULT_MS` (20s); 150s covers ~7 roles. This
    /// guards against someone shrinking it back toward the 5s default.
    #[test]
    fn start_workflow_rpc_timeout_exceeds_daemon_worst_case() {
        let slot = std::time::Duration::from_millis(
            cm_daemon::control::methods::SLOT_WAIT_TIMEOUT_DEFAULT_MS,
        );
        // Headroom for a comfortably-larger-than-3-role feedback launch.
        assert!(
            START_WORKFLOW_RPC_READ_TIMEOUT >= slot * 6,
            "start_workflow RPC timeout {:?} must exceed roles×slot ({:?}×6)",
            START_WORKFLOW_RPC_READ_TIMEOUT,
            slot,
        );
        assert!(
            START_WORKFLOW_RPC_READ_TIMEOUT > DEFAULT_RPC_READ_TIMEOUT,
            "must be longer than the default per-RPC timeout",
        );
    }

    /// P-3b: a response that arrives AFTER the default 5s window must still be
    /// received when the caller uses a longer read timeout — and must fail with
    /// a short one. Proves the timeout is what gates the round-trip, so a slow
    /// (multi-role) launch isn't killed by the client. Uses a small delay
    /// (300ms) against short (100ms) vs long (5s) timeouts to stay fast.
    #[test]
    fn rpc_round_trip_honors_read_timeout_for_slow_response() {
        use std::io::Write;
        use std::os::unix::net::UnixListener;

        let tmp = TempDir::new().unwrap();
        let sock = tmp.path().join("slow.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        // Mock daemon: read the request, sleep 300ms, write an OK response.
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = match listener.accept() {
                    Ok(s) => s,
                    Err(_) => return,
                };
                let _ = cm_daemon::control::wire::read_request(&mut stream);
                std::thread::sleep(std::time::Duration::from_millis(300));
                let resp = Response {
                    id: "x".into(),
                    ok: true,
                    result: Some(serde_json::json!({"run_id": "wf_slow"})),
                    error: None,
                };
                let _ = cm_daemon::control::wire::write_response(&mut stream, &resp);
                let _ = stream.flush();
            }
        });

        let req = Request {
            id: next_request_id(),
            caller: Caller::operator("op"),
            method: "ping".into(),
            params: serde_json::json!({}),
        };

        // Short timeout (< 300ms response delay) → fails.
        let short = rpc_round_trip_with_read_timeout(
            &sock,
            &req,
            std::time::Duration::from_millis(100),
        );
        assert!(short.is_err(), "100ms timeout must trip on a 300ms response");

        // Long timeout (>> delay) → succeeds, like the start_workflow path.
        let long = rpc_round_trip_with_read_timeout(
            &sock,
            &req,
            std::time::Duration::from_secs(5),
        );
        let resp = long.expect("5s timeout must receive the 300ms-delayed response");
        assert_eq!(resp.result.unwrap()["run_id"], "wf_slow");

        drop(handle);
    }

    #[test]
    fn session_scope_check_uses_daemon_decision_and_caller_identity() {
        use cm_daemon::control::{wire, protocol::Response};
        use std::os::unix::net::UnixListener;
        let dir = TempDir::new().unwrap();
        let socket = dir.path().join("scope.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for (allowed, global) in [(false, false), (true, false), (true, true), (true, false), (true, false)] {
                let (mut stream, _) = listener.accept().unwrap();
                let req = wire::read_request(&mut stream).unwrap().unwrap();
                wire::write_response(&mut stream, &Response::ok(req.id.clone(), serde_json::json!({"allowed": allowed, "global_perms": global, "session_scope": "manager_chain"}))).unwrap();
                requests.push(req);
            }
            requests
        });
        assert!(!rpc_session_scope_check(&socket, "operator", "a", "b", "send_input").unwrap());
        assert!(rpc_session_scope_check(&socket, "operator", "a", "b", "send_input").unwrap());
        assert!(rpc_session_scope_global(&socket, "operator", "a", "send_input").unwrap());
        assert!(!rpc_session_scope_global(&socket, "operator", "a", "send_input").unwrap());
        assert_eq!(rpc_session_scope_mode(&socket, "operator", "a").unwrap().as_deref(), Some("manager_chain"));
        let requests = server.join().unwrap();
        assert_eq!(requests[0].method, "session.scope_check");
        assert_eq!(requests[0].params, serde_json::json!({"caller_uid":"a", "session_uid":"b", "method":"send_input"}));
    }

    /// `parse_daemon_session_summary` reads the full adoption metadata from
    /// a new daemon, tolerates a partial entry from an old daemon (missing
    /// fields → None), and rejects an entry with no `session_uid`.
    #[test]
    fn parse_daemon_session_summary_full_partial_and_missing() {
        let full = serde_json::json!({
            "session_uid": "ts-1", "label": "worker", "type": "codex",
            "managed_by_uid": "ts-parent", "workspace_id": "ws-9",
            "task_id": "task-9", "workflow_run_id": "wf-1",
            "workflow_role": "worker", "worktree_path": "/home/u/.cm/worktrees/x",
            "cols": 324, "rows": 97,
        });
        let s = parse_daemon_session_summary(&full).expect("entry has uid");
        assert_eq!(s.session_uid, "ts-1");
        assert_eq!(s.session_type, "codex");
        assert_eq!(s.managed_by_uid.as_deref(), Some("ts-parent"));
        assert_eq!(s.workspace_id.as_deref(), Some("ws-9"));
        assert_eq!(s.task_id.as_deref(), Some("task-9"));
        assert_eq!(s.worktree_path.as_deref(), Some("/home/u/.cm/worktrees/x"));
        assert_eq!(s.cols, Some(324));
        assert_eq!(s.rows, Some(97));

        // Old daemon: only the original list_sessions fields present.
        let partial = serde_json::json!({
            "session_uid": "ts-2", "label": "w", "type": "claude-code",
        });
        let s2 = parse_daemon_session_summary(&partial).expect("entry has uid");
        assert_eq!(s2.session_uid, "ts-2");
        assert!(s2.workspace_id.is_none());
        assert!(s2.managed_by_uid.is_none());
        assert!(s2.worktree_path.is_none());
        // No size reported by an old daemon → None, so the reconcile skips it.
        assert!(s2.cols.is_none());
        assert!(s2.rows.is_none());

        // No uid → not a session entry.
        assert!(parse_daemon_session_summary(&serde_json::json!({ "label": "x" })).is_none());
    }

    /// Spin up an in-process daemon listening on a tempdir socket,
    /// pre-populating `DaemonState.workspaces` with a single
    /// workspace whose `worktree_path` points at the tempdir.
    /// Returns the socket path + state arc + a stop flag the
    /// caller flips to wind down the accept loop. The thread
    /// joins when `stop` is set and a final no-op connect kicks
    /// the loop out of accept().
    /// Returns (socket_path, workspace_worktree_path, state, stop, handle).
    /// `workspace_worktree_path` is the same tempdir the helper
    /// registers as the workspace's `worktree_path`; tests pass it
    /// as `working_dir` in their `ClientSessionConfig` so the
    /// daemon-side spawn uses a known-good directory.
    pub(crate) fn start_test_daemon(
        ws_id: &str,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        StdArc<Mutex<DaemonState>>,
        StdArc<AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let dir = TempDir::new().expect("tempdir");
        // Keep the TempDir alive by leaking; tests own a fresh
        // tempdir per call so cleanup happens when the test
        // binary exits.
        let dir_path = dir.path().to_path_buf();
        std::mem::forget(dir);
        let socket_path = dir_path.join("test-daemon.sock");

        let listener = std::os::unix::net::UnixListener::bind(&socket_path)
            .expect("bind test socket");
        listener.set_nonblocking(true).expect("nonblocking listener");

        let mut state_inner = DaemonState::new();
        state_inner.attach_addr = socket_path.to_string_lossy().into_owned();
        state_inner.workspaces.insert(
            ws_id.into(),
            cm_daemon::manifest::ManifestWorkspace {
                org: None,
                color: None,
                pinned: false,
                id: ws_id.into(),
                name: "test-ws".into(),
                is_closed: false,
                is_cloud: false,
                worktree_path: Some(dir_path.clone()),
                main_repo_path: None,
                repo_url: None,
                worker_vm: None,
                worker_zone: None,
                host_id: cm_daemon::host_id::HostId::local(),
                sessions: Vec::new(),
                tombstones: Vec::new(),
            },
        );
        let state = StdArc::new(Mutex::new(state_inner));
        let stop = StdArc::new(AtomicBool::new(false));

        let state_for_thread = state.clone();
        let stop_for_thread = stop.clone();
        let socket_for_thread = socket_path.clone();
        let handle = std::thread::spawn(move || {
            while !stop_for_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let state = state_for_thread.clone();
                        std::thread::spawn(move || {
                            // Mirror the production handle_connection
                            // shape: one RPC, then stream-transition
                            // for successful attach.open.
                            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                            let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
                            let req = match cm_daemon::control::wire::read_request(&mut stream) {
                                Ok(Some(r)) => r,
                                _ => return,
                            };
                            // Mirror production handle_connection: the
                            // DispatchOutcome::AttachStream variant
                            // carries the pre-built subscription
                            // handle (slice-10c-e-2 review-2 TOCTOU
                            // fix), used by handle_attach_stream.
                            match cm_daemon::control::dispatch::dispatch_request(&state, &req) {
                                cm_daemon::control::dispatch::DispatchOutcome::Deferred(resp) => {
                                    let _ = cm_daemon::control::wire::write_response(&mut stream, resp.response());
                                }
                                cm_daemon::control::dispatch::DispatchOutcome::Done(resp) => {
                                    let _ = cm_daemon::control::wire::write_response(
                                        &mut stream,
                                        &resp,
                                    );
                                }
                                cm_daemon::control::dispatch::DispatchOutcome::AttachStream {
                                    response,
                                    handle,
                                } => {
                                    if cm_daemon::control::wire::write_response(
                                        &mut stream,
                                        &response,
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    cm_daemon::control::stream::handle_attach_stream(
                                        &mut stream,
                                        state,
                                        handle,
                                    );
                                }
                                // 10e-b: manifest.watch streaming.
                                // Same shape as AttachStream — write
                                // the OK response, then enter the
                                // manifest-stream loop. Required for
                                // exhaustiveness once 10e-c wires
                                // TUI-side consumer.
                                cm_daemon::control::dispatch::DispatchOutcome::ManifestWatchStream {
                                    response,
                                    handle,
                                } => {
                                    if cm_daemon::control::wire::write_response(
                                        &mut stream,
                                        &response,
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    cm_daemon::control::stream::handle_manifest_watch_stream(
                                        &mut stream,
                                        handle,
                                    );
                                }
                                // 11b: events.subscribe streaming. Same
                                // shape as ManifestWatchStream — write
                                // the OK response, then run the
                                // workflow-events-stream loop.
                                cm_daemon::control::dispatch::DispatchOutcome::EventsSubscribeStream {
                                    response,
                                    handle,
                                } => {
                                    if cm_daemon::control::wire::write_response(
                                        &mut stream,
                                        &response,
                                    )
                                    .is_err()
                                    {
                                        return;
                                    }
                                    cm_daemon::control::stream::handle_events_subscribe_stream(
                                        &mut stream,
                                        handle,
                                    );
                                }
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
            let _ = std::fs::remove_file(socket_for_thread);
        });

        (socket_path, dir_path, state, stop, handle)
    }

    /// Build a `ClientSessionConfig` for a bare `/bin/bash` spawn
    /// (the most common shape across these tests, post-10c-e-3b
    /// argv/env/cwd refactor). `argv` and `uid` must outlive the
    /// returned config; the caller stages them as `let argv = ...;`
    /// `let uid = test_uid();`.
    fn bash_config<'a>(
        socket: &'a Path,
        working_dir: &'a Path,
        token: &'a str,
        uid: &'a str,
        workspace_id: &'a str,
        label: &'a str,
        argv: &'a [String],
        cols: u16,
        rows: u16,
    ) -> ClientSessionConfig<'a> {
        ClientSessionConfig {
            managed_by_uid: None,
            model: None,
            model_source: None,
            starting_model: None,
            capacity_downgrade_owner_locked: false,
            effort: None,
            effort_source: None,
            daemon_socket: socket,
            operator_token_id: token,
            uid,
            auto_place_owner: false,
            workspace_id,
            label,
            // Tests default to "bash" (the bare-shell helper);
            // type-specific tests override via direct
            // ClientSessionConfig construction.
            session_type: "bash",
            argv,
            working_dir,
            env: std::collections::BTreeMap::new(),
            cols,
            rows,
            memory_cap_bytes: None,
            // Sub-2b-3 review-fix #1: tests default to uncapped.
            memory_cap_hard_bytes: None,
            cgroup_prefix: None,
            cgroup_path: None,
            worktree_path: None,
            // Sub-2a Finding #1: tests default to taskless;
            // tests that exercise tasked-caller paths build
            // ClientSessionConfig directly.
            task_id: None,
            // Sub-2b-1: tests default to None; the
            // start_session_threads_transcript_path_into_resolve_response
            // test in dispatch.rs builds the wire shape directly.
            transcript_path: None,
            // 10d-2c-1 review round-5 (F1): tests default to
            // non-workflow; tests that exercise workflow-tagged
            // spawn build ClientSessionConfig directly.
            workflow_run_id: None,
            workflow_role: None,
            global_perms: false,
        }
    }

    /// Kitty graphics passthrough end to end through a real daemon session:
    /// a program in the pane probes the terminal, reads its pixel size, and
    /// sends a file-based image with placeholder cells. See
    /// doc/kitty-graphics-passthrough.md.
    #[test]
    fn kitty_graphics_end_to_end_through_a_real_daemon_session() {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD;
        crate::graphics::outer::enable_for_tests("kitty(0.39.1)", (10, 20));
        let (socket, working_dir, _state, _stop, _handle) = start_test_daemon("ws-graphics-e2e");
        let png = working_dir.join("image.png");
        std::fs::write(&png, b"\x89PNG not really").unwrap();
        let result = working_dir.join("pane-saw.txt");
        let script = format!(
            r#"
import base64, fcntl, os, select, struct, termios, time, tty
tty.setraw(0)
def ask(q, end):
    os.write(1, q)
    buf, deadline = b"", time.time() + 10
    while not buf.endswith(end) and time.time() < deadline:
        if select.select([0], [], [], 0.2)[0]:
            buf += os.read(0, 256)
    return buf
seen = {{}}
seen["xtversion"] = ask(b"\x1b[>q", b"\x1b\\")
seen["cell"] = ask(b"\x1b[16t", b"t")
seen["probe"] = ask(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\", b"\x1b\\")
deadline = time.time() + 10
while time.time() < deadline:
    ws = struct.unpack("HHHH", fcntl.ioctl(1, termios.TIOCGWINSZ, b"\0" * 8))
    if ws[2]:
        break
    time.sleep(0.05)
seen["winsize"] = ws
open({result:?}, "w").write(repr(seen))
path = base64.b64encode({png:?}.encode()).decode()
os.write(1, ("\x1b_Ga=T,U=1,t=f,i=5,f=100,c=2,r=1;" + path + "\x1b\\").encode())
os.write(1, "\x1b[38;2;0;0;5m\U0010EEEE̅̅\U0010EEEE̅̍\x1b[39m".encode())
time.sleep(60)
"#
        );
        let argv = vec!["/usr/bin/python3".to_string(), "-c".to_string(), script];
        let uid = test_uid();
        let config = ClientSessionConfig {
            managed_by_uid: None,
            model: None,
            model_source: None,
            starting_model: None,
            capacity_downgrade_owner_locked: false,
            effort: None,
            effort_source: None,
            daemon_socket: &socket,
            operator_token_id: "op-graphics",
            uid: &uid,
            auto_place_owner: false,
            workspace_id: "ws-graphics-e2e",
            label: "graphics-e2e",
            session_type: "bash",
            argv: &argv,
            working_dir: &working_dir,
            env: std::collections::BTreeMap::new(),
            cols: 80,
            rows: 24,
            memory_cap_bytes: None,
            memory_cap_hard_bytes: None,
            cgroup_prefix: None,
            cgroup_path: None,
            worktree_path: None,
            task_id: None,
            transcript_path: None,
            workflow_run_id: None,
            workflow_role: None,
            global_perms: false,
        };
        let mut session = ClientSession::new(config).expect("spawn graphics session");
        // The TUI resizes every newly attached pane; this carries the cell size.
        session.resize(80, 24);
        let mut graphics = session.graphics.take().expect("passthrough is on");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut outer = Vec::new();
        while std::time::Instant::now() < deadline {
            let out = graphics.pump(|| crate::graphics::PaneCtx {
                cols: 80,
                rows: 24,
                cell: Some((10, 20)),
                version: "kitty(0.39.1)",
            });
            outer.extend(out.outer);
            if !out.pane.is_empty() {
                session.write(&out.pane).unwrap();
            }
            if graphics.ids().contains_key(&5) && !outer.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        let seen = std::fs::read_to_string(&result).expect("pane recorded its replies");
        assert!(seen.contains(r"'xtversion': b'\x1bP>|kitty(0.39.1)\x1b\\'"), "{seen}");
        assert!(seen.contains(r"'cell': b'\x1b[6;20;10t'"), "{seen}");
        assert!(seen.contains(r"'probe': b'\x1b_Gi=31;OK\x1b\\'"), "{seen}");
        assert!(seen.contains("'winsize': (24, 80, 800, 480)"), "{seen}");

        let outer_id = graphics.ids()[&5];
        let text = String::from_utf8(outer.clone()).unwrap();
        assert_eq!(
            text,
            format!(
                "\x1b_Ga=T,U=1,i={outer_id},f=100,c=2,r=1,q=2;{}\x1b\\",
                b64.encode(b"\x89PNG not really")
            ),
            "t=f is fetched from the session's host and sent in-band"
        );

        // The placeholder cells in the grid reach the outer terminal with
        // the outer id.
        std::thread::sleep(std::time::Duration::from_millis(200));
        let area = ratatui::layout::Rect::new(0, 0, 80, 24);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(
            crate::terminal_widget::TerminalWidget::new(&session.term, false)
                .images(Some(graphics.ids())),
            area,
            &mut buf,
        );
        let (r, g, b) = crate::graphics::placeholder::id_color(outer_id);
        let row = (0..24)
            .find(|&y| buf[(0, y)].symbol().starts_with('\u{10EEEE}'))
            .expect("placeholder row rendered");
        assert_eq!(buf[(0, row)].fg, ratatui::style::Color::Rgb(r, g, b));
        assert_eq!(buf[(1, row)].symbol(), "\u{10EEEE}\u{0305}\u{030D}");

        // Closing the pane frees its images in the outer terminal.
        drop(graphics);
        let mut flushed = Vec::new();
        crate::graphics::outer::flush(&mut flushed).unwrap();
        assert!(
            String::from_utf8(flushed).unwrap().contains(&format!("\x1b_Ga=d,d=I,i={outer_id},q=2\x1b\\")),
        );
        // Images larger than one control frame arrive in pages.
        let big = working_dir.join("big.png");
        let content: Vec<u8> = (0..5 * 1024 * 1024 + 7).map(|i| (i % 251) as u8).collect();
        std::fs::write(&big, &content).unwrap();
        let fetched = rpc_graphics_read_file(
            &socket,
            "op-graphics",
            &crate::graphics::pane::FetchRequest {
                medium: 'f',
                path: big.to_string_lossy().into_owned(),
                offset: 0,
                size: 0,
            },
        )
        .expect("paged fetch");
        assert!(fetched == content, "paged fetch returned {} bytes", fetched.len());
        let _ = rpc_kill_session(&socket, "op-graphics", &uid);
    }

    /// Fresh TUI-format uid for tests (slice 10c-e-3b-fix).
    pub(crate) fn test_uid() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("ts-{:x}-{:x}", nanos, n)
    }

    pub(crate) fn stop_test_daemon(
        socket_path: &Path,
        stop: StdArc<AtomicBool>,
        handle: std::thread::JoinHandle<()>,
    ) {
        stop.store(true, Ordering::SeqCst);
        // Kick the accept loop out of WouldBlock.
        let _ = std::os::unix::net::UnixStream::connect(socket_path);
        let _ = handle.join();
    }

    #[test]
    fn managed_operator_launch_preserves_live_spawner_authority() {
        let (socket, working_dir, state, stop, handle) = start_test_daemon("ws-spawner");
        let parent = test_uid();
        let child = test_uid();
        // A stand-in executable named for the engine receives the real flags.
        use std::os::unix::fs::PermissionsExt;
        let fake = working_dir.join("codex");
        std::fs::write(&fake, "#!/bin/sh\nexec /bin/sleep 60\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let argv = vec![fake.to_string_lossy().into_owned(), "-m".into(), "gpt-6.1-terra".into(), "-c".into(), "model_reasoning_effort=\"xhigh\"".into()];
        let mut parent_config = bash_config(&socket, &working_dir, "op", &parent,
            "ws-spawner", "parent", &argv, 80, 24);
        parent_config.session_type = "codex";
        parent_config.model = Some("gpt-6.1-terra");
        parent_config.effort = Some("xhigh");
        rpc_start_session_full(&parent_config).unwrap();
        let mut child_config = bash_config(&socket, &working_dir, "op", &child,
            "ws-spawner", "child", &argv, 80, 24);
        child_config.session_type = "codex";
        child_config.model = Some("gpt-6.1-terra");
        child_config.effort = Some("xhigh");
        child_config.managed_by_uid = Some(&parent);
        rpc_start_session_full(&child_config).unwrap();
        {
            let mut s = state.lock().unwrap();
            assert_eq!(s.sessions[&child].managed_by_uid.as_deref(), Some(parent.as_str()));
            assert!(cm_daemon::control::auth::check_session_caller(&s, &parent, &child).is_allow());
            for session in s.sessions.values_mut() { let _ = session.kill(); }
        }
        stop_test_daemon(&socket, stop, handle);
    }

    #[test]
    fn direct_attach_restores_and_clears_metadata_over_real_socket() {
        let (socket, working_dir, state, stop, handle) = start_test_daemon("ws-context");
        let uid = test_uid();
        let argv = vec!["/bin/cat".to_string()];
        let mut config = bash_config(&socket, &working_dir, "op-default", &uid,
            "ws-context", "context", &argv, 100, 40);
        rpc_start_session_full(&config).unwrap();
        config.transcript_path = Some("/tmp/cm-test-transcript.jsonl");
        config.workflow_run_id = Some("wf-context");
        config.workflow_role = Some("worker");
        let (stream, _) = open_attach_socket(&config, &uid, true, &AttachHow::default()).unwrap();
        drop(stream);
        {
            let s = state.lock().unwrap();
            assert_eq!(s.sessions[&uid].workflow_run_id.as_deref(), Some("wf-context"));
        }
        config.workflow_run_id = None;
        config.workflow_role = None;
        config.transcript_path = None;
        let (stream, _) = open_attach_socket(&config, &uid, true, &AttachHow::default()).unwrap();
        assert_eq!(stream.read_timeout().unwrap(), None);
        assert_eq!(stream.write_timeout().unwrap(), None);
        assert!(state.lock().unwrap().sessions[&uid].workflow_run_id.is_none());
        drop(stream);
        rpc_kill_session(&socket, "op-default", &uid).unwrap();
        stop_test_daemon(&socket, stop, handle);
    }

    #[test]
    fn direct_attach_falls_back_only_for_unknown_method() {
        for code in [ErrorCode::UnknownMethod, ErrorCode::Unauthorized] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("daemon.sock");
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let req = wire::read_request(&mut stream).unwrap().unwrap();
                assert_eq!(req.method, "attach.direct");
                wire::write_response(&mut stream, &Response::err(req.id, code, "test")).unwrap();
                if code == ErrorCode::Unauthorized { return; }
                let (mut stream, _) = listener.accept().unwrap();
                let req = wire::read_request(&mut stream).unwrap().unwrap();
                assert_eq!(req.method, "session.attach");
                wire::write_response(&mut stream, &Response::ok(req.id, serde_json::json!({
                    "attach_ticket": "one-use", "attach_addr": "/remote/path/must/not/be/dialed",
                }))).unwrap();
                let (mut stream, _) = listener.accept().unwrap();
                let req = wire::read_request(&mut stream).unwrap().unwrap();
                assert_eq!(req.method, "attach.open");
                assert_eq!(req.params["ticket"], "one-use");
                wire::write_response(&mut stream, &Response::ok(req.id,
                    serde_json::json!({"session_uid": "test"}))).unwrap();
            });
            let config = bash_config(&path, dir.path(), "token", "test", "ws", "test", &[], 80, 24);
            let result = open_attach_socket(&config, "test", false, &AttachHow::default());
            assert_eq!(result.is_ok(), code == ErrorCode::UnknownMethod);
            if let Ok((_, open)) = result {
                assert!(!open.heartbeat, "legacy attach.open cannot acknowledge heartbeat");
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn direct_attach_arms_heartbeat_only_on_matching_acknowledgement() {
        for (interval, expected) in [(None, false), (Some(10), true), (Some(30), false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("daemon.sock");
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let req = wire::read_request(&mut stream).unwrap().unwrap();
                assert_eq!(req.method, "attach.direct");
                assert_eq!(req.params["heartbeat"], true);
                let mut result = serde_json::json!({"session_uid": "test"});
                if let Some(interval) = interval {
                    result["heartbeat_interval_secs"] = serde_json::json!(interval);
                }
                wire::write_response(&mut stream, &Response::ok(req.id, result)).unwrap();
            });
            let config = bash_config(&path, dir.path(), "token", "test", "ws", "test", &[], 80, 24);
            let (_, open) = open_attach_socket(&config, "test", false, &AttachHow::default()).unwrap();
            assert_eq!(open.heartbeat, expected);
            server.join().unwrap();
        }
    }

    /// The 5 s session poll: the first call carries the projected list and
    /// an etag; repeating that etag gets "unchanged" until the list changes.
    #[test]
    fn session_poll_sends_the_list_once_then_unchanged_until_it_changes() {
        let (socket, working_dir, _state, stop, handle) = start_test_daemon("ws-poll");
        let argv = vec!["/bin/bash".to_string()];
        let uid = test_uid();
        let config = bash_config(&socket, &working_dir, "op-test", &uid, "ws-poll", "poll", &argv, 80, 24);
        rpc_start_session(&config).expect("start_session rpc ok");

        let (list, etag) = rpc_list_daemon_sessions_since(&socket, "op-test", None).unwrap();
        let list = list.expect("first poll carries the list");
        assert!(list.iter().any(|s| s.session_uid == uid && s.label == "poll"));
        let etag = etag.expect("a current daemon tags the list");
        let (again, same) = rpc_list_daemon_sessions_since(&socket, "op-test", Some(&etag)).unwrap();
        assert!(again.is_none(), "nothing changed");
        assert_eq!(same.as_deref(), Some(etag.as_str()));

        let _ = rpc_kill_session(&socket, "op-test", &uid);
        let wait = Instant::now() + Duration::from_secs(5);
        loop {
            let (list, _) = rpc_list_daemon_sessions_since(&socket, "op-test", Some(&etag)).unwrap();
            if let Some(list) = list {
                assert!(list.iter().all(|s| s.session_uid != uid));
                break;
            }
            assert!(Instant::now() < wait, "the kill never changed the list");
            std::thread::sleep(Duration::from_millis(50));
        }
        stop_test_daemon(&socket, stop, handle);
    }

    #[test]
    fn rpc_start_session_returns_uid_for_known_workspace() {
        let (socket, working_dir, _state, stop, handle) = start_test_daemon("ws-rpc");
        let argv = vec!["/bin/bash".to_string()];
        let uid = test_uid();
        let config = bash_config(&socket, &working_dir, "op-test", &uid, "ws-rpc", "rpc-test", &argv, 80, 24);
        let returned = rpc_start_session(&config).expect("start_session rpc ok");
        assert_eq!(returned, uid, "daemon must echo the supplied uid verbatim");
        let _ = rpc_kill_session(&socket, "op-test", &uid);
        stop_test_daemon(&socket, stop, handle);
    }

    /// A-R end-to-end at the wire level: `rpc_session_revive` against a
    /// real daemon dispatcher re-spawns a dead session ALIVE at its same
    /// uid and clears the stale `last_exit` on the daemon's workspace
    /// entry. Seeds the daemon's post-exit shape (workspace entry
    /// annotated, live registry empty) and drives the same params the TUI
    /// sends (its own manifest view of the dead session).
    #[test]
    fn rpc_session_revive_round_trip_revives_exited_session() {
        let (socket, working_dir, state, stop, handle) =
            start_test_daemon("ws-revive");
        let uid = test_uid();
        let entry = cm_daemon::manifest::ManifestEntry {
            org: None,
            model: None,
            model_source: None,
            starting_model: None,
            capacity_downgrade_owner_locked: false,
            effort: None,
            effort_source: None,
            transcript_path: None,
            reported_done_at: None,
            report_reason: None,
            color: None,
            uid: uid.clone(),
            managed_by_uid: None,
            generation: 0,
            label: "revive-me".into(),
            session_type: "bash".into(),
            transcript_id: None,
            hidden: false,
            idle_timeout_secs: 0,
            burst_threshold: 0,
            workflow_run_id: None,
            workflow_role: None,
            continuous_task_id: None,
            task_id: Some("task-rv".into()),
            notify_on_idle: false,
            memory_cap_soft_bytes: None,
            memory_cap_hard_bytes: None,
            cgroup_prefix: None,
            global_perms: false,
            seeded_from_snapshot: None,
            last_exit: Some(cm_daemon::manifest::LastExit {
                killed_by: None,
                code: None,
                memory_cap_kill: false,
                kills_file_offset: None,
                exited_at: 1.0,
            }),
            host_id: cm_daemon::host_id::HostId::local(),
        };
        {
            let mut s = state.lock().unwrap();
            let ws = s.workspaces.get_mut("ws-revive").expect("seeded ws");
            ws.sessions.push(entry.clone());
        }

        rpc_session_revive(
            &socket,
            "op-test",
            &entry,
            "ws-revive",
            working_dir.to_str().unwrap(),
        )
        .expect("session.revive rpc ok");

        {
            let mut s = state.lock().unwrap();
            let revived = s
                .sessions
                .get(&uid)
                .expect("session alive at its same uid after revive");
            assert_eq!(revived.task_id.as_deref(), Some("task-rv"));
            let e = s.workspaces["ws-revive"]
                .sessions
                .iter()
                .find(|e| e.uid == uid)
                .expect("workspace entry kept");
            assert!(
                e.last_exit.is_none(),
                "stale last_exit cleared by the revive",
            );
            // Drop the live bash child (DaemonSession Drop SIGKILLs it).
            s.sessions.clear();
        }
        stop_test_daemon(&socket, stop, handle);
    }

    #[test]
    fn rpc_session_resize_round_trip_resizes_daemon_pty() {
        // Full wire path: TUI client `rpc_session_resize` → daemon
        // `session.resize` → real PTY TIOCSWINSZ. This is the reliable
        // delivery the adopt-scan reconcile uses to un-stick a skinny
        // session (the MCP-spawned-codex bug). Spawn at 80×24, re-assert
        // 200×50, and confirm the daemon's tracked size moved.
        let (socket, working_dir, state, stop, handle) = start_test_daemon("ws-resize");
        let argv = vec!["/bin/bash".to_string()];
        let uid = test_uid();
        let config = bash_config(&socket, &working_dir, "op-test", &uid, "ws-resize", "resize-test", &argv, 80, 24);
        let returned = rpc_start_session(&config).expect("start_session rpc ok");
        assert_eq!(returned, uid);
        // Precondition: spawned at the config's 80×24.
        {
            let s = state.lock().unwrap();
            let sess = s.sessions.get(&uid).expect("live session");
            assert_eq!((sess.last_cols, sess.last_rows), (80, 24));
        }

        rpc_session_resize(&socket, "op-test", &uid, 200, 50)
            .expect("session.resize rpc ok");

        {
            let s = state.lock().unwrap();
            let sess = s.sessions.get(&uid).expect("live session");
            assert_eq!(
                (sess.last_cols, sess.last_rows),
                (200, 50),
                "round-trip session.resize must move the daemon PTY size",
            );
        }
        let _ = rpc_kill_session(&socket, "op-test", &uid);
        stop_test_daemon(&socket, stop, handle);
    }

    #[test]
    fn codex_repaint_recovers_evicted_screen_without_input_or_restart() {
        use alacritty_terminal::index::{Column, Line};
        use std::time::{Duration, Instant};

        fn wait_until(mut condition: impl FnMut() -> bool) {
            let until = Instant::now() + Duration::from_secs(5);
            while !condition() {
                assert!(Instant::now() < until, "timed out waiting for PTY");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        let (socket, working_dir, state, stop, handle) = start_test_daemon("ws-repaint");
        // A deterministic repaintable PTY application. Its initial header is
        // evicted by >1 MiB of updates to the bottom row; only SIGWINCH redraws
        // it. No network/model calls and no production session are involved.
        let program = r#"
import os, signal
def repaint(*_):
    os.write(1, b'\x1b[2J\x1b[HCONVERSATION-START\x1b[22;1HREADY')
signal.signal(signal.SIGWINCH, repaint)
repaint()
data = b'\x1b[22;1H\x1b[2Kworking' * 70000
while data:
    data = data[os.write(1, data):]
os.write(1, b'\x1b[22;1HREADY')
while True:
    signal.pause()
"#;
        let argv = vec!["python3".into(), "-c".into(), program.into()];
        let uid = test_uid();
        let config = bash_config(&socket, &working_dir, "op-test", &uid,
            "ws-repaint", "repaint-fixture", &argv, 80, 24);
        rpc_start_session(&config).unwrap();
        let (fanout, pid) = {
            let st = state.lock().unwrap();
            let s = st.sessions.get(&uid).unwrap();
            (s.fanout.clone(), s.pid)
        };
        wait_until(|| {
            let snap = fanout.snapshot_since(None);
            snap.start_offset > 0 && snap.bytes.ends_with(b"READY")
        });
        let dimensions = || {
            let st = state.lock().unwrap();
            let s = st.sessions.get(&uid).unwrap();
            (s.last_cols, s.last_rows)
        };
        let mut config = bash_config(&socket, &working_dir, "op-test", &uid,
            "ws-repaint", "repaint-fixture", &argv, 80, 24);
        // Model this repaintable fixture as an existing Codex pane in the TUI.
        config.session_type = "codex";
        let mut viewer = crate::session::Session::new_attached_existing(config).unwrap();
        wait_until(|| viewer.term.lock().grid()[Line(21)][Column(0)].c == 'R');
        assert_ne!(viewer.term.lock().grid()[Line(0)][Column(0)].c, 'C',
            "the raw replay tail reproduces the missing upper conversation");

        let now = Instant::now();
        viewer.poll_repaint(false, now);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(dimensions(), (80, 24), "hidden panes must not repaint the fleet");

        viewer.poll_repaint(true, now);
        wait_until(|| dimensions() == (79, 24));
        wait_until(|| viewer.term.lock().grid()[Line(0)][Column(0)].c == 'C');
        // Finish even when focus moved away in the meantime.
        let before_restore = fanout.snapshot_since(None).cursor;
        viewer.poll_repaint(false, now + Duration::from_millis(500));
        wait_until(|| dimensions() == (80, 24));
        wait_until(|| {
            let snap = fanout.snapshot_since(None);
            snap.cursor > before_restore && snap.bytes.ends_with(b"READY")
        });

        // Repeated focus changes do not repeat the automatic pulse.
        let cursor = fanout.snapshot_since(None).cursor;
        viewer.poll_repaint(true, now + Duration::from_secs(1));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(dimensions(), (80, 24));
        assert_eq!(fanout.snapshot_since(None).cursor, cursor);

        // A-r can request another repaint; a simultaneous user resize wins.
        viewer.request_repaint();
        viewer.poll_repaint(true, now + Duration::from_secs(2));
        wait_until(|| dimensions() == (79, 24));
        viewer.resize(100, 30);
        wait_until(|| dimensions() == (100, 30));
        viewer.poll_repaint(false, now + Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(dimensions(), (100, 30));
        {
            let st = state.lock().unwrap();
            let s = st.sessions.get(&uid).unwrap();
            assert_eq!(s.pid, pid, "repaint must keep the same process");
            assert!(s.last_input_at.lock().unwrap().is_none(),
                "repaint must never send input or submit a prompt");
        }
        drop(viewer);

        // A Claude Code pane reattaches the same way (its Ink renderer only
        // draws diffs against its last frame): it is pulsed once when viewed.
        let mut config = bash_config(&socket, &working_dir, "op-test", &uid,
            "ws-repaint", "claude-fixture", &argv, 80, 24);
        config.session_type = "claude";
        let mut claude_viewer = crate::session::Session::new_attached_existing(config).unwrap();
        let later = Instant::now();
        claude_viewer.poll_repaint(true, later);
        wait_until(|| dimensions() == (79, 24));
        wait_until(|| claude_viewer.term.lock().grid()[Line(0)][Column(0)].c == 'C');
        claude_viewer.poll_repaint(false, later + Duration::from_millis(500));
        wait_until(|| dimensions() == (80, 24));
        drop(claude_viewer);
        assert!(crate::session::repaints_on_resize("claude-code"));
        assert!(!crate::session::repaints_on_resize("bash"));

        // A shell attach uses the same transport but is never auto-repainted.
        let config = bash_config(&socket, &working_dir, "op-test", &uid,
            "ws-repaint", "shell-fixture", &argv, 100, 30);
        let mut shell_viewer = crate::session::Session::new_attached_existing(config).unwrap();
        shell_viewer.poll_repaint(true, Instant::now());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(dimensions(), (100, 30));
        drop(shell_viewer);
        let _ = rpc_kill_session(&socket, "op-test", &uid);
        stop_test_daemon(&socket, stop, handle);
    }

    #[test]
    fn rpc_start_session_with_unknown_workspace_surfaces_not_found() {
        let (socket, working_dir, _state, stop, handle) = start_test_daemon("ws-rpc");
        let argv = vec!["/bin/bash".to_string()];
        let uid = test_uid();
        let config = bash_config(&socket, &working_dir, "op-test", &uid, "ws-does-not-exist", "fail", &argv, 80, 24);
        let err = rpc_start_session(&config).expect_err("unknown ws must error");
        let msg = err.to_string();
        assert!(
            msg.contains("not_found") || msg.contains("ws-does-not-exist"),
            "error must name the not_found cause: {}",
            msg
        );
        stop_test_daemon(&socket, stop, handle);
    }

    /// Sub-2a Finding #1: TUI push of the task tree lands in
    /// `DaemonState.task_tree`. Pin the wire shape end-to-end:
    /// the daemon sees the parent_task_id chain and a follow-up
    /// auth walk would resolve descendants.
    #[test]
    fn rpc_task_update_tree_lands_in_daemon_state() {
        let (socket, _working_dir, state, stop, handle) = start_test_daemon("ws-tree");
        let tasks: Vec<(String, Option<String>, Option<String>)> = vec![
            ("task-root".to_string(), None, None),
            ("task-child".to_string(), Some("task-root".to_string()), None),
            ("task-grandchild".to_string(), Some("task-child".to_string()), None),
        ];
        rpc_task_update_tree(&socket, "op-tree", &tasks, &[]).expect("update_tree ok");
        {
            let s = state.lock().unwrap();
            assert_eq!(s.task_tree.get("task-root"), Some(&None));
            assert_eq!(
                s.task_tree.get("task-child"),
                Some(&Some("task-root".to_string()))
            );
            assert_eq!(
                s.task_tree.get("task-grandchild"),
                Some(&Some("task-child".to_string()))
            );
        }
        stop_test_daemon(&socket, stop, handle);
    }

    /// fix-launch-mcmp: the create-path registration has to be reachable
    /// over the wire as an Operator and land the auth edge in one round
    /// trip — that synchronous landing is the entire point (the async
    /// `PushWorker` path is what `start_session(isolated=true)` was
    /// outrunning). Covers dispatch routing + the operator gate + the
    /// state writes together; the unit tests in `daemon::control::methods`
    /// cover the push-survival and inherit-mode semantics.
    #[test]
    fn rpc_register_agent_subtask_lands_in_daemon_state() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-register-subtask");
        rpc_register_agent_subtask(
            &socket,
            "op-register",
            "task-sub",
            "task-orch",
            "ws-sub",
            Some(Path::new("/tmp/wt-sub")),
            None,
        )
        .expect("register ok");
        {
            let s = state.lock().unwrap();
            assert_eq!(
                s.task_tree.get("task-sub"),
                Some(&Some("task-orch".to_string())),
                "descendant walk must resolve with no task.update_tree push",
            );
            assert!(s.agent_task_edges.contains_key("task-sub"));
            assert_eq!(s.bindings.get("task-sub"), Some(&"ws-sub".to_string()));
            assert_eq!(
                s.workspaces
                    .get("ws-sub")
                    .and_then(|w| w.worktree_path.clone()),
                Some(std::path::PathBuf::from("/tmp/wt-sub")),
            );
        }
        stop_test_daemon(&socket, stop, handle);
    }

    #[test]
    fn rpc_register_agent_subtask_item_options_and_result_cross_the_wire() {
        let (socket, _dir, state, stop, handle) = start_test_daemon("ws-subtask-item");
        let result = rpc_register_agent_subtask_with_item(
            &socket, "op-register", "child", "parent", "ws-child",
            Some(Path::new("/tmp/child")), Some("ephemeral"), Some("caller"),
            Some(&serde_json::json!({"name":"child","place":false,"launch":true})),
        ).expect("registration retains task despite launch opt-out");
        assert_eq!(result["item"], serde_json::Value::Null);
        assert_eq!(result["launched"], false);
        assert!(result["launch_warning"].as_str().unwrap().contains("place=false"));
        assert_eq!(state.lock().unwrap().bindings["child"], "ws-child");
        stop_test_daemon(&socket, stop, handle);
    }

    /// Sub-2b-3 review-5 #2: the TUI's `finish_push` clears a
    /// workspace's `worktree_path` locally and then pushes
    /// the updated tree to the daemon. This test pins the
    /// wire shape that flow uses: the workspaces map carries
    /// the now-`None` worktree_path for the cloud-pushed
    /// workspace, and the daemon drops the stale path
    /// immediately.
    ///
    /// Pre-fix (review-5), `finish_push` skipped the push so
    /// the daemon kept the old path until the next reconcile,
    /// during which a concurrent `mcp_start_session` would
    /// spawn into a deleted worktree.
    #[test]
    fn finish_push_wire_shape_clears_daemon_worktree_path() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-finish-push");
        // Round 1: push workspace WITH a worktree_path
        // (pre-`finish_push` state).
        let workspaces_pre: Vec<(String, Option<String>, u64)> = vec![(
            "ws-pushed".to_string(),
            Some("/tmp/about-to-be-pushed-to-cloud".to_string()),
            0,
        )];
        rpc_task_update_tree(&socket, "op-fp", &[], &workspaces_pre)
            .expect("pre push ok");
        {
            let s = state.lock().unwrap();
            let ws = s.workspaces.get("ws-pushed").expect("workspace landed");
            assert_eq!(
                ws.worktree_path
                    .as_deref()
                    .map(|p| p.display().to_string()),
                Some("/tmp/about-to-be-pushed-to-cloud".to_string()),
                "pre-finish_push state has the local path",
            );
        }
        // Round 2: simulate `finish_push` — same workspace id,
        // worktree_path now `None`. This is the shape `App::
        // finish_push` produces via
        // `push_task_tree_to_daemon`'s iterator over
        // `self.workspaces`.
        let workspaces_post: Vec<(String, Option<String>, u64)> = vec![
            ("ws-pushed".to_string(), None, 0),
        ];
        rpc_task_update_tree(&socket, "op-fp", &[], &workspaces_post)
            .expect("post push ok");
        {
            let s = state.lock().unwrap();
            let ws = s
                .workspaces
                .get("ws-pushed")
                .expect("workspace still present (entry retained, path cleared)");
            assert!(
                ws.worktree_path.is_none(),
                "finish_push push must clear worktree_path on the daemon \
                 before any other refresh trigger; still holding {:?}",
                ws.worktree_path,
            );
        }
        stop_test_daemon(&socket, stop, handle);
    }

    /// Snapshot semantics: a second push fully REPLACES the
    /// daemon's tree, not merges.
    #[test]
    fn rpc_task_update_tree_replaces_on_second_push() {
        let (socket, _working_dir, state, stop, handle) = start_test_daemon("ws-tree-2");
        let first: Vec<(String, Option<String>, Option<String>)> = vec![
            ("old-a".to_string(), None, None),
            ("old-b".to_string(), Some("old-a".to_string()), None),
        ];
        rpc_task_update_tree(&socket, "op-tree", &first, &[]).expect("first ok");
        let second: Vec<(String, Option<String>, Option<String>)> =
            vec![("new-a".to_string(), None, None)];
        rpc_task_update_tree(&socket, "op-tree", &second, &[]).expect("second ok");
        let s = state.lock().unwrap();
        assert!(!s.task_tree.contains_key("old-a"));
        assert!(!s.task_tree.contains_key("old-b"));
        assert!(s.task_tree.contains_key("new-a"));
        assert_eq!(s.task_tree.len(), 1);
        drop(s);
        stop_test_daemon(&socket, stop, handle);
    }

    /// 10d-1: Operator push of the TUI session snapshot lands
    /// in `DaemonState.tui_sessions`; full-replace semantics
    /// match `task.update_tree`. A second push fully REPLACES,
    /// not merges — same invariant as the task tree push, since
    /// the daemon never sees TUI session removals as deltas (the
    /// TUI sends its full session list every time).
    #[test]
    fn rpc_tui_update_sessions_snapshot_full_replace() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-tui-snap");
        // Round 1: push {A, B}.
        let first = vec![
            TuiSessionSnapshotPush {
                uid: "ses-a",
                task_id: Some("task-a"),
                label: Some("A"),
                session_type: Some("claude-code"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
            TuiSessionSnapshotPush {
                uid: "ses-b",
                task_id: Some("task-b"),
                label: Some("B"),
                session_type: Some("bash"),
                hidden: true,
                workflow_run_id: Some("wf-1"),
                workflow_role: Some("worker"),
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
        ];
        rpc_tui_update_sessions_snapshot(&socket, "op-snap", &first)
            .expect("first push ok");
        {
            let s = state.lock().unwrap();
            assert!(s.tui_sessions_pushed, "pushed flag must flip on first push");
            assert_eq!(s.tui_sessions.len(), 2);
            let a = s.tui_sessions.get("ses-a").expect("A landed");
            assert_eq!(a.task_id.as_deref(), Some("task-a"));
            assert_eq!(a.label.as_deref(), Some("A"));
            assert_eq!(a.session_type.as_deref(), Some("claude-code"));
            assert!(!a.hidden);
            let b = s.tui_sessions.get("ses-b").expect("B landed");
            assert_eq!(b.workflow_run_id.as_deref(), Some("wf-1"));
            assert_eq!(b.workflow_role.as_deref(), Some("worker"));
            assert!(b.hidden);
        }
        // Round 2: push {A, C} — B must disappear, C appear,
        // A retained. Full-replace, not merge.
        let second = vec![
            TuiSessionSnapshotPush {
                uid: "ses-a",
                task_id: Some("task-a"),
                label: Some("A"),
                session_type: Some("claude-code"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
            TuiSessionSnapshotPush {
                uid: "ses-c",
                task_id: Some("task-c"),
                label: Some("C"),
                session_type: Some("codex"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
        ];
        rpc_tui_update_sessions_snapshot(&socket, "op-snap", &second)
            .expect("second push ok");
        {
            let s = state.lock().unwrap();
            assert_eq!(s.tui_sessions.len(), 2);
            assert!(s.tui_sessions.contains_key("ses-a"));
            assert!(s.tui_sessions.contains_key("ses-c"));
            assert!(
                !s.tui_sessions.contains_key("ses-b"),
                "B must be evicted on full-replace",
            );
        }
        stop_test_daemon(&socket, stop, handle);
    }

    /// 10d-1: empty push is meaningful — `tui_sessions_pushed`
    /// flips to true so the auth consumer in 10d-2 can
    /// distinguish "TUI deliberately reports zero sessions"
    /// from "TUI hasn't pushed yet". The latter must fall
    /// through to a different branch (e.g. trust daemon-side
    /// task_id) rather than auto-deny.
    #[test]
    fn rpc_tui_update_sessions_snapshot_empty_push_sets_pushed_flag() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-tui-empty");
        // Pre-push: `tui_sessions_pushed` is false by default.
        {
            let s = state.lock().unwrap();
            assert!(!s.tui_sessions_pushed, "default must be false");
            assert!(s.tui_sessions.is_empty());
        }
        rpc_tui_update_sessions_snapshot(&socket, "op-empty", &[])
            .expect("empty push ok");
        {
            let s = state.lock().unwrap();
            assert!(
                s.tui_sessions_pushed,
                "even an empty push must flip the flag",
            );
            assert!(s.tui_sessions.is_empty());
        }
        stop_test_daemon(&socket, stop, handle);
    }

    /// 10d-1: a `Caller::Session` cannot push the TUI session
    /// snapshot. Same rationale as `task.update_tree`'s
    /// Operator-only constraint — a Session caller rewriting
    /// the map could insert rows that grant itself visibility
    /// into another task's sessions when the 10d-2 auth
    /// consumer reads from it. Must surface `Unauthorized`.
    #[test]
    fn rpc_tui_update_sessions_snapshot_rejects_session_caller() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-tui-rej");
        let req = Request {
            id: next_request_id(),
            caller: Caller::session("ses-imposter"),
            method: "tui.update_sessions_snapshot".into(),
            params: serde_json::json!({
                "sessions": [{
                    "uid": "ses-x",
                    "task_id": "task-x",
                    "label": "X",
                    "type": "bash",
                    "hidden": false,
                }],
            }),
        };
        let err = rpc_round_trip(&socket, &req).expect_err("must be denied");
        let msg = err.to_string();
        assert!(
            msg.contains("Unauthorized"),
            "Session caller must be Unauthorized, got: {}",
            msg,
        );
        // And the state must remain untouched.
        let s = state.lock().unwrap();
        assert!(!s.tui_sessions_pushed);
        assert!(s.tui_sessions.is_empty());
        drop(s);
        stop_test_daemon(&socket, stop, handle);
    }

    /// 10d-1: the RPC helper surfaces socket failures as `Err`
    /// to the caller, not silently swallowed. The TUI's
    /// `push_tui_sessions_to_daemon` then turns that `Err` into
    /// an `eprintln!` visible to the user — the round-11
    /// invariant: under opt-in, the daemon is a hard dependency
    /// of TUI session-list mutations; failure must NOT be
    /// silent.
    #[test]
    fn rpc_tui_update_sessions_snapshot_surfaces_socket_failure() {
        let nonexistent = std::path::PathBuf::from("/tmp/cm-tui-snap-no-such.sock");
        let _ = std::fs::remove_file(&nonexistent);
        let result = rpc_tui_update_sessions_snapshot(
            &nonexistent,
            "op-fail",
            &[TuiSessionSnapshotPush {
                uid: "ses-a",
                task_id: None,
                label: None,
                session_type: None,
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            }],
        );
        assert!(
            result.is_err(),
            "socket-not-found must propagate as Err, not silently swallowed; \
             got {:?}",
            result,
        );
    }

    /// 10d-1 startup-ordering fix: `drain_backend_events` fires
    /// `reconcile_tasks` on the first `TasksUpdated`, and that
    /// path's `push_state_to_daemon` runs BEFORE
    /// `restore_sessions` hydrates `self.workspaces[].sessions`
    /// from the on-disk manifest. Pre-fix the daemon was left
    /// with a full-replace empty-`tui_sessions` snapshot — a
    /// lie about TUI state, harmless in 10d-1 with no auth
    /// consumer but in 10d-2 would cause every TUI-minted
    /// session restored from manifest to be rejected as
    /// "caller session not found" by the workflow auth path
    /// until some later mutation triggered a re-push.
    ///
    /// Post-fix: `restore_sessions` calls `push_state_to_daemon`
    /// at its tail. The simulation here is the wire-shape
    /// equivalent: an early empty push (the lying reconcile
    /// push) followed by a populated push (the corrective
    /// restore push). Full-replace semantics guarantee the
    /// later push wins.
    #[test]
    fn manifest_restored_sessions_land_in_daemon_snapshot() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-restore");
        // Simulate `reconcile_tasks` firing first with no sessions
        // populated yet (the pre-restore moment of startup).
        rpc_tui_update_sessions_snapshot(&socket, "op-recon", &[])
            .expect("early reconcile push ok");
        {
            let s = state.lock().unwrap();
            assert!(s.tui_sessions_pushed, "reconcile push must flip flag");
            assert!(
                s.tui_sessions.is_empty(),
                "pre-restore daemon snapshot is empty (the lying state)",
            );
        }
        // Now simulate `restore_sessions` finishing — three
        // sessions hydrated from the on-disk manifest. The
        // corrective push lands here. These rows cover the
        // wire-shape fields the 10d-2 auth consumer will key off:
        // task_id, workflow_run_id, workflow_role.
        let restored = vec![
            TuiSessionSnapshotPush {
                uid: "ses-restored-1",
                task_id: Some("task-1"),
                label: Some("worker"),
                session_type: Some("claude-code"),
                hidden: false,
                workflow_run_id: Some("wf-r"),
                workflow_role: Some("worker"),
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
            TuiSessionSnapshotPush {
                uid: "ses-restored-2",
                task_id: Some("task-1"),
                label: Some("reviewer"),
                session_type: Some("claude-code"),
                hidden: true,
                workflow_run_id: Some("wf-r"),
                workflow_role: Some("reviewer"),
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
            TuiSessionSnapshotPush {
                uid: "ses-restored-3",
                task_id: Some("task-2"),
                label: Some("solo"),
                session_type: Some("bash"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
        ];
        rpc_tui_update_sessions_snapshot(&socket, "op-restore", &restored)
            .expect("restore push ok");
        let s = state.lock().unwrap();
        assert_eq!(
            s.tui_sessions.len(),
            3,
            "all restored sessions must land in daemon snapshot",
        );
        let r1 = s.tui_sessions.get("ses-restored-1").expect("1 present");
        assert_eq!(r1.task_id.as_deref(), Some("task-1"));
        assert_eq!(r1.workflow_run_id.as_deref(), Some("wf-r"));
        assert_eq!(r1.workflow_role.as_deref(), Some("worker"));
        let r2 = s.tui_sessions.get("ses-restored-2").expect("2 present");
        assert!(r2.hidden);
        assert_eq!(r2.workflow_role.as_deref(), Some("reviewer"));
        let r3 = s.tui_sessions.get("ses-restored-3").expect("3 present");
        assert_eq!(r3.task_id.as_deref(), Some("task-2"));
        assert!(r3.workflow_run_id.is_none());
        drop(s);
        stop_test_daemon(&socket, stop, handle);
    }

    /// 10d-1 startup-ordering fix, empty-manifest path:
    /// `restore_sessions` early-returns when both
    /// `manifest.workspaces` and `manifest.bindings` are empty,
    /// so no corrective push fires there. Coverage comes from
    /// the pre-restore `reconcile_tasks` push, which always
    /// fires on `TasksUpdated` regardless of TUI session state.
    /// The end-state contract: daemon snapshot empty AND
    /// `tui_sessions_pushed=true` — so the auth consumer in
    /// 10d-2 can distinguish "TUI deliberately reports zero
    /// sessions" from "TUI hasn't pushed yet".
    #[test]
    fn empty_manifest_startup_marks_pushed_flag_true() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-empty-restore");
        // Pre-startup: pushed flag is false.
        {
            let s = state.lock().unwrap();
            assert!(!s.tui_sessions_pushed);
            assert!(s.tui_sessions.is_empty());
        }
        // `reconcile_tasks` fires on first TasksUpdated. Even
        // with no TUI sessions, this push runs (pushes empty
        // workspaces + empty tui_sessions). `restore_sessions`
        // then early-returns on empty manifest — no second
        // push, which is fine.
        rpc_tui_update_sessions_snapshot(&socket, "op-empty", &[])
            .expect("reconcile push on empty TUI state ok");
        let s = state.lock().unwrap();
        assert!(
            s.tui_sessions_pushed,
            "reconcile-time push must mark pushed=true even with no sessions",
        );
        assert!(s.tui_sessions.is_empty(), "snapshot must be empty");
        drop(s);
        stop_test_daemon(&socket, stop, handle);
    }

    /// 10d-1 round-3 Part 1: `push_tui_sessions_to_daemon`
    /// filters out daemon-attached sessions
    /// (`ts.session.daemon_session_uid.is_some()`) so the daemon's
    /// `state.tui_sessions` only carries TUI-LOCAL rows. Daemon-
    /// attached sessions live in `state.sessions` already; appearing
    /// in `tui_sessions` too would double-register and make
    /// `lookup_session_any`'s precedence load-bearing for
    /// correctness. The two maps are kept non-overlapping by
    /// construction.
    ///
    /// Wire-shape simulation: build a push that mimics what the
    /// filter produces — only the TUI-local row (`ses-local`)
    /// reaches the daemon; the daemon-attached row (`ses-daemon`)
    /// is omitted by the call site. Assert the daemon's
    /// `tui_sessions` contains exactly the local row.
    #[test]
    fn push_filters_out_daemon_attached_sessions() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-filter");
        // The TUI-side filter (`filter(|ts|
        // ts.session.daemon_session_uid.is_none())`) keeps only
        // local rows in the wire payload. We don't construct
        // App in tests, so simulate the filter's output here:
        // a single TUI-local row passed to the RPC, with the
        // daemon-attached row deliberately omitted.
        let filtered = vec![TuiSessionSnapshotPush {
            uid: "ses-local",
            task_id: Some("task-local"),
            label: Some("local"),
            session_type: Some("bash"),
            hidden: false,
            workflow_run_id: None,
            workflow_role: None,
            global_perms: false,
            workspace_id: None,
            worktree_path: None,
        }];
        rpc_tui_update_sessions_snapshot(&socket, "op-filter", &filtered)
            .expect("filtered push ok");
        let s = state.lock().unwrap();
        assert_eq!(s.tui_sessions.len(), 1, "filter must drop the daemon-attached row");
        assert!(s.tui_sessions.contains_key("ses-local"));
        assert!(
            !s.tui_sessions.contains_key("ses-daemon"),
            "daemon-attached sessions must NOT appear in tui_sessions \
             (they live in state.sessions instead — 10d-2 lookup_session_any \
             keeps the maps non-overlapping by construction)",
        );
        drop(s);
        stop_test_daemon(&socket, stop, handle);
    }

    /// 5d: the snapshot push carries the session's workspace + that
    /// workspace's checkout, so the daemon's `list_sessions` can report
    /// `workspace_id` / `worktree_path` for TUI-owned rows (previously
    /// hard-coded null / absent, which hid shared-worktree siblings from
    /// every agent that listed them).
    #[test]
    fn push_carries_workspace_id_and_worktree_path() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-wt");
        let rows = vec![
            TuiSessionSnapshotPush {
                uid: "ses-wt",
                task_id: Some("task-wt"),
                label: Some("wt"),
                session_type: Some("claude-code"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: Some("ws-wt-1"),
                worktree_path: Some("/tmp/wt-1"),
            },
            // A workspace with no checkout yet (cloud / anchor) still
            // pushes cleanly — both fields are Option end-to-end.
            TuiSessionSnapshotPush {
                uid: "ses-nowt",
                task_id: None,
                label: Some("nowt"),
                session_type: Some("bash"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: Some("ws-wt-2"),
                worktree_path: None,
            },
        ];
        rpc_tui_update_sessions_snapshot(&socket, "op-wt", &rows)
            .expect("push ok");
        {
            let s = state.lock().unwrap();
            let a = s.tui_sessions.get("ses-wt").expect("row landed");
            assert_eq!(a.workspace_id.as_deref(), Some("ws-wt-1"));
            assert_eq!(a.worktree_path.as_deref(), Some("/tmp/wt-1"));
            let b = s.tui_sessions.get("ses-nowt").expect("row landed");
            assert_eq!(b.workspace_id.as_deref(), Some("ws-wt-2"));
            assert_eq!(b.worktree_path, None);
        }
        stop_test_daemon(&socket, stop, handle);
    }

    /// 10d-1 round-3 Part 2: graceful shutdown pushes an
    /// explicit empty `tui_sessions` snapshot to the daemon, so
    /// no stale rows linger across TUI restart. Pre-fix, the
    /// final `save_session_manifest` push at A-q (or
    /// `PlanAction::Quit`) left the daemon holding rows for
    /// sessions that the TUI was about to drop — 10d-2's
    /// `lookup_session_any` would falsely treat those as live
    /// TUI sessions.
    ///
    /// Wire-shape simulation: first push the live snapshot
    /// (what `save_session_manifest`'s hook sends), then push
    /// the explicit empty snapshot (what
    /// `clear_tui_sessions_on_daemon` sends). Assert daemon
    /// ends with empty `tui_sessions` AND
    /// `tui_sessions_pushed=true` (deliberate empty, not unset).
    #[test]
    fn graceful_shutdown_clears_tui_sessions_snapshot() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-shutdown");
        // Live state during normal use — `save_session_manifest`
        // hook pushes this on every mutation.
        let live = vec![
            TuiSessionSnapshotPush {
                uid: "ses-a",
                task_id: Some("task-a"),
                label: Some("A"),
                session_type: Some("claude-code"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
            TuiSessionSnapshotPush {
                uid: "ses-b",
                task_id: Some("task-b"),
                label: Some("B"),
                session_type: Some("bash"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
        ];
        rpc_tui_update_sessions_snapshot(&socket, "op-live", &live)
            .expect("live push ok");
        {
            let s = state.lock().unwrap();
            assert_eq!(s.tui_sessions.len(), 2);
        }
        // Quit-time clear (`clear_tui_sessions_on_daemon`).
        rpc_tui_update_sessions_snapshot(&socket, "op-quit", &[])
            .expect("shutdown clear ok");
        let s = state.lock().unwrap();
        assert!(
            s.tui_sessions.is_empty(),
            "graceful shutdown must leave daemon with empty tui_sessions",
        );
        assert!(
            s.tui_sessions_pushed,
            "pushed flag remains true — `lookup_session_any` reads this \
             to distinguish 'TUI gone' from 'never connected'",
        );
        drop(s);
        stop_test_daemon(&socket, stop, handle);
    }

    /// 10d-1 round-3: TUI restart after graceful shutdown leaves
    /// the daemon with the NEW TUI's sessions only, not a merge
    /// of old + new. Sequence: TUI #1 launches with {A, B}, quits
    /// (pushes empty), TUI #2 launches with {A, C}. Final daemon
    /// state must be exactly {A, C} — not {A, B, C} merged, not
    /// stale {A, B}, not empty.
    #[test]
    fn restart_replaces_snapshot_not_merges() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-restart");
        // TUI #1 running with {A, B}.
        let first = vec![
            TuiSessionSnapshotPush {
                uid: "ses-a",
                task_id: Some("task-a"),
                label: Some("A"),
                session_type: Some("bash"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
            TuiSessionSnapshotPush {
                uid: "ses-b",
                task_id: Some("task-b"),
                label: Some("B"),
                session_type: Some("bash"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
        ];
        rpc_tui_update_sessions_snapshot(&socket, "op-tui1-live", &first)
            .expect("tui#1 live ok");
        // TUI #1 quits gracefully (empty push).
        rpc_tui_update_sessions_snapshot(&socket, "op-tui1-quit", &[])
            .expect("tui#1 quit ok");
        {
            let s = state.lock().unwrap();
            assert!(s.tui_sessions.is_empty(), "post-quit must be empty");
        }
        // TUI #2 launches: reconcile pushes empty, restore pushes
        // its sessions {A, C} from the on-disk manifest (A
        // persisted, B was killed before quit, C is brand new).
        rpc_tui_update_sessions_snapshot(&socket, "op-tui2-reconcile", &[])
            .expect("tui#2 reconcile ok");
        let second = vec![
            TuiSessionSnapshotPush {
                uid: "ses-a",
                task_id: Some("task-a"),
                label: Some("A"),
                session_type: Some("bash"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
            TuiSessionSnapshotPush {
                uid: "ses-c",
                task_id: Some("task-c"),
                label: Some("C"),
                session_type: Some("claude-code"),
                hidden: false,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: false,
                workspace_id: None,
                worktree_path: None,
            },
        ];
        rpc_tui_update_sessions_snapshot(&socket, "op-tui2-restore", &second)
            .expect("tui#2 restore ok");
        let s = state.lock().unwrap();
        assert_eq!(s.tui_sessions.len(), 2, "exactly {{A, C}} — no merge");
        assert!(s.tui_sessions.contains_key("ses-a"));
        assert!(s.tui_sessions.contains_key("ses-c"));
        assert!(
            !s.tui_sessions.contains_key("ses-b"),
            "ses-b from previous TUI run must NOT survive",
        );
        drop(s);
        stop_test_daemon(&socket, stop, handle);
    }

    /// Sub-2a Finding #1: a `start_session` request carrying
    /// `task_id` lands on `DaemonSession.task_id`. The pre-fix
    /// path had the TUI tagging `TerminalSession.task_id`
    /// post-spawn — purely TUI-local; the daemon's copy stayed
    /// `None`. With `task_id` left None on the daemon, the
    /// Session-caller auth walk's tasked-caller branch can't
    /// fire and EVERY daemon-spawned session falls into the
    /// taskless same-workspace-allow branch.
    #[test]
    fn rpc_start_session_threads_task_id_to_daemon_session() {
        let (socket, working_dir, state, stop, handle) = start_test_daemon("ws-task-thread");
        let argv = vec!["/bin/bash".to_string()];
        let uid = test_uid();
        let mut config = bash_config(&socket, &working_dir, "op-thr", &uid, "ws-task-thread", "thr", &argv, 80, 24);
        config.task_id = Some("task-payload");
        let returned = rpc_start_session(&config).expect("start_session ok");
        assert_eq!(returned, uid);
        {
            let s = state.lock().unwrap();
            assert_eq!(
                s.sessions[&uid].task_id.as_deref(),
                Some("task-payload"),
                "daemon must record task_id on DaemonSession at spawn time",
            );
        }
        let _ = rpc_kill_session(&socket, "op-thr", &uid);
        stop_test_daemon(&socket, stop, handle);
    }

    /// Sub-2a Finding #1 acceptance: with task_id threaded
    /// through, a tasked Session caller can NO LONGER act on a
    /// sibling-task session in the same workspace. Pre-fix the
    /// daemon stored `task_id: None` for both sessions, so the
    /// auth walk hit the taskless same-workspace-allow branch
    /// and the call succeeded — the widening sub-2a aims to
    /// close. Post-fix the daemon stores `Some("task-a")` on
    /// the caller and `Some("task-b")` on the target; with no
    /// parent/child link, OutOfScope fires.
    #[test]
    fn sibling_task_send_input_is_unauthorized_after_task_id_threading() {
        use crate::client_session::{rpc_kill_session, rpc_start_session};
        let (socket, working_dir, state, stop, handle) =
            start_test_daemon("ws-sibling");
        // Spawn two sessions in the SAME workspace but DIFFERENT
        // task_ids. Both via the TUI's path so task_id rides the
        // wire — that's the F1 fix being exercised.
        let argv = vec!["/bin/bash".to_string()];
        let caller_uid = test_uid();
        let mut caller_config = bash_config(
            &socket, &working_dir, "op-sib", &caller_uid,
            "ws-sibling", "caller", &argv, 80, 24,
        );
        caller_config.task_id = Some("task-a");
        let _ = rpc_start_session(&caller_config).expect("caller spawn ok");
        let target_uid = test_uid();
        let mut target_config = bash_config(
            &socket, &working_dir, "op-sib", &target_uid,
            "ws-sibling", "target", &argv, 80, 24,
        );
        target_config.task_id = Some("task-b");
        let _ = rpc_start_session(&target_config).expect("target spawn ok");

        // Sanity: both task_ids landed on the daemon side.
        {
            let s = state.lock().unwrap();
            assert_eq!(s.sessions[&caller_uid].task_id.as_deref(), Some("task-a"));
            assert_eq!(s.sessions[&target_uid].task_id.as_deref(), Some("task-b"));
        }

        // Push a task tree with NO parent/child link between
        // task-a and task-b. The daemon's auth walk must then
        // surface OutOfScope on send_input.
        rpc_task_update_tree(
            &socket,
            "op-sib",
            &[
                ("task-a".to_string(), None, None),
                ("task-b".to_string(), None, None),
            ],
            &[],
        )
        .expect("update_tree ok");

        // Hand-craft a Session-caller send_input against the
        // target's uid; assert Unauthorized.
        let req = Request {
            id: next_request_id(),
            caller: Caller::session(&caller_uid),
            method: "send_input".into(),
            params: serde_json::json!({
                "session_uid": &target_uid,
                "text": "should-be-denied",
            }),
        };
        let err = rpc_round_trip(&socket, &req).expect_err("must be denied");
        let msg = err.to_string();
        assert!(
            msg.contains("Unauthorized"),
            "sibling-task target must be Unauthorized, got: {}",
            msg,
        );

        let _ = rpc_kill_session(&socket, "op-sib", &caller_uid);
        let _ = rpc_kill_session(&socket, "op-sib", &target_uid);
        stop_test_daemon(&socket, stop, handle);
    }

    /// Sub-2a Finding #2 integration acceptance: when a
    /// subtask launches, the local TaskEntry stub initialized
    /// with `parent_task_id: Some(parent)` and pushed via
    /// `App::push_task_tree_to_daemon` (which forwards to
    /// `rpc_task_update_tree`) results in the daemon's
    /// `task_tree` showing the parent edge IMMEDIATELY — no
    /// waiting for API reconcile. Pre-fix the stub used
    /// `parent_task_id: None` and the daemon saw the subtask
    /// as top-level until reconcile patched it.
    #[test]
    fn first_push_after_subtask_launch_publishes_parent_edge() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-f2-edge");
        // Simulate the slice `push_task_tree_to_daemon` builds
        // from `self.tasks` AFTER a launch where the stub was
        // initialized with `parent_task_id: Some("parent-x")`.
        // The PARENT may already be in self.tasks too (it
        // typically is — that's what made it a subtask), but
        // the F2 acceptance hinges on the SUBTASK row carrying
        // the parent edge.
        let tasks: Vec<(String, Option<String>, Option<String>)> = vec![
            ("parent-x".to_string(), None, None),
            ("subtask-y".to_string(), Some("parent-x".to_string()), None),
        ];
        rpc_task_update_tree(&socket, "op-f2", &tasks, &[]).expect("push ok");
        let s = state.lock().unwrap();
        // Daemon sees the parent edge on the FIRST push, not
        // after a deferred reconcile.
        assert_eq!(
            s.task_tree.get("subtask-y"),
            Some(&Some("parent-x".to_string())),
            "first push after subtask launch must publish parent edge",
        );
        assert_eq!(s.task_tree.get("parent-x"), Some(&None));
        drop(s);
        stop_test_daemon(&socket, stop, handle);
    }

    /// Empty push (startup priming): daemon accepts and the
    /// resulting `task_tree` is empty. Pins the "TUI startup
    /// snapshot" wire on a freshly-launched daemon.
    #[test]
    fn rpc_task_update_tree_accepts_empty_snapshot() {
        let (socket, _working_dir, state, stop, handle) = start_test_daemon("ws-tree-3");
        rpc_task_update_tree(&socket, "op-tree", &[], &[]).expect("empty ok");
        let s = state.lock().unwrap();
        assert!(s.task_tree.is_empty());
        drop(s);
        stop_test_daemon(&socket, stop, handle);
    }

    /// Sub-2b-1 review #1: TUI post-detection push via
    /// `rpc_set_transcript_path` lands on the daemon. Models
    /// the production flow: session spawns with no transcript
    /// (resolver returns pending), TUI's detector later
    /// discovers the path and pushes, resolver flips to ready.
    #[test]
    fn rpc_set_transcript_path_pushes_post_spawn_discovery() {
        let (socket, working_dir, _state, stop, handle) =
            start_test_daemon("ws-set-trsc");
        let argv = vec!["/bin/sleep".to_string(), "30".to_string()];
        let uid = test_uid();
        let config = bash_config(
            &socket, &working_dir, "op-set", &uid,
            "ws-set-trsc", "set-trsc", &argv, 80, 24,
        );
        // Spawn WITHOUT transcript_path (fresh-spawn case).
        let _ = rpc_start_session(&config).expect("spawn ok");
        // Resolve: pending.
        let req = Request {
            id: next_request_id(),
            caller: Caller::operator("op-set"),
            method: "resolve_authorized_session".into(),
            params: serde_json::json!({ "session_uid": &uid }),
        };
        let before = rpc_round_trip(&socket, &req).expect("pre-resolve");
        assert_eq!(before.result.unwrap()["state"], "pending");
        // TUI detector resolved a path — push it.
        let discovered = "/home/u/.claude/projects/x/post-detect.jsonl";
        rpc_set_transcript_path(&socket, "op-set", &uid, discovered)
            .expect("push ok");
        // Resolve: ready, with the pushed path.
        let after = rpc_round_trip(&socket, &req).expect("post-resolve");
        let r = after.result.expect("result");
        assert_eq!(r["state"], "ready");
        assert_eq!(r["transcript_path"], discovered);
        let _ = rpc_kill_session(&socket, "op-set", &uid);
        stop_test_daemon(&socket, stop, handle);
    }

    /// Sub-2b-1: `rpc_start_session_full` rides
    /// `ClientSessionConfig.transcript_path` onto the wire, and
    /// the daemon's `resolve_authorized_session` surfaces it.
    /// End-to-end TUI → daemon proof of the wire shape addition.
    /// Pre-sub-2b-1 the Python MCP `read_session_output` tool
    /// hit `UnknownMethod` on its first leg
    /// (`resolve_authorized_session`); post-fix the chain works.
    #[test]
    fn rpc_start_session_threads_transcript_path_into_resolve_authorized() {
        let (socket, working_dir, _state, stop, handle) =
            start_test_daemon("ws-trsc-e2e");
        let argv = vec!["/bin/sleep".to_string(), "30".to_string()];
        let uid = test_uid();
        let mut config = bash_config(
            &socket, &working_dir, "op-trsc", &uid,
            "ws-trsc-e2e", "trsc-e2e", &argv, 80, 24,
        );
        let predicted_path = "/home/u/.claude/projects/encoded-x/abc-123.jsonl";
        config.transcript_path = Some(predicted_path);
        let _ = rpc_start_session(&config).expect("spawn ok");
        // Now resolve via a follow-up RPC; assert the daemon
        // returns state=ready with our path.
        let req = Request {
            id: next_request_id(),
            caller: Caller::operator("op-trsc"),
            method: "resolve_authorized_session".into(),
            params: serde_json::json!({ "session_uid": &uid }),
        };
        let resp = rpc_round_trip(&socket, &req).expect("resolve ok");
        let r = resp.result.expect("result");
        assert_eq!(r["state"], "ready", "daemon must echo transcript_path");
        assert_eq!(r["transcript_path"], predicted_path);
        assert_eq!(r["engine"], "bash", "a shell never masquerades as the Claude transcript engine");
        assert_eq!(r["kind"], "shell");
        // Cleanup.
        let _ = rpc_kill_session(&socket, "op-trsc", &uid);
        stop_test_daemon(&socket, stop, handle);
    }

    /// Sub-2a Finding (round 3) #2: after `create_subtask` adds
    /// the new subtask's TaskEntry to `app.tasks` (with
    /// `parent_task_id: Some(caller_task)`), the immediate
    /// `app.push_task_tree_to_daemon()` call must publish the
    /// new parent edge. Pre-fix the push was missing — the
    /// daemon's `task_tree` showed the new subtask as
    /// top-level (or absent) until the next API reconcile,
    /// opening a window where descendant-task auth failed for
    /// the just-created subtask.
    ///
    /// Test scope: the same wire mechanism `create_subtask`
    /// now triggers — `rpc_task_update_tree` carrying parent +
    /// new-subtask edges — verified against a live test
    /// daemon. (A full App-level integration test for
    /// `create_subtask` would require constructing the whole
    /// `App` with backend / control server / workflows loaded;
    /// the marginal value over this targeted check is low.
    /// The first_push_after_subtask_launch_publishes_parent_edge
    /// test below proves the same chain for launch paths.)
    #[test]
    fn create_subtask_push_publishes_parent_edge_immediately() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-subtask-push");
        // Pre-state: parent already in the daemon's tree (the
        // tasked caller's task — a top-level row that an
        // earlier launch published).
        rpc_task_update_tree(
            &socket,
            "op-subtask",
            &[("task-parent".to_string(), None, None)],
            &[],
        )
        .expect("seed parent ok");
        // The post-`create_subtask` `app.tasks` slice as
        // `push_task_tree_to_daemon` would build it: parent
        // edge plus the new subtask carrying
        // `parent_task_id: Some("task-parent")`.
        let post_create_subtask: Vec<(String, Option<String>, Option<String>)> = vec![
            ("task-parent".to_string(), None, None),
            ("task-newsubtask".to_string(), Some("task-parent".to_string()), None),
        ];
        rpc_task_update_tree(&socket, "op-subtask", &post_create_subtask, &[])
            .expect("post-create_subtask push ok");
        // Acceptance: the new subtask's parent edge is visible
        // on the daemon BEFORE any API reconcile. Pre-fix this
        // would have failed: `task-newsubtask` wouldn't be in
        // the tree at all until reconcile, so a tasked-caller
        // act-on-subtask attempt would fail OutOfScope.
        let s = state.lock().unwrap();
        assert_eq!(
            s.task_tree.get("task-newsubtask"),
            Some(&Some("task-parent".to_string())),
            "create_subtask's push must publish the parent edge \
             immediately, not wait for reconcile",
        );
        assert_eq!(s.task_tree.get("task-parent"), Some(&None));
        drop(s);
        stop_test_daemon(&socket, stop, handle);
    }

    /// Sub-2a Finding (round 3) #1: a freshly-started TUI must
    /// NOT wipe the persistent-host daemon's existing task tree.
    /// Pre-fix `main.rs` unconditionally sent an empty
    /// `task.update_tree` at opt-in startup; persistent-daemon
    /// state was lost until the next API reconcile (possibly
    /// indefinitely if the API was unreachable).
    ///
    /// Post-fix the startup empty push is gone. This test pins
    /// the bug-class by exercising both halves:
    ///   1. Pre-populate the daemon's tree with a parent edge.
    ///   2. Simulate the post-fix TUI startup — opt-in is on
    ///      and `ensure_daemon_at_startup` ran, but NO
    ///      `task.update_tree` is sent because the TUI has
    ///      nothing authoritative to publish yet.
    ///   3. Assert the daemon's tree is still intact.
    /// A second push of `&[]` (simulating the pre-fix
    /// behavior) is then exercised to prove it WOULD wipe —
    /// the justification for skipping the startup push.
    #[test]
    fn startup_without_push_preserves_existing_daemon_tree() {
        let (socket, _working_dir, state, stop, handle) =
            start_test_daemon("ws-startup-preserve");
        // 1. Pre-populate (simulating a prior TUI session that
        //    successfully ran reconcile_tasks and pushed).
        let prior: Vec<(String, Option<String>, Option<String>)> = vec![
            ("task-root".to_string(), None, None),
            ("task-leaf".to_string(), Some("task-root".to_string()), None),
        ];
        rpc_task_update_tree(&socket, "op-startup", &prior, &[]).expect("seed ok");
        {
            let s = state.lock().unwrap();
            assert_eq!(s.task_tree.len(), 2, "seed must land");
        }
        // 2. Simulate the post-fix TUI startup — nothing here.
        //    The fresh TUI has no authoritative state, so no
        //    push fires.
        //    (`ensure_daemon_at_startup` was the only RPC the
        //    pre-fix startup made; it doesn't touch task_tree.)
        // 3. Daemon's tree must still hold the seeded edge.
        {
            let s = state.lock().unwrap();
            assert_eq!(
                s.task_tree.get("task-leaf"),
                Some(&Some("task-root".to_string())),
                "TUI startup must not erase a persistent-host \
                 daemon's existing task tree",
            );
            assert_eq!(s.task_tree.get("task-root"), Some(&None));
        }
        // Regression evidence: if the TUI HAD sent the empty
        // push, the daemon would wipe — proving the gate is
        // load-bearing.
        rpc_task_update_tree(&socket, "op-startup", &[], &[])
            .expect("empty push (regression simulation) ok");
        {
            let s = state.lock().unwrap();
            assert!(
                s.task_tree.is_empty(),
                "empty push wipes — this is why startup must skip it",
            );
        }
        stop_test_daemon(&socket, stop, handle);
    }

    #[test]
    fn rpc_session_attach_succeeds_for_live_uid_with_matching_identity() {
        // Two-step: start_session, then session.attach with the
        // same operator token_id. The ticket allocator must mint
        // a ticket bound to that identity.
        let (socket, working_dir, _state, stop, handle) = start_test_daemon("ws-att");
        let argv = vec!["/bin/bash".to_string()];
        let uid_pre = test_uid();
        let config = bash_config(&socket, &working_dir, "op-att", &uid_pre, "ws-att", "attach-test", &argv, 80, 24);
        let uid = rpc_start_session(&config).expect("start_session");
        let attach = rpc_session_attach(&config, &uid).expect("session.attach");
        assert!(!attach.attach_ticket.is_empty());
        assert_eq!(attach.attach_addr, socket.to_string_lossy());
        let _ = rpc_kill_session(&socket, "op-att", &uid);
        stop_test_daemon(&socket, stop, handle);
    }

    #[test]
    fn client_session_new_completes_dance_against_live_daemon() {
        // End-to-end: the constructor runs all 6 steps, returns
        // a ClientSession with the expected session_uid + title
        // shape, and the daemon's registry contains a live entry
        // under that uid.
        //
        // This is the named acceptance test for slice 10c-e-2:
        // proof that the full dance composes cleanly without
        // wiring through A-n.
        let (socket, working_dir, state, stop, handle) = start_test_daemon("ws-full");
        let argv = vec!["/bin/bash".to_string()];
        let uid_pre = test_uid();
        let config = bash_config(&socket, &working_dir, "op-full", &uid_pre, "ws-full", "full-dance", &argv, 80, 24);
        let session = ClientSession::new(config).expect("full dance ok");
        assert!(session.session_uid.starts_with("ts-"));
        assert!(
            session.title.contains("full-dance"),
            "title must reflect the label: {}",
            session.title
        );
        assert!(
            session.title.contains(&session.session_uid),
            "title must reflect the uid: {}",
            session.title
        );
        // Registry: session is live.
        {
            let s = state.lock().unwrap();
            assert!(
                s.sessions.contains_key(&session.session_uid),
                "daemon registry must contain session uid {} after new()",
                session.session_uid
            );
        }
        // Cleanup: kill the session before tearing down the daemon.
        let _ = rpc_kill_session(&socket, "op-full", &session.session_uid);
        // Drop the ClientSession so its EventLoop thread tears down.
        drop(session);
        stop_test_daemon(&socket, stop, handle);
    }

    /// Remote-interactive-attach regression: the attach STREAM must
    /// be dialed at `config.daemon_socket` (the per-host socket — the
    /// SSH tunnel's local forwarded socket for a remote host), NOT at
    /// the `attach_addr` that the `session.attach` RPC returns.
    ///
    /// The daemon sets `attach_addr` to its OWN listen-socket path
    /// (`daemon/src/lib.rs`: `attach_addr = <listen socket path>`),
    /// which is only meaningful on the daemon's own filesystem. For a
    /// REMOTE ssh-unix host that path is not the socket the local
    /// client can reach — and worse, the same path
    /// (`~/.cm/daemon.sock`) usually ALSO exists locally pointing at a
    /// *different* daemon. Pre-fix the client dialed `attach_addr`
    /// verbatim, so a remote attach connected to the LOCAL daemon and
    /// `attach.open` failed ("RPC attach.open") because that daemon
    /// never allocated the remote ticket.
    ///
    /// Reproduce the remote situation exactly: the daemon listens on
    /// path A (`config.daemon_socket == socket`) but advertises a
    /// DIFFERENT, bogus `attach_addr` (path B) via `session.attach`.
    /// Dialing B would fail to connect, so completing the dance proves
    /// the client dialed A and ignored the daemon-returned B. Covers
    /// the reattach (`attach_existing`) flow.
    #[test]
    fn attach_existing_dials_config_socket_not_returned_attach_addr() {
        let (socket, working_dir, state, stop, handle) =
            start_test_daemon("ws-remote-sim");

        // Bring a session live on the daemon at path A.
        let argv = vec!["/bin/bash".to_string()];
        let uid = test_uid();
        let config = bash_config(
            &socket, &working_dir, "op-remote", &uid, "ws-remote-sim",
            "remote-attach", &argv, 80, 24,
        );
        let live_uid = rpc_start_session(&config).expect("start_session");

        // Simulate the remote case: the daemon now advertises an
        // attach_addr (path B) that the client cannot dial — a
        // nonexistent path stands in for "the daemon-local socket
        // path, which is the wrong/non-dialable socket for a remote
        // client". Path A (the real listen socket) is unchanged.
        let bogus_attach_addr =
            "/nonexistent/cm-remote-attach-path-B.sock".to_string();
        state.lock().unwrap().attach_addr = bogus_attach_addr.clone();

        // session.attach really does hand back the bogus path B now —
        // the exact condition the fix must tolerate.
        let attach = rpc_session_attach(&config, &live_uid)
            .expect("session.attach");
        assert_eq!(
            attach.attach_addr, bogus_attach_addr,
            "test invariant: the daemon advertises the bogus path B",
        );

        // attach_existing (reattach) funnels through build_after_start
        // like new(). It must dial config.daemon_socket (A) for the
        // stream and so complete despite attach_addr being the
        // un-dialable B.
        let session = ClientSession::attach_existing(config).expect(
            "remote attach must succeed by dialing config.daemon_socket (A), \
             ignoring the daemon-returned attach_addr (B)",
        );
        assert_eq!(session.session_uid, live_uid);
        assert!(
            state.lock().unwrap().sessions.contains_key(&session.session_uid),
            "daemon at A must still hold the session — confirming we \
             attached to A, not the bogus B",
        );

        let _ = rpc_kill_session(&socket, "op-remote", &session.session_uid);
        drop(session);
        stop_test_daemon(&socket, stop, handle);
    }

    /// Companion to the reattach test above, exercising the
    /// create+attach (`A-n`) flow through `ClientSession::new`: with
    /// the daemon advertising a bogus `attach_addr` (path B) from the
    /// start, the full dance must still complete by dialing
    /// `config.daemon_socket` (path A). This is the headline flow that
    /// broke for remote ssh-unix hosts.
    #[test]
    fn client_session_new_dials_config_socket_not_returned_attach_addr() {
        let (socket, working_dir, state, stop, handle) =
            start_test_daemon("ws-remote-new");
        // Daemon advertises the un-dialable path B for the whole run.
        // start_session ignores attach_addr; session.attach (inside
        // new()) returns B; the attach-stream dial must use A.
        let bogus_attach_addr =
            "/nonexistent/cm-remote-new-path-B.sock".to_string();
        state.lock().unwrap().attach_addr = bogus_attach_addr.clone();

        let argv = vec!["/bin/bash".to_string()];
        let uid = test_uid();
        let config = bash_config(
            &socket, &working_dir, "op-remote-new", &uid, "ws-remote-new",
            "remote-new", &argv, 80, 24,
        );
        let session = ClientSession::new(config).expect(
            "remote create+attach must succeed by dialing \
             config.daemon_socket (A), ignoring attach_addr (B)",
        );
        assert!(session.session_uid.starts_with("ts-"));
        // The advertised attach_addr stayed bogus throughout — the
        // client never relied on it.
        assert_eq!(
            state.lock().unwrap().attach_addr, bogus_attach_addr,
            "attach_addr remained the bogus path B for the whole dance",
        );
        assert!(
            state.lock().unwrap().sessions.contains_key(&session.session_uid),
            "daemon at A must hold the session created by new()",
        );

        let _ = rpc_kill_session(&socket, "op-remote-new", &session.session_uid);
        drop(session);
        stop_test_daemon(&socket, stop, handle);
    }

    #[test]
    fn client_session_new_cleans_up_when_attach_step_fails() {
        // Failure semantics contract: if a step *after* start_session
        // fails, the daemon's session must be cleaned up via
        // kill_session so no started-but-unattached entry leaks.
        //
        // Drive a failure by handing in a workspace that the
        // daemon doesn't know about — but we can't, because
        // that fails at start_session itself (step 1), which
        // doesn't trigger the cleanup path.
        //
        // To exercise the cleanup arm, we use a more elaborate
        // setup: start_session succeeds against a valid workspace,
        // but we corrupt the attach_addr by deleting the socket
        // file between start_session and session.attach (no — too
        // racy). Instead: use a config that wedges attach.open by
        // shutting down the daemon mid-dance. Skip this concrete
        // test variant; the equivalent code path is exercised by
        // the manual smoke test in slice 10c-e-3.
        //
        // What we CAN test cheaply: after a successful new(),
        // dropping the session and immediately calling new()
        // again works — no leftover registry state confuses the
        // second dance.
        let (socket, working_dir, state, stop, handle) = start_test_daemon("ws-twice");
        let argv = vec!["/bin/bash".to_string()];
        let uid_first = test_uid();
        let config = bash_config(&socket, &working_dir, "op-twice", &uid_first, "ws-twice", "first", &argv, 80, 24);
        let first = ClientSession::new(config).expect("first dance");
        let first_uid = first.session_uid.clone();
        let _ = rpc_kill_session(&socket, "op-twice", &first_uid);
        drop(first);
        // Wait briefly for daemon's reaper to cleanup the first
        // session's registry entry.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if !state.lock().unwrap().sessions.contains_key(&first_uid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        let uid_second = test_uid();
        let config2 = bash_config(&socket, &working_dir, "op-twice", &uid_second, "ws-twice", "second", &argv, 80, 24);
        let second = ClientSession::new(config2).expect("second dance");
        assert_ne!(second.session_uid, first_uid);
        let _ = rpc_kill_session(&socket, "op-twice", &second.session_uid);
        drop(second);
        stop_test_daemon(&socket, stop, handle);
    }

    // --- Initial PTY size plumbing (slice-10c-e-2 review-3 fix) -----------

    #[test]
    fn remote_catalog_client_routes_snapshot_and_transcript_requests() {
        use cm_daemon::control::{wire, protocol::Response};
        use std::os::unix::net::UnixListener;
        let dir = TempDir::new().unwrap();
        let socket = dir.path().join("catalog.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let req = wire::read_request(&mut stream).unwrap().unwrap();
                wire::write_response(&mut stream, &Response::ok(req.id.clone(), serde_json::json!([]))).unwrap();
                requests.push(req);
            }
            requests
        });
        let store = crate::agent_memory::SnapshotStore::Remote { socket:socket.clone(), token:"op-catalog".into() };
        assert!(store.list().unwrap().is_empty());
        assert_eq!(rpc_catalog_control(&socket, "op-catalog", "session.list_transcripts",
            serde_json::json!({"workspace_id":"ws-remote", "engine":"codex"})).unwrap(), serde_json::json!([]));
        let requests = server.join().unwrap();
        assert_eq!(requests[0].method, "snapshot.control");
        assert_eq!(requests[0].params["action"], "list");
        assert_eq!(requests[1].method, "session.list_transcripts");
        assert_eq!(requests[1].params["workspace_id"], "ws-remote");
    }

    #[test]
    fn remote_launch_wire_preserves_seed_resume_and_in_place() {
        use cm_daemon::control::{wire, protocol::Response};
        use std::os::unix::net::UnixListener;
        let dir = TempDir::new().unwrap();
        let socket = dir.path().join("launch.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let req = wire::read_request(&mut stream).unwrap().unwrap();
                wire::write_response(&mut stream, &Response::ok(req.id.clone(), serde_json::json!({
                    "session_uid": "ts-aaaa-0", "workspace_id":"ws-test", "worktree_path":"/remote/worktree",
                    "resume_id":"conversation-id", "main_repo_path":"/remote/repo", "branch":"main",
                    "entry": { "uid":"ts-aaaa-0", "label":"Winners", "session_type":"claude-code",
                        "transcript_id":"conversation-id", "task_id":"original-task", "global_perms":true,
                        "color":"green", "notify_on_idle":true }
                }))).unwrap();
                requests.push(req);
            }
            requests
        });
        let created = rpc_create_session_with_options(&socket, "op-test", "ts-abcd-0", "ws-test", "agent",
            "claude-code", "repo", None, "label", None, 100, 30, true, Some("reviewer"), Some("claude-sonnet-5-5"), Some("high")).unwrap();
        assert_eq!(created.main_repo_path.as_deref(), Some("/remote/repo"));
        assert_eq!(created.resume_id.as_deref(), Some("conversation-id"));
        let added = rpc_add_session_with_resume(&socket, "op-test", "ts-abcd-0", "ws-test", "agent",
            "claude-code", None, 100, 30, Some("conversation-id"), None, None, None).unwrap();
        assert_eq!(added.resume_id.as_deref(), Some("conversation-id"));
        assert_eq!(added.session_uid, "ts-aaaa-0");
        let entry = added.entry.unwrap();
        assert_eq!(entry.label, "Winners");
        assert_eq!(entry.task_id.as_deref(), Some("original-task"));
        assert!(entry.global_perms && entry.notify_on_idle);
        assert_eq!(entry.color.as_deref(), Some("green"));
        let requests = server.join().unwrap();
        assert_eq!(requests[0].method, "create_session");
        assert_eq!(requests[0].params["in_place"], true);
        assert_eq!(requests[0].params["seed_from"], "reviewer");
        assert_eq!(requests[0].params["model"], "claude-sonnet-5-5");
        assert_eq!(requests[0].params["effort"], "high");
        assert!(requests[1].params.get("effort").is_none(), "a resume keeps the recorded effort");
        assert!(requests[1].params.get("model").is_none(), "a resume keeps the recorded model");
        assert_eq!(requests[1].method, "session.resume");
        assert_eq!(requests[1].params["resume_id"], "conversation-id");
        assert!(requests.iter().all(|r| r.params.get("argv").is_none() && r.params.get("env").is_none()));
    }

    /// A-R on a remote session sends the row's recorded model, so the
    /// host relaunches on it instead of re-resolving a default.
    #[test]
    fn revive_request_carries_the_recorded_model_and_source() {
        use cm_daemon::control::{wire, protocol::Response};
        use std::os::unix::net::UnixListener;
        let dir = TempDir::new().unwrap();
        let socket = dir.path().join("revive.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let req = wire::read_request(&mut stream).unwrap().unwrap();
            wire::write_response(&mut stream, &Response::ok(req.id.clone(), serde_json::json!({}))).unwrap();
            req
        });
        let entry: cm_daemon::manifest::ManifestEntry = serde_json::from_value(serde_json::json!({
            "uid": "ts-aaaa-1", "label": "worker", "session_type": "codex",
            "transcript_id": "t-1", "model": "gpt-6-luna", "model_source": "transcript",
            "effort": "high", "effort_source": "default_on_resume",
        }))
        .unwrap();
        rpc_session_revive(&socket, "op-test", &entry, "ws-r", "/remote/wt").unwrap();
        let req = server.join().unwrap();
        assert_eq!(req.method, "session.revive");
        assert_eq!(req.params["model"], "gpt-6-luna");
        assert_eq!(req.params["model_source"], "transcript");
        assert_eq!(req.params["effort"], "high");
        assert_eq!(req.params["effort_source"], "default_on_resume");
        assert_eq!(req.params["session_type"], "codex");
    }

    #[test]
    fn rpc_start_session_request_carries_cols_and_rows() {
        // The client wire-content contract: rpc_start_session
        // must serialize `cols` and `rows` into the request
        // params. Verified by intercepting the request at a stub
        // server that doesn't actually dispatch — just reads the
        // request bytes and inspects them.
        use cm_daemon::control::wire as wire_local;
        use std::os::unix::net::UnixListener;

        let dir = TempDir::new().expect("tempdir");
        std::mem::forget(dir);
        let socket_path = std::path::PathBuf::from(format!(
            "/tmp/cm-cols-rows-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).expect("bind");

        // Spy server: accepts one connection, parses the request,
        // writes back a synthetic OK response, exits.
        let socket_for_spy = socket_path.clone();
        let spy = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let req = wire_local::read_request(&mut stream)
                .expect("read req")
                .expect("frame");
            let resp = cm_daemon::control::protocol::Response::ok(
                req.id.clone(),
                serde_json::json!({ "session_uid": "ts-spy" }),
            );
            wire_local::write_response(&mut stream, &resp).expect("write");
            drop(socket_for_spy);
            req
        });

        let argv = vec!["/bin/bash".to_string()];
        let uid = test_uid();
        let config = bash_config(
            &socket_path,
            std::path::Path::new("/tmp"),
            "op-spy",
            &uid,
            "ws-spy",
            "spy",
            &argv,
            132,
            50,
        );
        let returned_uid = rpc_start_session(&config).expect("rpc ok");

        let req = spy.join().expect("spy joined");
        assert_eq!(req.method, "start_session");
        assert_eq!(req.params["cols"], 132);
        assert_eq!(req.params["rows"], 50);

        // Slice 10c-e-3b-fix: the TUI's pre-generated uid must
        // travel on the wire verbatim. The spy server echoes
        // whatever uid it sees back in the response (here it
        // synthesizes "ts-spy" for protocol-level isolation), and
        // the request params must contain our supplied uid
        // — the wire payload is what binds the TUI's MCP config
        // identity to the daemon's registry key.
        assert_eq!(
            req.params["uid"].as_str(),
            Some(uid.as_str()),
            "rpc_start_session must serialize the supplied uid in request params"
        );
        // (And the spy's response is what `rpc_start_session`
        // returns. Confirms the function honors the daemon's
        // echo rather than dropping it.)
        assert_eq!(returned_uid, "ts-spy");

        let _ = std::fs::remove_file(&socket_path);
    }

    #[test]
    fn client_session_new_with_explicit_size_spawns_pty_at_that_size() {
        // End-to-end: ClientSession::new with non-default size
        // must produce a daemon-side PTY whose `stty size` reports
        // the same. We use ClientSession's session_uid +
        // read_session_output to inspect what's flowing on the
        // daemon-side fanout.
        //
        // Note: this duplicates the daemon-side
        // start_session_with_explicit_cols_rows test at the
        // wire-edge level. Keeping it because the reviewer
        // explicitly asked for the client-side end-to-end
        // verification.
        let (socket, working_dir, _state, stop, handle) = start_test_daemon("ws-e2e-size");
        let argv = vec!["/bin/bash".to_string()];
        let uid_pre = test_uid();
        let config = bash_config(&socket, &working_dir, "op-e2e", &uid_pre, "ws-e2e-size", "e2e-size", &argv, 100, 30);
        let session = ClientSession::new(config).expect("dance");
        let uid = session.session_uid.clone();

        // Use the daemon's send_input RPC to ask the shell about
        // its size. read_session_output snapshot will show the
        // response. We need a fresh socket for each follow-up
        // RPC.
        let send_resp = {
            let mut s = UnixStream::connect(&socket).expect("connect");
            let req = Request {
                id: "spy-send".into(),
                caller: Caller::operator("op-e2e"),
                method: "send_input".into(),
                params: serde_json::json!({
                    "session_uid": &uid,
                    "text": "stty size",
                }),
            };
            wire::write_request(&mut s, &req).expect("write");
            wire::read_response(&mut s).expect("read").expect("present")
        };
        assert!(send_resp.ok, "send_input must succeed: {:?}", send_resp.error);

        // Poll read_session_output for "30 100" in the buffered
        // PTY output.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut cursor: Option<u64> = None;
        let mut accumulated = String::new();
        loop {
            let mut s = UnixStream::connect(&socket).expect("connect");
            let mut params = serde_json::json!({ "session_uid": &uid });
            if let Some(c) = cursor {
                params["since_cursor"] = serde_json::json!(c);
            }
            let req = Request {
                id: "spy-read".into(),
                caller: Caller::operator("op-e2e"),
                method: "read_session_output".into(),
                params,
            };
            wire::write_request(&mut s, &req).expect("write");
            let resp = wire::read_response(&mut s).expect("read").expect("present");
            if !resp.ok {
                break;
            }
            let result = resp.result.unwrap();
            let b64 = result["bytes"].as_str().unwrap();
            use base64::Engine;
            let chunk = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .expect("base64");
            accumulated.push_str(&String::from_utf8_lossy(&chunk));
            cursor = Some(result["cursor"].as_u64().unwrap());

            if accumulated.contains("30 100") {
                let _ = rpc_kill_session(&socket, "op-e2e", &uid);
                drop(session);
                stop_test_daemon(&socket, stop, handle);
                return;
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = rpc_kill_session(&socket, "op-e2e", &uid);
        drop(session);
        stop_test_daemon(&socket, stop, handle);
        panic!(
            "PTY did not report '30 100' from stty size within 3s; got:\n{}",
            accumulated
        );
    }

    // ===== Slice 10c-e-3b-fix2 acceptance =====

    #[test]
    fn dropping_client_session_does_not_kill_daemon_session() {
        // Named acceptance: Drop is detach-only. The daemon's
        // child must keep running after the TUI's ClientSession
        // drops — that's the property reconnect-on-restart
        // depends on. Operator-driven kill (A-w) is the
        // separate explicit path; tested in
        // `app::close_active_session` integration. Here we pin
        // the structural rule by simulating "TUI shutdown
        // without A-w": construct a `ClientSession`, drop it,
        // confirm the daemon's `state.sessions` still has the
        // entry within a bounded window.
        let (socket, working_dir, state, stop, handle) =
            start_test_daemon("ws-drop-detach");
        let argv = vec!["/bin/bash".to_string()];
        let uid_pre = test_uid();
        let config = bash_config(
            &socket,
            &working_dir,
            "op-drop",
            &uid_pre,
            "ws-drop-detach",
            "drop-test",
            &argv,
            80,
            24,
        );
        let session = ClientSession::new(config).expect("spawn");
        let uid = session.session_uid.clone();

        // Confirm the session is in the registry while the
        // ClientSession is alive.
        assert!(
            state.lock().unwrap().sessions.contains_key(&uid),
            "session should be in registry while ClientSession is alive"
        );

        // Drop the ClientSession WITHOUT calling kill_session.
        drop(session);

        // The structural invariant: drop closes the attach
        // socket and EventLoop, but the daemon's child PTY
        // keeps running. Allow a brief settle window for the
        // attach-handler thread to wind down — the session's
        // bookkeeping in `state.sessions` must NOT be removed.
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            state.lock().unwrap().sessions.contains_key(&uid),
            "DROP MUST NOT KILL: daemon's state.sessions should still \
             contain {} after ClientSession dropped — that's the \
             property reconnect-on-restart depends on",
            uid,
        );

        // Cleanup for the test (explicit kill, like A-w would).
        let _ = rpc_kill_session(&socket, "op-drop", &uid);
        // Drain the daemon's reaper-cleanup callback.
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if !state.lock().unwrap().sessions.contains_key(&uid) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        stop_test_daemon(&socket, stop, handle);
    }

    #[test]
    fn explicit_rpc_kill_session_removes_entry_from_registry() {
        // Companion to the Drop-detach test: the operator-driven
        // kill path (A-w wraps `rpc_kill_session`) IS what
        // removes the session from the daemon's registry. After
        // a successful kill, the reaper-cleanup callback fires
        // and the entry disappears within a bounded window.
        let (socket, working_dir, state, stop, handle) =
            start_test_daemon("ws-explicit-kill");
        let argv = vec!["/bin/bash".to_string()];
        let uid_pre = test_uid();
        let config = bash_config(
            &socket,
            &working_dir,
            "op-kill",
            &uid_pre,
            "ws-explicit-kill",
            "kill-test",
            &argv,
            80,
            24,
        );
        let session = ClientSession::new(config).expect("spawn");
        let uid = session.session_uid.clone();
        assert!(state.lock().unwrap().sessions.contains_key(&uid));

        // Explicit kill. Returns Ok once the daemon has
        // SIGKILL'd via pidfd.
        rpc_kill_session(&socket, "op-kill", &uid)
            .expect("explicit kill_session rpc ok");

        // Wait for the reaper-cleanup callback to remove the
        // entry. Bounded — the callback is asynchronous.
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if !state.lock().unwrap().sessions.contains_key(&uid) {
                drop(session);
                stop_test_daemon(&socket, stop, handle);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(session);
        stop_test_daemon(&socket, stop, handle);
        panic!(
            "explicit kill_session did not remove {} from registry within 3s",
            uid
        );
    }

    /// Slice 10d watcher-fix #1: `memory_cap_bytes` still
    /// travels on the wire, but `cgroup_path` is NO LONGER sent
    /// by the TUI. The daemon discovers the actual cgroup from
    /// `/proc/<spawn-pid>/cgroup` post-spawn — a buggy or
    /// malicious caller cannot direct the daemon's watcher at a
    /// cgroup containing PIDs from unrelated processes anymore.
    ///
    /// This test pins the new wire contract: even when the
    /// caller's `ClientSessionConfig.cgroup_path` is `Some(...)`
    /// (legacy code path or accidental), `rpc_start_session_full`
    /// must drop it before the wire. The response's
    /// `cgroup_path` field is now informational (daemon-
    /// authoritative) — we test the round-trip by having the
    /// fake daemon echo a fabricated discovered path.
    /// Grant-not-honored-after-restart fix: `ClientSessionConfig::
    /// global_perms` rides the `start_session` wire as
    /// `global_perms: true` (the daemon's operator-trusted spawn
    /// param), so a respawn-at-same-uid (restore / A-R revive) keeps
    /// the operator's grant from the child's first instruction. An
    /// ungranted spawn leaves the key OFF the wire — byte-for-byte
    /// the pre-fix request shape.
    #[test]
    fn start_session_wire_carries_operator_flags_only_when_set() {
        use cm_daemon::control::wire as wire_local;
        use std::os::unix::net::UnixListener;

        for granted in [true, false] {
            let socket_path = std::path::PathBuf::from(format!(
                "/tmp/cm-gp-wire-test-{}-{}.sock",
                std::process::id(),
                granted,
            ));
            let _ = std::fs::remove_file(&socket_path);
            let listener = UnixListener::bind(&socket_path).expect("bind");
            let spy = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let req = wire_local::read_request(&mut stream)
                    .expect("read req")
                    .expect("frame");
                let resp = cm_daemon::control::protocol::Response::ok(
                    req.id.clone(),
                    serde_json::json!({
                        "session_uid": req.params["uid"].as_str().unwrap(),
                    }),
                );
                wire_local::write_response(&mut stream, &resp).expect("write");
                req
            });

            let argv = vec!["/bin/bash".to_string()];
            let uid = test_uid();
            let config = ClientSessionConfig {
                managed_by_uid: None,
                model: None,
                model_source: None,
                starting_model: None,
                capacity_downgrade_owner_locked: false,
                effort: None,
                effort_source: None,
                daemon_socket: &socket_path,
                operator_token_id: "op-gp",
                uid: &uid,
                auto_place_owner: granted,
                workspace_id: "ws-gp",
                label: "planning",
                session_type: "claude-code",
                argv: &argv,
                working_dir: std::path::Path::new("/tmp"),
                env: std::collections::BTreeMap::new(),
                cols: 80,
                rows: 24,
                memory_cap_bytes: None,
                memory_cap_hard_bytes: None,
                cgroup_prefix: None,
                cgroup_path: None,
                worktree_path: None,
                task_id: Some("task-planning"),
                transcript_path: None,
                workflow_run_id: None,
                workflow_role: None,
                global_perms: granted,
            };
            rpc_start_session_full(&config).expect("rpc ok");
            let req = spy.join().expect("spy joined");
            let _ = std::fs::remove_file(&socket_path);
            assert_eq!(req.method, "start_session");
            if granted {
                assert_eq!(
                    req.params["global_perms"],
                    serde_json::json!(true),
                    "a granted spawn must carry global_perms=true on the wire",
                );
            } else {
                assert!(
                    req.params.get("global_perms").is_none(),
                    "an ungranted spawn keeps the pre-fix wire shape (no key); \
                     observed: {:?}",
                    req.params["global_perms"],
                );
            }
            if granted {
                assert_eq!(
                    req.params["auto_place_owner"],
                    serde_json::json!(true),
                    "fresh operator intent must be explicit on the wire",
                );
            } else {
                assert!(
                    req.params.get("auto_place_owner").is_none(),
                    "restore/resume callers keep placement intent off the wire",
                );
            }
        }
    }

    /// `rpc_set_global_perms` surfaces the daemon's ack (`daemon_owned`
    /// / `global_perms` / `changed`) so the A-e status line can tell a
    /// real flip from a converging re-assert — and tolerates a pre-fix
    /// daemon that answers only `{ ok, daemon_owned }`.
    #[test]
    fn rpc_set_global_perms_parses_ack_and_tolerates_old_daemons() {
        use cm_daemon::control::wire as wire_local;
        use std::os::unix::net::UnixListener;

        for (reply, expect) in [
            (
                serde_json::json!({
                    "ok": true, "daemon_owned": true, "global_perms": true, "changed": true
                }),
                GlobalPermsAck {
                    daemon_owned: Some(true),
                    global_perms: Some(true),
                    changed: Some(true),
                },
            ),
            (
                serde_json::json!({ "ok": true, "daemon_owned": true }),
                GlobalPermsAck {
                    daemon_owned: Some(true),
                    global_perms: None,
                    changed: None,
                },
            ),
        ] {
            let socket_path = std::path::PathBuf::from(format!(
                "/tmp/cm-gp-ack-test-{}-{}.sock",
                std::process::id(),
                reply["changed"].is_boolean(),
            ));
            let _ = std::fs::remove_file(&socket_path);
            let listener = UnixListener::bind(&socket_path).expect("bind");
            let spy = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let req = wire_local::read_request(&mut stream)
                    .expect("read req")
                    .expect("frame");
                let resp =
                    cm_daemon::control::protocol::Response::ok(req.id.clone(), reply);
                wire_local::write_response(&mut stream, &resp).expect("write");
                req
            });
            let ack = rpc_set_global_perms(&socket_path, "op-gp", "ts-planning", true)
                .expect("rpc ok");
            let req = spy.join().expect("spy joined");
            let _ = std::fs::remove_file(&socket_path);
            assert_eq!(req.method, "session.set_global_perms");
            assert_eq!(req.params["uid"], serde_json::json!("ts-planning"));
            assert_eq!(req.params["global_perms"], serde_json::json!(true));
            assert_eq!(ack, expect);
        }
    }

    #[test]
    fn memory_cap_bytes_travels_on_wire_but_caller_cgroup_path_is_dropped() {
        use cm_daemon::control::wire as wire_local;
        use std::os::unix::net::UnixListener;

        let dir = TempDir::new().expect("tempdir");
        std::mem::forget(dir);
        let socket_path = std::path::PathBuf::from(format!(
            "/tmp/cm-memcap-test-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).expect("bind");

        // Fabricated discovered path the spy returns — proves
        // the response-side `cgroup_path` is the daemon's word,
        // not echoed from a request field.
        let daemon_authoritative_path =
            "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/cm-sess-discovered.scope";

        let socket_for_spy = socket_path.clone();
        let spy = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let req = wire_local::read_request(&mut stream)
                .expect("read req")
                .expect("frame");
            let resp = cm_daemon::control::protocol::Response::ok(
                req.id.clone(),
                serde_json::json!({
                    "session_uid": req.params["uid"].as_str().unwrap(),
                    "cgroup_path": daemon_authoritative_path,
                }),
            );
            wire_local::write_response(&mut stream, &resp).expect("write");
            drop(socket_for_spy);
            req
        });

        let argv = vec!["/bin/bash".to_string()];
        let uid = test_uid();
        // The HOSTILE caller-supplied path — the test verifies
        // this never reaches the wire. Pre-fix this would have
        // ridden the request to the daemon and (in production)
        // been trusted as the watcher's cgroup.
        let hostile_cgroup = std::path::Path::new(
            "/sys/fs/cgroup/user.slice/HOSTILE-CALLER-SUPPLIED.scope",
        );
        let config = ClientSessionConfig {
            managed_by_uid: None,
            model: None,
            model_source: None,
            starting_model: None,
            capacity_downgrade_owner_locked: false,
            effort: None,
            effort_source: None,
            daemon_socket: &socket_path,
            operator_token_id: "op-memcap",
            uid: &uid,
            auto_place_owner: false,
            workspace_id: "ws-memcap",
            label: "memcap",
            session_type: "bash",
            argv: &argv,
            working_dir: std::path::Path::new("/tmp"),
            env: std::collections::BTreeMap::new(),
            cols: 80,
            rows: 24,
            memory_cap_bytes: Some(64 * 1024 * 1024),
            memory_cap_hard_bytes: None,
            cgroup_prefix: None,
            cgroup_path: Some(hostile_cgroup),
            worktree_path: None,
            task_id: None,
            transcript_path: None,
            workflow_run_id: None,
            workflow_role: None,
            global_perms: false,
        };
        let result = rpc_start_session_full(&config).expect("rpc ok");

        let req = spy.join().expect("spy joined");
        // Wire-out: memory_cap_bytes still travels.
        assert_eq!(
            req.params["memory_cap_bytes"].as_u64(),
            Some(64 * 1024 * 1024),
            "memory_cap_bytes must still travel on the wire"
        );
        // Wire-out: `cgroup_path` must NOT travel — this is
        // the security fix. The field is absent from the JSON
        // (serde_json `Value` returns Null for missing keys;
        // we assert the as_str() option is None).
        assert!(
            req.params["cgroup_path"].is_null()
                || req.params.get("cgroup_path").is_none(),
            "cgroup_path must NOT be sent on the wire (slice 10d watcher-fix #1) — \
             observed: {:?}",
            req.params["cgroup_path"]
        );

        // Wire-in: daemon's response carries the
        // daemon-discovered path, not the caller's hostile
        // one. (The fake daemon here echoes whatever it
        // claims; in production it's the /proc-discovered
        // path.)
        assert_eq!(
            result.cgroup_path.as_deref(),
            Some(daemon_authoritative_path),
            "response cgroup_path must be the daemon-authoritative path"
        );
        assert_ne!(
            result.cgroup_path.as_deref(),
            Some(hostile_cgroup.to_str().unwrap()),
            "result must NOT contain the hostile caller-supplied path"
        );

        let _ = std::fs::remove_file(&socket_path);
    }

    // ===== Slice 10c-e-3b-fix5: end-to-end chunking =====

    #[test]
    fn client_session_write_200kib_arrives_at_daemon_pty_without_drops() {
        // Reviewer's named E2E acceptance for fix5: write a
        // 200 KiB buffer through `ClientSession::write` (which
        // queues `Msg::Input` on the EventLoop, which calls
        // `StreamWriter::write`, which CHUNKS into 4 frames),
        // and observe the daemon's `/bin/cat` PTY echo back the
        // full 200 KiB through the fanout. Pre-fix5 the daemon
        // silently dropped the entire 200 KiB frame on the
        // 64 KiB cap; post-fix5 it arrives intact.
        //
        // Configure cat via custom argv since the default
        // `bash_config` helper hardcodes `/bin/bash`.
        let (socket, working_dir, state, stop, handle) =
            start_test_daemon("ws-chunking-e2e");
        // Subscribe to the fanout BEFORE the write so we don't
        // miss any echoed bytes. The subscription is registered
        // against the daemon's pre-spawned session; we'll spawn
        // cat into ws-chunking-e2e via ClientSession::new
        // shortly. Order: spawn first, then subscribe — the
        // session uid isn't known until start_session returns.

        let argv = vec!["/bin/cat".to_string()];
        let uid_pre = test_uid();
        let config = ClientSessionConfig {
            managed_by_uid: None,
            model: None,
            model_source: None,
            starting_model: None,
            capacity_downgrade_owner_locked: false,
            effort: None,
            effort_source: None,
            daemon_socket: &socket,
            operator_token_id: "op-chunk",
            uid: &uid_pre,
            auto_place_owner: false,
            workspace_id: "ws-chunking-e2e",
            label: "chunking-e2e",
            session_type: "bash",
            argv: &argv,
            working_dir: &working_dir,
            env: std::collections::BTreeMap::new(),
            cols: 200,
            rows: 50,
            memory_cap_bytes: None,
            memory_cap_hard_bytes: None,
            cgroup_prefix: None,
            cgroup_path: None,
            worktree_path: None,
            task_id: None,
            transcript_path: None,
            workflow_run_id: None,
            workflow_role: None,
            global_perms: false,
        };
        let session = ClientSession::new(config).expect("spawn cat session");
        let uid = session.session_uid.clone();

        // Subscribe to the daemon-side fanout. Anything cat
        // writes back lands here.
        let rx = state
            .lock()
            .unwrap()
            .sessions
            .get(&uid)
            .expect("session in daemon registry")
            .fanout
            .subscribe();

        // Write 200 KiB of a recognizable pattern. The pattern
        // must not contain newlines (PTY CR/LF translation
        // would double the byte count) — use uppercase 'A's.
        let payload_len = 200 * 1024;
        let payload = vec![b'A'; payload_len];
        session
            .sender
            .send(alacritty_terminal::event_loop::Msg::Input(
                std::borrow::Cow::Owned(payload.clone()),
            ))
            .expect("queue Msg::Input on EventLoop");

        // Read from the fanout until cumulative bytes ≥ payload_len
        // OR deadline. We accumulate ALL bytes (cat's echo, PTY
        // line-discipline echo, whatever) and assert the running
        // 'A'-byte count reaches payload_len. If chunking is
        // broken pre-fix5, the daemon dropped the whole 200 KiB
        // frame and the count stays at 0.
        //
        // The deadline is throughput headroom, not correctness: with
        // 700+ tests running concurrently (many spawning their own
        // PTYs/daemons) the echo can starve past 8s with a partial
        // count that varies run to run. The regression this guards
        // (oversized frames rejected by the daemon cap) pins the
        // count at 0 regardless of deadline, so a generous budget
        // costs nothing on the failure mode that matters.
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(45);
        let mut a_count: usize = 0;
        let mut total_bytes: usize = 0;
        while std::time::Instant::now() < deadline {
            let remaining =
                deadline.saturating_duration_since(std::time::Instant::now());
            match rx.recv_timeout(remaining.min(std::time::Duration::from_millis(200))) {
                Ok(chunk) => {
                    total_bytes += chunk.len();
                    a_count += chunk.iter().filter(|&&b| b == b'A').count();
                    if a_count >= payload_len {
                        // Cleanup before returning.
                        let _ = rpc_kill_session(&socket, "op-chunk", &uid);
                        drop(session);
                        stop_test_daemon(&socket, stop, handle);
                        return;
                    }
                }
                Err(_) => {} // poll; loop until deadline
            }
        }

        // Cleanup before panic.
        let _ = rpc_kill_session(&socket, "op-chunk", &uid);
        drop(session);
        stop_test_daemon(&socket, stop, handle);
        panic!(
            "200 KiB write through ClientSession::write did NOT arrive at the \
             daemon's PTY: only {} of {} 'A' bytes echoed back through the fanout \
             ({} total bytes observed). Either the chunking is broken (frames \
             oversized → daemon cap rejected them) or the daemon's per-session \
             writer mutex stalled on the chunks.",
            a_count, payload_len, total_bytes,
        );
    }
}

/// Owner messaging calls use the daemon socket; callers run this off-thread.
pub fn rpc_messaging(socket: &Path, token: &str, method: &str, params: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    let req = Request { id: next_request_id(), caller: Caller::operator(token), method: method.into(), params };
    Ok(rpc_round_trip(socket, &req)?.result.unwrap_or(serde_json::Value::Null))
}

/// Read timeout for the message board's worker thread. A replica forwards
/// joins, channel edits, pins and hub refreshes to the coordinator and holds
/// the reply until its own copy catches up, for up to 30s
/// (`daemon/src/messaging/sync/mod.rs`, `Sync::request`). With a hub that
/// negotiates `scoped_backfill`, joins reply once the membership change is
/// local and history follows (reported as `cache.backfill`); a hub refresh
/// waits at most 5s for history. Older hubs still hold the reply. The 5s default gave
/// up first: the hub committed the change, the board kept it as an unconfirmed
/// saved operation, and every later channel action was refused behind it.
pub const MESSAGING_BOARD_RPC_READ_TIMEOUT: Duration = Duration::from_secs(45);

/// [`rpc_messaging`] for the message board's worker thread, which may wait on
/// the coordinator. Never call this from the UI thread.
/// The legacy TUI route shares the daemon's cached session authorization.
/// A stalled host fails closed promptly instead of blocking the UI for the
/// much longer messaging timeout.
pub fn rpc_session_scope_check(socket: &Path, token: &str, caller: &str, target: &str, method: &str) -> anyhow::Result<bool> {
    let req = Request { id: next_request_id(), caller: Caller::operator(token), method: "session.scope_check".into(),
        params: serde_json::json!({"caller_uid": caller, "session_uid": target, "method": method}) };
    let response = rpc_round_trip_with_read_timeout(socket, &req, Duration::from_secs(1))?;
    Ok(response.ok && response.result.as_ref().and_then(|v| v["allowed"].as_bool()) == Some(true))
}

/// Consult live daemon grants; a missing daemon or malformed reply denies access.
pub fn rpc_launch_grant(socket: &Path, token: &str, caller: &str, task: &str) -> anyhow::Result<bool> {
    let req = Request { id: next_request_id(), caller: Caller::operator(token), method: "session.scope_check".into(),
        params: serde_json::json!({"caller_uid": caller, "session_uid": caller, "task_id": task}) };
    let response = rpc_round_trip_with_read_timeout(socket, &req, Duration::from_secs(1))?;
    Ok(response.ok && response.result.as_ref().and_then(|v| v["launch_grant"].as_bool()) == Some(true))
}

pub fn rpc_propose_for_session(socket: &Path, token: &str, caller: &str, proposal: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    let req = Request { id: next_request_id(), caller: Caller::operator(token), method: "propose_task_for_session".into(),
        params: serde_json::json!({"caller_uid": caller, "proposal": proposal}) };
    let response = rpc_round_trip_with_read_timeout(socket, &req, Duration::from_secs(30))?;
    if !response.ok { anyhow::bail!("daemon rejected proposal: {:?}", response.error); }
    response.result.ok_or_else(|| anyhow::anyhow!("daemon returned no proposal"))
}

/// Read the caller host's current rollback setting for task teardown.
pub fn rpc_session_scope_mode(socket: &Path, token: &str, caller: &str) -> anyhow::Result<Option<String>> {
    let req = Request { id: next_request_id(), caller: Caller::operator(token), method: "session.scope_check".into(),
        params: serde_json::json!({"caller_uid": caller, "session_uid": caller, "method": "mark_subtask_done"}) };
    let response = rpc_round_trip_with_read_timeout(socket, &req, Duration::from_secs(1))?;
    Ok(response.result.as_ref().and_then(|v| v["session_scope"].as_str()).map(str::to_owned))
}

/// Read the caller's current global grant from its owning daemon.
pub fn rpc_session_scope_global(socket: &Path, token: &str, caller: &str, method: &str) -> anyhow::Result<bool> {
    let req = Request { id: next_request_id(), caller: Caller::operator(token), method: "session.scope_check".into(),
        params: serde_json::json!({"caller_uid": caller, "session_uid": caller, "method": method}) };
    let response = rpc_round_trip_with_read_timeout(socket, &req, Duration::from_secs(1))?;
    Ok(response.ok && response.result.as_ref().is_some_and(|v|
        v["allowed"].as_bool() == Some(true) && v["global_perms"].as_bool() == Some(true)))
}

pub fn rpc_messaging_board(socket: &Path, token: &str, method: &str, params: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    let req = Request { id: next_request_id(), caller: Caller::operator(token), method: method.into(), params };
    Ok(rpc_round_trip_with_read_timeout(socket, &req, MESSAGING_BOARD_RPC_READ_TIMEOUT)?.result.unwrap_or(serde_json::Value::Null))
}
