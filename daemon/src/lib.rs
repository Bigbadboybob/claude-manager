//! `cm-daemon` library entry points and shared modules.
//!
//! ## Linux-only
//!
//! Slice 10d watcher-fix #2 (build portability): the daemon is **Linux-
//! only by construction** — it owns pidfd (`libc::SYS_pidfd_open` /
//! `pidfd_send_signal`), cgroup-v2 (`/sys/fs/cgroup` reads, `memory.events`
//! polling, `cgroup.procs` enumeration), `/proc/<pid>/cgroup` discovery,
//! and `systemd-run --user --scope` integration. The pre-fix-#2
//! per-module `#[cfg(any(target_os = "linux", test))]` gates and
//! `#[cfg(not(target_os = "linux"))]` stubs were misleading: they
//! suggested portability the daemon doesn't actually have, while
//! breaking the build on non-Linux because unconditional refs (the
//! `methods.rs` watcher-spawn arm, the `path.rs` cgroup helpers)
//! would fail to resolve.
//!
//! Declaring the whole crate Linux-only at the root matches actual
//! capability. Non-Linux developers can still build the TUI's
//! non-daemon paths against a Linux-host daemon socket (or via the
//! Python `mcp_server` shim) — they just can't run the daemon
//! binary locally.
//!
//! The binary in `src/main.rs` is a thin shim that calls [`run`]; everything
//! testable lives here so unit tests can drive the bind path against
//! temp directories without spawning a subprocess.
//!
//! ## Shared modules
//!
//! As Phase 1 of doc/persistent-host-daemon.md migrates code from the TUI
//! into this crate, modules that *both* the TUI and the daemon need
//! during the transition are re-exported here. After slice 10 (TUI ⇄
//! daemon RPC rewire), the TUI no longer depends on this crate; until
//! then, the dep is transitional.
//!
//! Currently exposed:
//!   - [`worktree`] — `git worktree add` / branch slug / path resolution
//!     helpers. The daemon's eventual spawn path owns worktree creation;
//!     the TUI still calls into these directly in `app.rs` and `backend.rs`
//!     until the RPC rewire lands.
//!   - [`control`] — JSON-RPC wire types (`Request` / `Response` /
//!     `Caller` / `StreamFrame`). The server / queue / methods that
//!     drive these stay in `tui/src/control/` until App state migrates
//!     daemon-side (slices 6–9); slice 4 finishes when those arrive.
//!   - [`attach`] — `AttachTicket` allocator. Mints and consumes
//!     single-use, identity-bound, short-TTL tokens that route fresh
//!     dedicated connections to specific session PTY fanouts. Slice 5
//!     of the design doc. The `session.attach` / `attach.open` method
//!     handlers wire these into the dispatch table when control/
//!     completes its relocation.

// Slice 10d watcher-fix #2: declare the whole crate Linux-only.
// Per-module gates inside the source files are removed so the
// portability story is honest and single-source-of-truth.
#![cfg(target_os = "linux")]

pub mod adopt;
pub mod allocator_tuning;
pub mod assistants;
pub mod agent_state;
pub mod antigravity;
pub mod antigravity_osc;
pub mod antigravity_provenance;
pub mod attach;
pub mod attach_output;
pub mod capabilities;
/// The org-model preservation object and capability names, shared with the
/// holder (doc/org-model.md §12).
pub use cm_holder_proto::org as org_bridge;
pub mod claude_trust;
pub mod claude_channels;
pub mod claude_presence;
mod claude_wait;
pub mod claude_recovery;
pub mod claude_account_recovery;
pub mod claude_limit_menu;
pub mod codex_trust;
pub mod codex_recovery;
pub mod config;
pub mod env_sanitize;
pub mod fanout_persist;
pub mod graphics_file;
pub mod continuous;
pub mod compute;
pub mod control;
pub mod holder_mode;
pub mod host_id;
pub mod items;
pub mod occupancy;
pub mod keys;
pub mod usage;
pub mod worktree_watch;
pub mod maintenance;
pub mod manifest;
pub mod member_workspaces;
pub mod messaging;
mod memory_snapshot;
mod usage_snapshot;
mod memory_trim;
pub mod mcp_config;
pub mod migrate;
pub mod models;
pub mod notify;
pub mod org;
pub mod owner_attention;
pub mod owner_availability;
pub mod sidebar;
pub mod path;
pub mod planning_client;
pub mod pty_input;
pub mod reader_gate;
pub mod reap_gate;
pub mod resume_identity;
pub mod rotation;
mod rotation_tail;
mod rotation_wake;
pub mod session_crons;
pub mod session_wake;
pub mod handoff;
pub mod reaper;
pub mod reexec;
pub mod reexec_manifest;
pub mod restart_coordinator;
pub mod screen_replay;
pub mod log_pump;
pub mod health;
pub mod session;
pub mod task_parent_refresh;
pub mod lifecycle_guard;
pub mod terminal_sweep;
pub mod session_watch;
pub mod spawn_setup;
pub mod state;
pub mod staffing;
pub mod notifications;
pub mod owner_notifications;
pub mod owner_alert_relay;
pub mod transcript_detect;
pub mod transcript_catalog;
pub mod transcript_chain;
pub mod workflow;
pub mod worktree;
pub mod worktree_cleanup;
pub mod writer_gate;

#[cfg(test)]
mod test_support;

use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

/// Compile-time build identity: `<crate version>+<git short sha>`
/// (sha `unknown` when the build ran without git — see
/// `daemon/build.rs` for the honesty rules).
///
/// DESIGN_SEAMLESS_RESTART phase 6, restart-sequence step 7:
/// surfaced on `daemon.health` as `build_id` so `daemon.restart`'s
/// fire-and-verify contract has a compile-time identity to poll for
/// — the caller's connection dies at the exec, so "did the new code
/// actually take over?" is answerable only by asking the (possibly
/// new) image what it was built from. Note two builds of the SAME
/// commit share a build_id (a dirty-tree rebuild doesn't move the
/// sha); `reexec_generation` is the per-swap monotonic signal —
/// cm-redeploy verifies on that and only reports this.
pub fn build_id() -> &'static str {
    concat!(env!("CARGO_PKG_VERSION"), "+", env!("CM_BUILD_GIT_HASH"))
}

/// Resolve the daemon socket path.
///
/// Resolution order:
///   1. `$CM_DAEMON_SOCKET` if set to a non-empty value (used by
///      tests and multi-daemon setups). Empty / whitespace-only
///      values count as unset (slice-10c-b review fix — same
///      semantics as the Python `control_client.default_socket_path`
///      and as `tui/src/mcp_config.rs::build_env`'s authoritative-
///      empty entries).
///   2. `$HOME/.cm/daemon.sock`.
///   3. `/tmp/.cm/daemon.sock` as a last-ditch fallback for environments
///      with no `HOME` (CI sandboxes, container init).
///
/// Mirrors `tui/src/control/server.rs::default_socket_path` modulo the
/// env-var name and filename so the two stay structurally parallel.
pub fn default_socket_path() -> PathBuf {
    if let Some(p) = path::env_socket_override("CM_DAEMON_SOCKET") {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join(".cm/daemon.sock")
}

/// Resolve the TUI control-socket path.
///
/// Sub-2c: the daemon-side `mcp_config::build_env` needs the TUI
/// socket path so daemon-spawned agents can reach
/// `workflow_transition` / `workflow_done` / other TUI-only methods.
/// Mirrors `tui/src/control/server.rs::default_socket_path` exactly:
///
///   1. `$CM_TUI_SOCKET` if set to a non-empty value.
///   2. `$HOME/.cm/tui.sock`.
///   3. `/tmp/.cm/tui.sock` as a last-ditch fallback.
///
/// Empty / whitespace-only env values count as "unset" — same
/// hygiene as `default_socket_path()`.
pub fn default_tui_socket_path() -> PathBuf {
    if let Some(p) = path::env_socket_override("CM_TUI_SOCKET") {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    home.join(".cm/tui.sock")
}

/// The *canonical* default socket path — always `$HOME/.cm/daemon.sock`,
/// regardless of `$CM_DAEMON_SOCKET`. `bind_socket` uses this to decide
/// whether to tighten the parent directory: hardening is only applied
/// when the bound path matches what the daemon would have written
/// "by default" had the operator not opted into a custom location.
///
/// Distinct from [`default_socket_path`] because the env var changes
/// *where the daemon binds*, but it doesn't change *what counts as the
/// canonical layout we're allowed to chmod*. A user pointing
/// `CM_DAEMON_SOCKET=/tmp/x.sock` is taking responsibility for that
/// directory's permissions; the daemon must not silently chmod it.
///
/// Returns `None` only when `$HOME` is unset (unusual; means the
/// "canonical default" doesn't have a stable identity, so nothing
/// matches and hardening is skipped).
fn canonical_default_socket_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|h| h.join(".cm/daemon.sock"))
}

/// Bind a Unix domain socket at `path`, performing a stale-socket probe
/// first.
///
/// Behavior:
///   - If `path` doesn't exist, just bind.
///   - If `path` exists, attempt a one-shot `connect` to determine whether
///     another daemon is alive:
///     - Connect succeeds → return `AddrInUse`. The doc's "running it
///       twice fails fast on the stale-socket probe" requirement.
///     - Connect refuses with `ConnectionRefused` or `NotFound` → stale
///       inode from a crashed daemon; unlink and bind.
///     - Other errors (e.g. `EACCES`) → leave the file alone and let
///       `UnixListener::bind` surface a useful error.
///
/// Mirrors the probe in `tui/src/control/server.rs:47-72`. We re-implement
/// rather than pull it in because the TUI's `control` module hasn't moved
/// to this crate yet (that's a later slice); duplication is intentional
/// and short-lived.
pub fn bind_socket(path: &Path) -> std::io::Result<UnixListener> {
    // The parent chmod is scoped to the *canonical* default layout —
    // `$HOME/.cm/daemon.sock`. The decision is driven purely by the
    // `path` argument (compared against the canonical path), not by
    // ambient env vars: operators handing in a custom path (whether
    // through `$CM_DAEMON_SOCKET` resolution or any other route) are
    // taking responsibility for that directory's permissions. A
    // path-driven check also means `bind_socket` does the same thing
    // regardless of how the caller resolved the path — important for
    // tests, which can drive any branch by passing the matching path
    // and tweaking `$HOME` under `env_lock`.
    let tighten_parent = canonical_default_socket_path()
        .as_deref()
        .map(|canonical| canonical == path)
        .unwrap_or(false);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        if tighten_parent {
            // Best-effort: if the directory lives on a filesystem
            // that doesn't support chmod, or we don't own it, prefer
            // a working daemon to a hard error — the socket-level
            // 0600 below is still the load-bearing line of defense.
            let _ = std::fs::set_permissions(
                parent,
                std::fs::Permissions::from_mode(0o700),
            );
        }
    }

    if path.exists() {
        match UnixStream::connect(path) {
            Ok(_) => {
                return Err(std::io::Error::new(
                    ErrorKind::AddrInUse,
                    format!(
                        "another cm-daemon appears to be running at {} — \
                         set CM_DAEMON_SOCKET to a different path or stop \
                         the other instance",
                        path.display()
                    ),
                ));
            }
            Err(e)
                if e.kind() == ErrorKind::ConnectionRefused
                    || e.kind() == ErrorKind::NotFound =>
            {
                // Stale inode — safe to remove.
                let _ = std::fs::remove_file(path);
            }
            Err(_) => {
                // Other connect error (e.g. EACCES). Leave the file
                // alone; bind below will surface the real problem.
            }
        }
    }

    // Race-free socket creation: wrap the bind in a tightened umask
    // scope so the inode is born at 0o600 — not at the umask-derived
    // mode (typically 0o666 for AF_UNIX) followed by a post-bind
    // chmod. The pre-fix sequence had a microsecond TOCTOU window
    // where another local process could `connect()` to a too-
    // permissive socket. That window is harmless on the default path
    // (parent dir is 0o700, so no traversal) but real on the custom-
    // path case (`CM_DAEMON_SOCKET=/tmp/x.sock` leaves `/tmp` alone),
    // so we always go through the umask scope.
    let listener = bind_with_tight_umask(path)?;
    // Belt-and-suspenders chmod. Cheap, and defends against any
    // future codepath that constructs a listener outside this helper
    // (e.g. tests, or a future systemd-socket-activation hookup).
    // Refusing to start on chmod failure is intentional: a permissive
    // socket would silently widen the trust boundary.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Bind a `UnixListener` under a tightened umask so the socket inode
/// is created with mode `0o600` directly — no bind-then-chmod race
/// window. The previous umask is restored before returning, so the
/// scope is invisible to callers and to any other fs operations they
/// do later.
///
/// ## Why `0o177` and not the usual `0o077`
///
/// The Linux AF_UNIX bind path creates the socket inode with default
/// mode `0o777`, not the `0o666` used for regular files. The
/// security-canonical umask `0o077` would strip group + other bits
/// but leave owner-execute, giving the socket mode `0o700`. That's
/// still safe from a trust-boundary standpoint (only owner can
/// `connect()`), but the slice-4 review asked specifically for
/// `0o600` to be observable from the bind step alone — which
/// requires `0o177` so the owner-execute bit is also masked off.
///
/// This is the load-bearing primitive for `bind_socket`'s atomic
/// security guarantee; the belt-and-suspenders `chmod` in `bind_socket`
/// runs after this and defends against any future codepath that
/// constructs a listener some other way.
fn bind_with_tight_umask(path: &Path) -> std::io::Result<UnixListener> {
    // SAFETY: `umask(2)` mutates a process-global field. There is no
    // safer Rust API for this — `nix::sys::stat::umask` is also unsafe
    // to compose against and pulls in another dep. We restore the
    // previous value unconditionally below, before returning, even on
    // error paths. If the test harness runs multiple bind tests in
    // parallel the `env_lock` test mutex serializes them; in
    // production there's only ever the one daemon process.
    let prev_umask = unsafe { libc::umask(0o177) };
    let result = UnixListener::bind(path);
    unsafe {
        libc::umask(prev_umask);
    }
    result
}

/// Run the daemon: bind the socket, log the address, and drive the
/// accept loop until the process is signalled.
///
/// Slice 10a-shell wires the accept loop to a real
/// read-dispatch-write cycle:
///   1. Accept a connection.
///   2. Spawn a per-connection thread so a slow request doesn't
///      head-of-line block accept.
///   3. Read one length-prefixed `Request` (`wire::read_request`).
///   4. Lock the shared `DaemonState`, call `dispatch_request`.
///   5. Write the `Response` back (`wire::write_response`).
///   6. Close.
///
/// The dispatcher itself is a placeholder until slice 10b — every
/// method returns `UnknownMethod`. The wire path is what's being
/// proved by this commit: a client can dial the daemon, send a
/// request, and receive a structured response. End-to-end test in
/// `daemon/tests/accept_loop.rs` confirms that.
/// H2: set by the SIGHUP handler, drained by the watcher thread in
/// [`run`]. A bare flag store is the only async-signal-safe action the
/// handler may take (no locks, no allocation, no IO in signal context).
static SIGHUP_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The actual SIGHUP handler — flag store only; see [`SIGHUP_PENDING`].
extern "C" fn sighup_set_flag(_sig: libc::c_int) {
    SIGHUP_PENDING.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Holder-split phase 6 (S7): SIGTERM handled gracefully IN HOLDER
/// MODE — the holder forwards SIGTERM as the stop-everything
/// sequence's first step; the brain persists its durable state and
/// exits, and the HOLDER (not PTY teardown) then kills the children.
/// Monolith mode deliberately keeps today's default-terminate.
static SIGTERM_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

extern "C" fn sigterm_set_flag(_sig: libc::c_int) {
    SIGTERM_PENDING.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// The brain-deploy preflight (DESIGN_HOLDER_BRAIN_SPLIT phase 6,
/// `--daemon-preflight`): the CANDIDATE brain binary proving it can
/// parse this host's config and durable state before the running
/// brain arms `restart_brain` with it. Verify-only — no socket bind,
/// no spawn/restore, no writes. Exit 0 = fit to deploy.
pub fn run_daemon_preflight() -> i32 {
    let config_path = config::default_config_path();
    if let Err(e) = config::load_or_default(&config_path) {
        eprintln!(
            "cm-daemon --daemon-preflight REFUSED: config at {} does not parse: {e}",
            config_path.display()
        );
        return 1;
    }
    let sessions_path = state::default_daemon_sessions_path();
    if sessions_path.exists() {
        match std::fs::read_to_string(&sessions_path) {
            Ok(raw) => {
                if let Err(e) = serde_json::from_str::<manifest::Manifest>(&raw) {
                    eprintln!(
                        "cm-daemon --daemon-preflight REFUSED: {} does not parse \
                         as this binary's registry schema: {e}",
                        sessions_path.display()
                    );
                    return 1;
                }
            }
            Err(e) => {
                eprintln!(
                    "cm-daemon --daemon-preflight REFUSED: cannot read {}: {e}",
                    sessions_path.display()
                );
                return 1;
            }
        }
    }
    match state::read_daemon_tombstones(&state::default_daemon_tombstones_path()) {
        Ok(_) => {}
        Err(e) => {
            eprintln!(
                "cm-daemon --daemon-preflight REFUSED: tombstone sidecar does not parse: {e}"
            );
            return 1;
        }
    }
    eprintln!("cm-daemon --daemon-preflight OK (config + registry + tombstones parse)");
    0
}

pub fn run() -> anyhow::Result<()> {
    let startup_at = std::time::Instant::now();
    // Deterministic comm regardless of how we were exec'd: a
    // /proc/self/fd or execveat(AT_EMPTY_PATH) exec (re-exec deploys,
    // holder spawns, the phase-7 reverse migration) derives comm from
    // the exec path STRING, which may be a bare fd number.
    // SAFETY: PR_SET_NAME with a NUL-terminated ≤15-char name.
    unsafe {
        libc::prctl(
            libc::PR_SET_NAME,
            b"cm-daemon\0".as_ptr() as libc::c_ulong,
            0,
            0,
            0,
        );
    }

    // The reexec attempt marker is one-shot process provenance, never a
    // session environment variable. Consume it before any thread can spawn.
    let reexec_attempt_id = std::env::var(reexec::ENV_ATTEMPT_ID).ok();
    std::env::remove_var(reexec::ENV_ATTEMPT_ID);

    // Before the first thread: an arena cap does not merge arenas that
    // already exist (#105, `allocator_tuning`).
    let allocator = allocator_tuning::apply();

    // FIRST, before anything reads env or spawns: scrub Claude-session
    // identity vars inherited from a launcher that ran inside a claude
    // session. Children inherit our env, so a leaked foreign
    // CLAUDE_CODE_SESSION_ID redirects every spawned session's
    // transcript (the 2026-08-18 orphaned-session-I/O incident). See
    // `env_sanitize` for the full mechanism and the exact list.
    let scrubbed = env_sanitize::scrub_inherited_session_env();
    if !scrubbed.is_empty() {
        eprintln!(
            "cm-daemon: launcher env carried Claude-session identity vars \
             (daemon started from inside a claude session?) — scrubbed {} \
             so spawned sessions don't inherit a foreign identity: {}",
            scrubbed.len(),
            scrubbed.join(", "),
        );
    }

    // DESIGN_HOLDER_BRAIN_SPLIT phase 3: holder-mode detection. The
    // inherited channel fd IS the mode — when present, this call
    // couples our life to the holder's (PR_SET_PDEATHSIG + channel-
    // EOF-fatal, C5), performs the hello handshake, and sets the
    // process-global HolderClient every spawn/kill/exit path routes
    // through. Runs before ANYTHING can spawn or bind. Adopt-at-boot
    // happens later (after state exists), deliberately BEFORE the
    // MCP preflight (O16: kernel PTY buffers are ~64 KiB; adopted
    // sessions' readers must precede the seconds-long python
    // subprocess).
    let holder_active = holder_mode::init_from_env();
    // Phase 4 (O11): the adopt handshake happens EARLY — before the
    // listener decision, because the control socket may be
    // holder-custodied (a brain restart adopts it instead of
    // rebinding; the socket never unbinds). Session records park in
    // the returned HolderBoot, untouched, until state exists.
    let mut holder_boot: Option<holder_mode::HolderBoot> = match holder_mode::global() {
        Some(client) if holder_active => Some(holder_mode::fetch_boot(client)),
        _ => None,
    };

    // DESIGN_SEAMLESS_RESTART phases 3b + 4a (R13, R5): re-exec
    // handoff detection. Runs HERE — during single-threaded startup,
    // right after the identity scrub, BEFORE `bind_socket` (normal
    // startup's stale-socket probe would connect to its own
    // inherited listener and refuse with AddrInUse) and BEFORE
    // `restore_sessions` (legacy restore must never run on a handoff
    // — it would spawn `--resume` duplicates of children that are
    // still alive). On success the returned escrow OWNS every
    // inherited fd untouched (CLOEXEC re-set, R9) except the
    // listener, which is adopted below; `None` — absent or invalid
    // manifest — is the design's *Fresh* outcome: today's fresh
    // boot, env already scrubbed, no inherited fd touched. The full
    // detection/validation/escrow logic lives in
    // `reexec::detect_handoff` (decision logic in reexec.rs, wiring
    // thin here).
    let reexec_handoff: Option<reexec::HandoffEscrow> = reexec::detect_handoff();

    // DESIGN_SEAMLESS_RESTART phase 3b: the re-exec dev flag, read
    // ONCE at startup and stored on state — the `daemon.reexec_dev`
    // dispatch gate keys off the stored bool, not live env.
    let reexec_enabled = std::env::var("CM_REEXEC")
        .map(|v| v == "1")
        .unwrap_or(false);
    if reexec_enabled {
        eprintln!(
            "cm-daemon: CM_REEXEC=1 — daemon.reexec_dev (re-exec handoff \
             skeleton, DESIGN_SEAMLESS_RESTART phase 3b) is dispatchable"
        );
    }

    // Operator-token validation reads $CM_OPERATOR_TOKEN from env
    // exactly once at startup. If unset, validation is disabled and
    // the helper logs a one-time warning. The TUI sets this when
    // launching the daemon (see tui/src/daemon_launch.rs).
    control::operator::init_from_env();

    // Slice 12f: load daemon.toml. Missing file is the
    // normal local-workstation case — we get inline
    // defaults (empty api_url/api_token/etc.) which matches
    // pre-12f behavior. Present file with 0o600 + valid TOML
    // parses; present file with world/group-readable +
    // non-empty api_token = loud refusal (bearer-leak gate).
    // Other errors (parse, IO) abort startup loudly so an
    // operator misconfiguration doesn't silently swallow.
    let config_path = config::default_config_path();
    let daemon_config = match config::load_or_default(&config_path) {
        Ok(c) => {
            if config_path.exists() {
                eprintln!(
                    "cm-daemon: loaded config from {} (auth.mode = {:?})",
                    config_path.display(),
                    c.auth.mode,
                );
            } else {
                eprintln!(
                    "cm-daemon: no daemon.toml at {}; using inline \
                     defaults (api_url/api_token empty, mcp_server_path \
                     falls back to crate::workflow::spawn resolver)",
                    config_path.display(),
                );
            }
            c
        }
        Err(e) => {
            return Err(anyhow::anyhow!(
                "cm-daemon: refusing to start: {}",
                e,
            ));
        }
    };

    // Honor `log_path` from daemon.toml by dup2-ing an append-mode fd onto
    // stdout + stderr. The field was parsed but consumed NOWHERE, and the
    // TUI launches the daemon (holder split included) with stdio →
    // /dev/null — so on a TUI-launched host every eprintln! diagnostic
    // (agent-prompt delivery outcomes, watchdog warnings, spawn errors)
    // vanished: the local daemon ran dark from the 2026-08-24 split
    // re-migration until this. Best-effort: an unopenable path logs to the
    // current stderr and keeps it. Runs AFTER config load (the path comes
    // from it) and before anything spawns.
    if !daemon_config.log_path.is_empty() {
        // Every line gets a timestamp on the way (`log_pump`).
        log_pump::install(&daemon_config.log_path);
    }

    // Arm the worktree disk guard (`[scheduler] max_worktrees`). Enforcement
    // lives at worktree creation (worktree.rs); this is the only wiring point,
    // so the guard is exactly as configured — pre-fix the field was parsed and
    // enforced nowhere (the 2026-08-17 148-worktree disk-full incident).
    worktree::set_max_worktrees(daemon_config.scheduler.max_worktrees);

    // Wedge-campaign F3: sweep runs stranded `Running` by the previous daemon
    // instance BEFORE any session restore — after a restart/reboot no restored
    // session will re-drive a mid-flight run, so an open run whose session
    // process is gone can only wedge its task. Close them attributed as
    // restart orphans (or re-adopt when the process demonstrably survived).
    // On a re-exec handoff every child survived by construction: hand the
    // sweep the manifest's pid+starttime-verified uids so survivors the argv
    // probe can't see (bash-engine runs) are re-adopted, not falsely closed.
    let mut handoff_survivors: std::collections::HashSet<String> = reexec_handoff
        .as_ref()
        .map(|escrow| {
            escrow
                .manifest()
                .sessions
                .iter()
                .filter(|s| {
                    adopt::proc_starttime(s.child_pid as libc::pid_t)
                        .map(|st| st == s.child_start_time)
                        .unwrap_or(false)
                })
                .map(|s| s.uid.clone())
                .collect()
        })
        .unwrap_or_default();
    // Split-mode brains have no legacy re-exec escrow. The holder already
    // supplied the surviving processes in its early adopt handshake; use
    // their verified identities before the orphan sweep, not only later
    // when constructing DaemonSessions. Codex argv no longer contains the
    // legacy /mcp/<uid>/ marker, so the fallback process scan cannot rescue
    // these live runs by itself.
    if let Some(boot) = holder_boot.as_ref() {
        handoff_survivors.extend(boot.live_session_uids());
    }
    continuous::startup_orphan_sweep(&handoff_survivors);

    let path = default_socket_path();
    let listener = if let Some(hb) = holder_boot.as_mut() {
        // Holder-split custody (O11): brain binds, holder keeps.
        let client = holder_mode::global().expect("holder mode set the global");
        match hb.take_listener("unix") {
            Some((meta, fd)) if meta.meta == path.to_string_lossy() => {
                // Adopted: same open file description across brain
                // generations — no unbind window, no stale-probe.
                // The fd arrived MSG_CMSG_CLOEXEC'd (S10).
                eprintln!(
                    "cm-daemon: adopted control listener from holder ({})",
                    meta.meta
                );
                std::os::unix::net::UnixListener::from(fd)
            }
            other => {
                if let Some((meta, _stale)) = other {
                    // C12's rebind-at-brain-boot: the configured path
                    // changed; bind fresh, store fresh (the holder
                    // closes the old custody on store).
                    eprintln!(
                        "cm-daemon: custodied listener path '{}' != configured \
                         '{}' — rebinding",
                        meta.meta,
                        path.display()
                    );
                }
                let l = bind_socket(&path).map_err(|e| {
                    anyhow::anyhow!(
                        "failed to bind cm-daemon socket at {}: {}",
                        path.display(),
                        e
                    )
                })?;
                eprintln!("cm-daemon: listening on {}", path.display());
                let meta = cm_holder_proto::channel::ListenerMeta {
                    kind: "unix".into(),
                    meta: path.to_string_lossy().into_owned(),
                };
                match client
                    .store_listener(meta, std::os::fd::AsRawFd::as_raw_fd(&l))
                {
                    Ok(()) => eprintln!(
                        "cm-daemon: control listener custodied with the holder"
                    ),
                    Err(e) => eprintln!(
                        "cm-daemon: listener custody failed: {e} — the socket \
                         will rebind (stale-probe) on the next brain start"
                    ),
                }
                l
            }
        }
    } else {
    match &reexec_handoff {
        // Handoff (phase 3b, R13): adopt the inherited listener
        // instead of binding. The socket never unbound across the
        // exec, so connects during the swap queued in the kernel
        // backlog — and `bind_socket`'s stale-probe would have
        // dialed our own inherited listener and refused AddrInUse.
        // The listener is deliberately NOT escrowed (phase 4a): it is
        // adopted here, on EVERY handoff outcome — rehydrate, rollback
        // exec (which re-lists only its fd NUMBER), and terminal
        // fallback — so the daemon comes back serving no matter how
        // the ladder ends.
        Some(escrow) => {
            let raw = escrow.manifest().listener_fd;
            // SAFETY: role-validated as a listening socket
            // (SO_ACCEPTCONN true); the handoff path owns the
            // inherited fd, and this is its single ownership take.
            let l = unsafe {
                <UnixListener as std::os::fd::FromRawFd>::from_raw_fd(raw)
            };
            // R9 hygiene: the fd crossed the exec CLOEXEC-cleared by
            // necessity; re-set the flag so ordinary child spawns
            // can't inherit the control listener.
            // SAFETY: plain fcntl flag round-trip on an fd we own.
            unsafe {
                let flags = libc::fcntl(raw, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
            }
            eprintln!(
                "cm-daemon: re-exec handoff — adopted inherited control \
                 listener (fd {}) still bound at {}",
                raw,
                path.display(),
            );
            l
        }
        None => {
            let l = bind_socket(&path).map_err(|e| {
                anyhow::anyhow!(
                    "failed to bind cm-daemon socket at {}: {}",
                    path.display(),
                    e
                )
            })?;
            eprintln!("cm-daemon: listening on {}", path.display());
            l
        }
    }
    };

    // Shared mutable daemon state. Per-connection threads lock for
    // the duration of one dispatch. Slice 10c onward fills in the
    // fields (sessions, etc.) as App-state migrates; 10a-types
    // already wires the read-only manifest snapshot below.
    let mut initial_state = state::DaemonState::new();
    let handoff_attempt = if !holder_active && reexec_handoff.is_some() { reexec_attempt_id.as_deref() } else { None };
    if let Err(e) = writer_gate::finalize_force_report(
        &initial_state.messaging_root, holder_mode::global().map(|client| client.epoch), handoff_attempt) {
        eprintln!("cm-daemon: cannot finalize force restart report: {e}");
    }
    // 12f: stash the loaded config so `start_session`'s
    // env-injection step can read it (mcp_server_path /
    // api_url / api_token).
    crate::mcp_config::set_codex_inline_scrollback(daemon_config.codex_inline_scrollback);
    crate::models::set_models(daemon_config.models.clone());
    initial_state.config = daemon_config;
    memory_trim::start(initial_state.config.memory.clone());
    // Phase 3b: the dev flag (read once above) and the listener's
    // raw fd — the latter is MANIFEST INPUT ONLY (see the field doc):
    // `reexec::perform_reexec` copies the number into the FD
    // manifest; nothing ever closes the listener through it.
    initial_state.reexec_enabled = reexec_enabled;
    initial_state.listener_raw_fd =
        Some(std::os::fd::AsRawFd::as_raw_fd(&listener));
    // Phase 4 §B2: load the BASE workflow definitions from the daemon's own
    // `workflows_dir` so a daemon with NO TUI can still drive runs headlessly
    // (and a restart re-reads them, so the poller never wedges on
    // `NoWorkflowDefinition`). The TUI's `workflow.update_definitions` push
    // feeds a separate OVERRIDE layer that lookups consult first. Falls back to
    // the conventional `workflows_dir()` resolution when the config field is
    // empty. Best-effort: a missing dir / parse error just leaves the base
    // empty (logged), so the daemon still starts.
    {
        let dir = if initial_state.config.workflows_dir.trim().is_empty() {
            workflow::toml_schema::workflows_dir()
        } else {
            std::path::PathBuf::from(&initial_state.config.workflows_dir)
        };
        let (defs, errors) = workflow::toml_schema::load_all(&dir);
        for (path, err) in &errors {
            eprintln!(
                "cm-daemon: skipping workflow def {}: {}",
                path.display(),
                err
            );
        }
        eprintln!(
            "cm-daemon: loaded {} base workflow definition(s) from {}",
            defs.len(),
            dir.display()
        );
        initial_state.base_workflow_definitions = defs;
    }
    // Headless preflight: if this daemon can run workflows, verify the MCP
    // server actually starts on THIS host (resolve interpreter + path, run a
    // real --selftest import) so the "works locally, breaks headless" gaps
    // surface here, loudly, instead of as a silent per-participant failure when
    // a manager can't call workflow_done. Non-fatal (the daemon still serves
    // non-workflow sessions); the error names exactly what to fix.
    let server_override = if initial_state.config.mcp_server_path.trim().is_empty() {
        None
    } else {
        Some(initial_state.config.mcp_server_path.as_str())
    };
    // Refresh the drift-proof MCP launcher at every startup, regardless
    // of workflow definitions: per-session configs point `claude`'s MCP
    // command at `~/.cm/mcp/launcher.sh`, so this rewrite is what heals
    // every long-lived session's next /mcp reconnect after machine
    // drift (removed interpreter, deleted dev worktree, rebuilt venv).
    if let Some(server) = mcp_config::resolve_server_path(server_override) {
        match mcp_config::ensure_launcher(&server) {
            Ok(p) => eprintln!("cm-daemon: refreshed MCP launcher at {}", p.display()),
            Err(e) => eprintln!(
                "cm-daemon: \u{26a0}\u{fe0f}  could not refresh MCP launcher: {} — \
                 spawns fall back to direct interpreter paths",
                e
            ),
        }
    }
    // Runs UNCONDITIONALLY (fix-loud-preflight). It used to be gated on
    // "this daemon has workflow definitions", which framed a broken MCP
    // server as a workflow-only problem. It isn't: the same interpreter runs
    // the cm Stop hook that every claude session reports `session.turn_ended`
    // through, so a failed preflight means EVERY spawned session stays
    // `transcript_id: null` and never gets marked ready — live agents doing
    // real work, invisible in the sidebar. Observed 2026-08-03, where the
    // only signal was this warning in a log nobody was reading.
    //
    // The result is also RETAINED on the state so it can be asked for over
    // the socket (operator `ping`) instead of having to be found by grepping
    // a log — that is what makes a redeploy verifiable.
    // Holder mode defers the preflight until AFTER adopt-at-boot
    // (O16 — readers before the seconds-long python subprocess); the
    // deferred run below stores the result through the state Arc.
    let server_override_owned: Option<String> = server_override.map(|s| s.to_string());
    if !holder_active {
        match mcp_config::run_mcp_preflight(server_override) {
            Ok(summary) => {
                eprintln!("cm-daemon: MCP preflight OK: {}", summary);
                initial_state.mcp_preflight = Some(Ok(summary));
            }
            Err(msg) => {
                eprintln!(
                    "cm-daemon: \u{26a0}\u{fe0f}  MCP PREFLIGHT FAILED — every session spawned by \
                     this daemon will have a dead MCP server AND a dead cm Stop hook, so sessions \
                     will run but never appear ready in the TUI.\n{}",
                    msg
                );
                initial_state.mcp_preflight = Some(Err(msg));
            }
        }
    }
    // The path the TUI dials for a dedicated attach connection.
    // For Phase 1 (Unix socket only), the attach connection lands
    // on the same listener as the control connection — the
    // `attach.open` first frame routes it. When the TCP transport
    // arrives in Phase 3 this becomes `host:port`.
    initial_state.attach_addr = path.to_string_lossy().into_owned();
    let manifest_path = state::default_manifest_path();
    match initial_state.load_manifest_from_disk(&manifest_path) {
        Ok(true) => {
            eprintln!(
                "cm-daemon: loaded {} workspace(s) from {}",
                initial_state.workspaces.len(),
                manifest_path.display(),
            );
        }
        Ok(false) => {
            eprintln!(
                "cm-daemon: no manifest at {}; starting with empty state",
                manifest_path.display(),
            );
        }
        Err(e) => {
            // Log + continue with empty state. The TUI's load path
            // does the corrupt-file backup + recovery; duplicating
            // it here would risk two writers fighting on the
            // backup filename (slice 10a is read-only on the daemon
            // side, so deferral is correct).
            eprintln!(
                "cm-daemon: manifest at {} failed to load ({}); starting with empty state. The TUI will back it up on its next read.",
                manifest_path.display(),
                e,
            );
        }
    }
    // P0 session durability (S1): point the daemon at its OWN durable
    // session registry (distinct from the TUI's tui-sessions.json the
    // load above read). Setting this enables the lifecycle persist
    // hooks; tests leave it `None` so they never touch the real
    // `~/.cm/`. See DESIGN_SESSION_DURABILITY.md.
    initial_state.daemon_sessions_path =
        Some(state::default_daemon_sessions_path());
    // DESIGN_SEAMLESS_RESTART phase 4g (audit gap 4, read side): seed
    // read-after-exit tombstones from the 4c sidecar
    // (`daemon-tombstones.json`, written by the re-exec swap's checked
    // persistence pass). Runs on EVERY startup path — fresh boot,
    // Adopted handoff, terminal fallback — and deliberately BEFORE
    // `complete_handoff` below, so swap-produced tombstones land ON TOP
    // of the seeded rows (`record_exited`'s per-uid de-dupe keeps the
    // newest, and cap eviction drops seeded rows first). Best-effort;
    // see `seed_recently_exited_from_sidecar`.
    {
        let sidecar = state::default_daemon_tombstones_path();
        initial_state.seed_recently_exited_from_sidecar(&sidecar);
    }
    let state = std::sync::Arc::new(std::sync::Mutex::new(initial_state));
    // Stall ticker, attach-burst summaries, disk alert (`health`).
    health::spawn(std::sync::Arc::clone(&state));
    if let Err(e) = messaging::startup::start(&state) {
        eprintln!("cm-daemon: messaging unavailable: {e}");
    }

    // H2 (restart hardening): SIGHUP → `daemon.reload_config` without
    // speaking the socket protocol (`kill -HUP $(pgrep cm-daemon)`), for
    // operators and scripts. The handler only sets a flag — the one
    // async-signal-safe thing — and a watcher thread applies it via the
    // SAME `methods::reload_config` the Operator RPC uses, so the two
    // entry points can't drift. `libc::signal` on glibc installs
    // SA_RESTART semantics, so a HUP landing mid-`accept` restarts the
    // syscall instead of surfacing EINTR into the accept loop.
    unsafe {
        libc::signal(libc::SIGHUP, sighup_set_flag as libc::sighandler_t);
    }
    // DESIGN_SEAMLESS_RESTART phase 3b (R13/F8): the old image blocks
    // SIGHUP+SIGTERM immediately before its execveat — the signal
    // MASK survives the exec while caught dispositions reset to
    // default, and SIGHUP's default is terminate, so an operator's
    // config-reload reflex (`kill -HUP`) landing before the handler
    // install above would otherwise kill the daemon mid-rehydrate.
    // Now that the handler is installed, unblock both. Unconditional
    // on purpose: on a fresh start the mask doesn't contain them and
    // this is a no-op.
    // SAFETY: sigset built with sigemptyset/sigaddset in memory we
    // own; pthread_sigmask with a null old-mask out-param is valid.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGHUP);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
    // Holder-split phase 6 (S7): the brain's graceful SIGTERM —
    // installed IN HOLDER MODE ONLY (the monolith keeps today's
    // default-terminate `systemctl stop` semantics). The holder
    // forwards SIGTERM as step 1 of stop-everything; the brain's job
    // is persist + exit(0) (exit skips Drops — holder-owned sessions
    // are inert-Drop anyway — and the HOLDER kills the children).
    let mut early_receipts = None;
    if holder_active {
        // SAFETY: flag-store-only handler, same shape as SIGHUP's.
        unsafe {
            libc::signal(libc::SIGTERM, sigterm_set_flag as libc::sighandler_t);
        }
    }
    {
        let state_for_hup = std::sync::Arc::clone(&state);
        // Spawn failure is non-fatal: the RPC path still works, and the
        // daemon without a HUP watcher is exactly yesterday's daemon.
        let spawned = std::thread::Builder::new()
            .name("cm-daemon-sighup".into())
            .spawn(move || loop {
                std::thread::sleep(std::time::Duration::from_millis(500));
                if SIGTERM_PENDING.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    eprintln!(
                        "cm-daemon: SIGTERM — draining audit, persisting durable state and exiting"
                    );
                    let _audit_drain = crate::items::task_object_audit::checkpoint(&state_for_hup);
                    let st = state_for_hup.lock().unwrap_or_else(|p| p.into_inner());
                    st.persist_sessions_best_effort();
                    if let Err(e) = st.save_daemon_tombstones_checked(
                        &state::default_daemon_tombstones_path(),
                    ) {
                        eprintln!("cm-daemon: SIGTERM tombstone persist: {e}");
                    }
                    drop(st);
                    std::process::exit(0);
                }
                if SIGHUP_PENDING.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    eprintln!("cm-daemon: SIGHUP — reloading daemon.toml");
                    if let Err((code, msg)) =
                        control::methods::reload_config(&state_for_hup)
                    {
                        eprintln!(
                            "cm-daemon: SIGHUP reload failed ({:?}): {}",
                            code, msg
                        );
                    }
                }
            });
        if let Err(e) = spawned {
            eprintln!(
                "cm-daemon: could not start SIGHUP watcher ({}); \
                 config reload remains available via daemon.reload_config",
                e
            );
        }
    }

    // 12h: spawn the TLS-TCP listener if daemon.toml carries
    // a `[tls]` section. The TUI's TLS-TCP host transport
    // (slice 12a placeholder → 12h real variant) dials this
    // listener. The acceptor runs on a separate accept thread
    // so it's independent of the Unix socket loop below.
    //
    // Failure to bind (port conflict, missing cert / key,
    // missing CM_DAEMON_TOKEN) is loud-fatal — the operator
    // opted into TLS by setting the section, and silently
    // running without it would leave them thinking the
    // listener was up.
    if let Some(tls_cfg) = state.lock().unwrap().config.tls.clone() {
        let token = std::env::var(control::tls::ENV_VAR)
            .unwrap_or_default();
        // Holder-split custody (O11/C12): adopt the custodied TLS
        // listener when its address still matches the config; a
        // mismatch (or fresh start) binds anew and re-custodies —
        // the rebind-at-brain-boot flow (hot rebind stays out of
        // scope, matching reload_config's TLS-is-startup-only rule).
        let acceptor_result = if let Some(hb) = holder_boot.as_mut() {
            let client = holder_mode::global().expect("holder mode set the global");
            match hb.take_listener("tls") {
                Some((meta, fd)) if meta.meta == tls_cfg.listen_addr => {
                    eprintln!(
                        "cm-daemon: adopted TLS listener from holder ({})",
                        meta.meta
                    );
                    control::tls::TlsAcceptor::bind_with_listener(
                        &tls_cfg,
                        token,
                        std::net::TcpListener::from(fd),
                    )
                }
                other => {
                    if let Some((meta, _stale)) = other {
                        eprintln!(
                            "cm-daemon: custodied TLS listener addr '{}' != \
                             configured '{}' — rebinding",
                            meta.meta, tls_cfg.listen_addr
                        );
                    }
                    let r = control::tls::TlsAcceptor::bind(&tls_cfg, token);
                    if let Ok(acc) = &r {
                        let meta = cm_holder_proto::channel::ListenerMeta {
                            kind: "tls".into(),
                            meta: tls_cfg.listen_addr.clone(),
                        };
                        if let Err(e) =
                            client.store_listener(meta, acc.listener_raw_fd())
                        {
                            eprintln!("cm-daemon: TLS listener custody failed: {e}");
                        }
                    }
                    r
                }
            }
        } else {
            control::tls::TlsAcceptor::bind(&tls_cfg, token)
        };
        match acceptor_result {
            Ok(acceptor) => {
                let local = acceptor
                    .local_addr()
                    .map(|a| a.to_string())
                    .unwrap_or_else(|_| tls_cfg.listen_addr.clone());
                eprintln!(
                    "cm-daemon: TLS listener configured on {} \
                     (cert={}, key={})",
                    local,
                    tls_cfg.cert_path,
                    tls_cfg.key_path,
                );
                let state_for_tls = std::sync::Arc::clone(&state);
                // Reviewer round 3: propagate the thread-spawn
                // result. Pre-fix the `Result` was dropped
                // via `let _ = ...`, so a `Builder::spawn`
                // failure (EAGAIN / ulimit / OOM at startup)
                // would silently land us in "TLS listener
                // configured" log + no listener running.
                // `[tls]` is opt-in: the operator asked for it,
                // so bind-side failure is already loud-fatal
                // above; the spawn side gets the same shape.
                std::thread::Builder::new()
                    .name("cm-daemon-tls-accept".into())
                    .spawn(move || {
                        if let Err(e) =
                            acceptor.serve(state_for_tls)
                        {
                            eprintln!(
                                "cm-daemon: TLS serve loop \
                                 exited: {}",
                                e,
                            );
                        }
                    })
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "cm-daemon: TLS accept-thread \
                             spawn failed: {}",
                            e,
                        )
                    })?;
            }
            Err(e) => {
                return Err(anyhow::anyhow!(
                    "cm-daemon: TLS listener bind failed: {}",
                    e,
                ));
            }
        }
    }

    // P0 session durability (S2): re-spawn the sessions the daemon was running
    // before it stopped (read from daemon-sessions.json, written by S1). Runs
    // HERE — after the listener is bound but BEFORE the accept loop below and
    // before the scheduler — so (a) a reconnecting TUI can't reattach a session
    // mid-restore, and (b) restored sessions exist before the scheduler's
    // supervise pass (it owns continuous sessions, which restore skips, but the
    // ordering keeps S5's coordination simple). Best-effort + per-session
    // isolated; it never blocks startup.
    //
    // DESIGN_SEAMLESS_RESTART phases 3b + 4a (R13, R5): on a re-exec
    // handoff, legacy restore is SKIPPED while children are alive —
    // restore would spawn `--resume` duplicates of them (two live
    // writers per conversation, the 2026-08-18 split-brain class).
    // `complete_handoff` runs the attempt ladder around the
    // escrow/commit-gate rehydrate transaction (decision logic in
    // reexec.rs; this match is deliberately thin). Three outcomes:
    //
    //   * `Adopted` — rehydrate committed; the inherited sessions are
    //     in the registry, escrow released. The RESPAWNING half of
    //     restore stays skipped, but its non-spawning half
    //     (`rehydrate_derived_state`) runs — phase 4g, audit gap 2:
    //     bindings, planning task-tree edges, the agent_task_edges
    //     overlay, and daemon-registered workspace rows all live in
    //     `daemon-sessions.json` (freshly written by the swap's checked
    //     persistence pass) and were rebuilt only by legacy restore,
    //     so an adopted daemon came back unable to spawn into existing
    //     subtask worktrees and creators lost descendant scope over
    //     agent-minted tasks (the phantom-task `unauthorized` class).
    //   * (never returns) — a recoverable rehydrate failure at
    //     attempt 0 exec'd the pinned ROLLBACK binary in place; the
    //     rollback image re-enters run() through the same detection
    //     path with attempt 1.
    //   * `TerminalFallback` — the ladder ended: every manifest-listed
    //     child was deliberately SIGKILLed + reaped through its
    //     escrowed pidfd (never fall through with live orphans), all
    //     escrow fds are closed, and — because the LISTENER was
    //     adopted as normal above — the daemon comes up serving.
    //     run() proceeds with NORMAL startup semantics: legacy
    //     `restore_sessions`, resuming from the H1-pinned stamps.
    //
    // The `None` arm is the design's *Fresh* outcome (no/invalid
    // manifest): today's fresh boot.
    if holder_active {
        // DESIGN_HOLDER_BRAIN_SPLIT phase 3, the mandated boot order
        // (O16): adopt (readers start per record as it lands) → arm →
        // THEN the slow MCP preflight → legacy restore for persisted
        // sessions the holder does NOT hold (fresh holder boot after a
        // reboot: restore spawns them THROUGH the holder via the spawn
        // seam; adopted uids are registry-skipped).
        if let Some(client) = holder_mode::global() {
            // The dying-brain persist hook (channel EOF / protocol
            // violation exits — the shutdown sequence's actual path).
            holder_mode::set_state_for_exit(&state);
            let boot = holder_boot
                .take()
                .expect("holder mode fetched the boot handshake at startup");
            holder_mode::adopt_at_boot(&state, client, boot);
            // The holder keeps the listener open during a brain replacement.
            // Serve only receipt reads after adoption, before the potentially
            // slow MCP self-test and remaining startup. All other RPCs stay
            // gated until the ordinary accept loop is ready.
            early_receipts = Some(start_early_receipt_listener(&listener, &state)?);
        }
        let preflight = mcp_config::run_mcp_preflight(server_override_owned.as_deref());
        {
            let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
            match preflight {
                Ok(summary) => {
                    eprintln!("cm-daemon: MCP preflight OK: {}", summary);
                    st.mcp_preflight = Some(Ok(summary));
                }
                Err(msg) => {
                    eprintln!(
                        "cm-daemon: \u{26a0}\u{fe0f}  MCP PREFLIGHT FAILED — every session \
                         spawned by this daemon will have a dead MCP server AND a dead cm \
                         Stop hook.\n{}",
                        msg
                    );
                    st.mcp_preflight = Some(Err(msg));
                }
            }
        }
        control::methods::restore_sessions(&state);
    } else {
    match reexec_handoff {
        Some(escrow) => {
            match reexec::complete_handoff(&state, escrow, reexec_enabled) {
                reexec::HandoffOutcome::Adopted {
                    adopted,
                    tombstoned,
                    total,
                } => {
                    eprintln!(
                        "cm-daemon: re-exec handoff — adopted {}/{} \
                         session(s){}; legacy restore_sessions skipped",
                        adopted,
                        total,
                        if tombstoned > 0 {
                            format!(
                                " ({} exited during the swap: reaped + \
                                 tombstoned)",
                                tombstoned
                            )
                        } else {
                            String::new()
                        },
                    );
                    // Phase 4g (audit gap 2): the non-spawning half of
                    // restore — see the outcome comment above. The
                    // children are alive; only derived maps are rebuilt.
                    let manifest = control::methods::rehydrate_derived_state(&state);
                    // The handoff record carries no model: take each
                    // adopted session's from the registry, else its
                    // transcript.
                    control::methods::backfill_session_models(&state, manifest.as_ref());
                }
                reexec::HandoffOutcome::TerminalFallback { killed, total } => {
                    eprintln!(
                        "cm-daemon: re-exec handoff ended in TERMINAL \
                         FALLBACK ({}/{} child(ren) deliberately \
                         killed+reaped) — running legacy restore_sessions \
                         (resume from pinned stamps); the inherited listener \
                         stays adopted, so the daemon serves through it",
                        killed, total,
                    );
                    control::methods::restore_sessions(&state);
                }
            }
        }
        None => control::methods::restore_sessions(&state),
    }
    } // !holder_active

    // doc/org-model.md §12: record this generation's capabilities (by its
    // lineage and epoch) so a later brain can vouch for it as its rollback
    // pin. After adoption/handoff, so a monolith's reexec_generation is set;
    // off the boot path (it hashes the binary).
    {
        let epoch = crate::capabilities::current_epoch(&state.lock().unwrap_or_else(|p| p.into_inner()));
        let _ = std::thread::Builder::new()
            .name("cm-capabilities".into())
            .spawn(move || crate::capabilities::record_boot(epoch));
    }

    // Restore only after all holder/re-exec adoption and fresh restoration.
    // Starting the tick earlier could overwrite the sidecar with an empty registry.
    if let Err(e) = agent_state::restore(&state.lock().unwrap_or_else(|p| p.into_inner())) {
        eprintln!("cm-daemon: could not restore agent state: {e}");
    }
    agent_state::start(&state)?;

    state.lock().unwrap_or_else(|p| p.into_inner()).messaging_registry_restored = true;
    if let Err(e) = messaging::rpc::initialize(&state) {
        eprintln!("cm-daemon: messaging pending: {e}");
    }
    // Registry restore must finish before persisting the name projection; an
    // early save could replace headless restore records with the TUI subset.
    state.lock().unwrap_or_else(|p| p.into_inner())
        .persist_sessions_best_effort();
    messaging::delivery::spawn(&state);
    messaging::tasks::spawn(&state);
    if let Err(e) = messaging::tasks::ensure_continuous_channel(&state) {
        eprintln!("cm-daemon: could not ensure #continuous channel: {e}");
    }
    items::start(&state);
    member_workspaces::start(&state);
    // #24: a rotation the previous brain left between stop and respawn
    // resumes its original transcript (after restore and adoption, so a
    // session that did come back is seen as live).
    rotation::recover_inflight(&state);
    rotation::start_policy(&state);
    handoff::start_worker(&state);
    usage::start(&state);
    staffing::start(&state);
    worktree_watch::start(&state);

    // Spawn the workflow on_idle poller — the daemon's SOLE workflow driver
    // since Phase 4 (the TUI is a pure observer). It fires transitions,
    // delivers activation prompts, and runs finalization/fresh-respawn for
    // every daemon-owned run.
    //
    // Phase 4: poller-spawn failure is now FATAL. Pre-Phase-4 it was
    // log-and-continue because the TUI still drove static `on_idle` for
    // opt-in-off sessions — but that residual is gone. With no poller, the
    // daemon would keep accepting `start_workflow` and returning run ids while
    // NOTHING delivers prompts or fires transitions: a silently-dead workflow
    // engine. Fail closed instead, so the operator sees the failure at startup
    // rather than discovering frozen runs later.
    let poller = std::sync::Arc::new(
        workflow::poller::WorkflowPoller::new(std::sync::Arc::clone(&state)),
    );
    poller.start().map_err(|e| {
        anyhow::anyhow!(
            "cm-daemon: workflow poller thread spawn failed: {}; refusing to \
             start — the poller is the daemon's only workflow driver, so a \
             daemon without it would accept start_workflow but never advance \
             any run",
            e,
        )
    })?;

    // Spawn the continuous-task scheduler — the daemon's SOLE periodic-fire
    // driver (Phase 3; the structural twin of the workflow poller). It fires
    // due Periodic tasks, respawns dead supervised Persistent sessions, and
    // reconciles leaked in_flight guards. Construction is unconditional: when
    // `[scheduler] enabled = false` the tick is a no-op (and `shutdown()` is a
    // no-op when never effectively running).
    //
    // Same FATAL-on-spawn posture as the poller: with no scheduler the daemon
    // would persist Periodic continuous tasks but never fire any of them — a
    // silently-dead scheduler. Fail closed so the operator sees it at startup.
    let scheduler = std::sync::Arc::new(
        continuous::scheduler::ContinuousScheduler::new(std::sync::Arc::clone(&state)),
    );
    scheduler.start().map_err(|e| {
        anyhow::anyhow!(
            "cm-daemon: continuous scheduler thread spawn failed: {}; refusing \
             to start — the scheduler is the daemon's only periodic-fire driver, \
             so a daemon without it would persist Periodic continuous tasks but \
             never fire any of them",
            e,
        )
    })?;

    // Ordinary-session schedules use the same durable native notification
    // queue as monitor wakes.  This is separate from the continuous-task
    // scheduler so existing continuous semantics remain unchanged.
    let wake_scheduler = std::sync::Arc::new(
        session_wake::WakeScheduler::new(std::sync::Arc::clone(&state)).map_err(|e| {
            anyhow::anyhow!("cm-daemon: session wake scheduler store load failed: {e}")
        })?,
    );
    wake_scheduler.start().map_err(|e| {
        anyhow::anyhow!(
            "cm-daemon: session wake scheduler thread spawn failed: {e}; refusing to start"
        )
    })?;

    // Spawn the terminal-task session sweep. A task reaching `done`/`archived`
    // by ANY route must close the workers it still owns; before this existed
    // only the `mark_subtask_done` MCP path did, so tasks finished through the
    // planning API, the TUI or the cloud left their workers alive and every one
    // of those pinned its checkout against the reaper forever (the reaper's
    // `live_session` refusal is evaluated before any age, so the inactivity
    // clock never started). Non-fatal on spawn failure, unlike the poller and
    // the scheduler: without it the daemon still does everything it promises,
    // it just stops tidying up after itself.
    let sweeper = std::sync::Arc::new(terminal_sweep::TerminalTaskSweeper::new(
        std::sync::Arc::clone(&state),
    ));
    if let Err(e) = sweeper.start() {
        eprintln!(
            "cm-daemon: terminal-task sweep thread spawn failed: {e}; continuing \
             without it — finished tasks will keep their worker sessions, and \
             their checkouts stay unreapable until an operator closes them"
        );
    }

    // Planning parent edges for tasks no TUI push carries (a headless host),
    // so the descendant-scope checks know a done subtask's parent without any
    // HTTP on the dispatch path. Non-fatal, like the sweep: without it scope
    // falls back to the pushed tree alone.
    let parent_refresher = std::sync::Arc::new(task_parent_refresh::TaskParentRefresher::new(
        std::sync::Arc::clone(&state),
    ));
    if let Err(e) = parent_refresher.start() {
        eprintln!(
            "cm-daemon: task parent refresh thread spawn failed: {e}; continuing \
             without it — on a host no TUI pushes to, done subtasks fall out of \
             their parent's scope"
        );
    }

    worktree_cleanup::bootstrap();

    if let Some((stop, worker)) = early_receipts {
        stop.store(true, std::sync::atomic::Ordering::Release);
        worker.join().map_err(|_| anyhow::anyhow!("early receipt listener panicked"))?;
        listener.set_nonblocking(false)?;
    }
    eprintln!("cm-daemon: allocator: {allocator}");
    eprintln!("cm-daemon: rpc ready after {:.3}s ({})", startup_at.elapsed().as_secs_f64(), path.display());
    for incoming in listener.incoming() {
        match incoming {
            Ok(stream) => {
                let state = state.clone();
                let _ = std::thread::Builder::new()
                    .name("cm-daemon-conn".into())
                    .spawn(move || handle_connection(stream, state));
            }
            Err(e) => {
                // EBADF on shutdown — listener dropped. Anything else is
                // worth surfacing so an operator can see why the loop
                // exited.
                if e.kind() != ErrorKind::Other {
                    eprintln!("cm-daemon: accept error: {}", e);
                }
                break;
            }
        }
    }

    // Best-effort cleanup. If the daemon was killed hard, the inode
    // stays and the next start's stale-socket probe handles it.
    let _ = std::fs::remove_file(&path);
    // 10d-2c-2-2-a: signal the poller to exit. The accept loop has
    // already broken (listener dropped or EBADF on shutdown), so
    // dispatch-side threads will wind down on their own; the
    // poller is the one long-running auxiliary that needs an
    // explicit signal.
    poller.shutdown();
    // Signal the continuous scheduler to exit + join, beside the poller. No-op
    // if it was never started (handle is None).
    scheduler.shutdown();
    Ok(())
}

/// During split adoption, allow only authorized receipt reads. The listener's
/// nonblocking flag is shared with the holder; it is restored before the main
/// accept loop takes ownership. No PTY input is issued from this path.
fn start_early_receipt_listener(
    listener: &std::os::unix::net::UnixListener,
    state: &std::sync::Arc<std::sync::Mutex<state::DaemonState>>,
) -> anyhow::Result<(std::sync::Arc<std::sync::atomic::AtomicBool>, std::thread::JoinHandle<()>)> {
    let early = listener.try_clone()?;
    early.set_nonblocking(true)?;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let state = state.clone();
    let worker = std::thread::Builder::new().name("cm-early-receipts".into()).spawn(move || {
        while !stopped.load(std::sync::atomic::Ordering::Acquire) {
            match early.accept() {
                Ok((mut stream, _)) => {
                    let state = state.clone();
                    let startup_finished = stopped.clone();
                    let _ = std::thread::Builder::new().name("cm-early-receipt-conn".into()).spawn(move || {
                        handle_connection_with_policy(&mut stream, state, CONNECTION_READ_TIMEOUT, CONNECTION_WRITE_TIMEOUT, Some(&startup_finished));
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(std::time::Duration::from_millis(20)),
                Err(e) => { eprintln!("cm-daemon: early receipt accept: {e}"); break; }
            }
        }
    })?;
    Ok((stop, worker))
}

/// Maximum time `handle_connection` waits for the request side of
/// one round trip. A client that connects and sends nothing (or
/// sends a partial length prefix and stalls) would otherwise park a
/// per-connection thread forever. 30 seconds is comfortably above
/// any legitimate latency we expect from local-host MCP traffic;
/// when the daemon goes remote (Phase 3) this gets revisited.
pub const CONNECTION_READ_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(30);

/// Maximum time the response side of one round trip can take.
/// Shorter than read because the response body is bounded
/// (`wire::MAX_REQUEST_BYTES`) and any legitimate consumer drains
/// it in milliseconds.
pub const CONNECTION_WRITE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(10);

/// Per-connection handler. Reads one request, dispatches it under
/// the state lock, writes the response, and closes. Errors and
/// timeouts are logged but never crash the accept loop — a
/// malformed or stalled client shouldn't take down the daemon.
fn handle_connection(
    mut stream: std::os::unix::net::UnixStream,
    state: std::sync::Arc<std::sync::Mutex<state::DaemonState>>,
) {
    handle_connection_with_timeouts(
        &mut stream,
        state,
        CONNECTION_READ_TIMEOUT,
        CONNECTION_WRITE_TIMEOUT,
    );
}

/// Inner form with explicit timeout parameters — tests use short
/// timeouts (a few hundred ms) so the silent-client case can be
/// exercised without making the suite slow.
fn handle_connection_with_timeouts(
    stream: &mut std::os::unix::net::UnixStream,
    state: std::sync::Arc<std::sync::Mutex<state::DaemonState>>,
    read_timeout: std::time::Duration,
    write_timeout: std::time::Duration,
) {
    handle_connection_with_policy(stream, state, read_timeout, write_timeout, None);
}

fn handle_connection_with_policy(
    stream: &mut std::os::unix::net::UnixStream,
    state: std::sync::Arc<std::sync::Mutex<state::DaemonState>>,
    read_timeout: std::time::Duration,
    write_timeout: std::time::Duration,
    startup_finished: Option<&std::sync::atomic::AtomicBool>,
) {
    // Best-effort: if setting the timeout fails (very unusual on
    // Unix sockets), proceed with the default-blocking behavior.
    // The lower-bound is that on any sane Linux we will get the
    // timeout we asked for.
    let _ = stream.set_read_timeout(Some(read_timeout));
    let _ = stream.set_write_timeout(Some(write_timeout));
    let peer_pid = peer_pid_of_stream(stream);

    let req = match control::wire::read_request(stream) {
        Ok(Some(req)) => req,
        Ok(None) => {
            // Client closed without sending — clean disconnect.
            return;
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            // Read timeout: the client connected and stalled. Log
            // briefly and let the thread terminate — the connection
            // is closed when `stream` drops.
            eprintln!(
                "cm-daemon: connection idle past {:?}, dropping",
                read_timeout
            );
            return;
        }
        Err(e) => {
            eprintln!("cm-daemon: read_request error: {}", e);
            return;
        }
    };
    // A connection accepted during adoption can finish its frame after the
    // handoff. Check readiness when the request is processed, not at accept.
    if startup_finished.is_some_and(|ready| !ready.load(std::sync::atomic::Ordering::Acquire))
        && req.method != "session.input_receipt" {
        let response = control::protocol::Response::err(req.id, control::protocol::ErrorCode::Conflict, "daemon startup in progress; retry");
        let _ = control::wire::write_response_or_error(stream, &response);
        return;
    }
    // `dispatch_request` returns a DispatchOutcome — most
    // methods produce `Done(response)`; `attach.open` produces
    // `AttachStream { response, handle }` on success so this
    // function can write the OK and then run the bidirectional
    // stream with a pre-built subscription (slice-10c-e-2
    // review-2 TOCTOU fix: subscription happens inside the same
    // lock as the ticket consume, not later in handle_attach_stream).
    let outcome = control::dispatch::dispatch_request_with_peer_pid(&state, &req, peer_pid);
    match outcome {
        control::dispatch::DispatchOutcome::Done(response) => {
            if let Err(e) = control::wire::write_response_or_error(stream, &response) {
                if e.kind() == std::io::ErrorKind::WouldBlock {
                    eprintln!(
                        "cm-daemon: write stalled past {:?}, dropping",
                        write_timeout
                    );
                } else {
                    eprintln!("cm-daemon: write_response error: {}", e);
                }
            }
        }
        control::dispatch::DispatchOutcome::Deferred(response) => {
            if let Err(e) = control::wire::write_response_or_error(stream, response.response()) {
                eprintln!("cm-daemon: deferred response write failed: {}", e);
            }
        }
        control::dispatch::DispatchOutcome::AttachStream { response, handle } => {
            if let Err(e) = control::wire::write_response(stream, &response) {
                eprintln!(
                    "cm-daemon: attach.open OK write failed: {} (dropping subscription)",
                    e
                );
                return;
            }
            control::stream::handle_attach_stream(stream, state, handle);
        }
        // 10e-b: manifest.watch streaming. Same shape as
        // AttachStream — write the OK response, then transition
        // the connection to the manifest-stream loop.
        control::dispatch::DispatchOutcome::ManifestWatchStream { response, handle } => {
            if let Err(e) = control::wire::write_response(stream, &response) {
                eprintln!(
                    "cm-daemon: manifest.watch OK write failed: {} (dropping subscription)",
                    e
                );
                return;
            }
            control::stream::handle_manifest_watch_stream(stream, handle);
        }
        // 11b: events.subscribe streaming. Same shape as the
        // 10e-b ManifestWatchStream arm.
        control::dispatch::DispatchOutcome::EventsSubscribeStream { response, handle } => {
            if let Err(e) = control::wire::write_response(stream, &response) {
                eprintln!(
                    "cm-daemon: events.subscribe OK write failed: {} (dropping subscription)",
                    e
                );
                return;
            }
            control::stream::handle_events_subscribe_stream(stream, handle);
        }
    }
}

/// Read the connected Unix peer's PID. This is transport metadata used only
/// for the operator-token messaging guard; any failure deliberately returns
/// `None` so Owner's socket path remains available.
fn peer_pid_of_stream(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::unix::io::AsRawFd;

    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 || len < std::mem::size_of::<libc::ucred>() as libc::socklen_t || cred.pid <= 0 {
        eprintln!(
            "cm-daemon: warning: unable to read Unix control-socket peer credentials: {}; allowing operator request",
            std::io::Error::last_os_error()
        );
        return None;
    }
    Some(cred.pid as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::env_lock;
    use std::io::ErrorKind;
    use tempfile::TempDir;

    // A connection accepted during startup may complete its request only after
    // the main listener is ready. The gate must follow readiness, not accept time.
    #[test]
    fn review_147_input_after_listener_handoff() {
        use std::io::Write;
        use std::sync::{Arc, Mutex, atomic::Ordering};
        use std::time::{Duration, Instant};
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("control.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let state = Arc::new(Mutex::new(state::DaemonState::new()));
        let (stop, worker) = start_early_receipt_listener(&listener, &state).unwrap();
        let mut client = std::os::unix::net::UnixStream::connect(&path).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let body = serde_json::to_vec(&serde_json::json!({
            "id":"late-input", "caller":{"token_id":"test"}, "method":"send_input",
            "params":{"session_uid":"ts-absent", "text":"hello"}
        })).unwrap();
        client.write_all(&(body.len() as u32).to_be_bytes()).unwrap();
        // Both threads share the truncated Linux comm name. Waiting for two
        // proves the early accept worker has spawned this connection handler.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let n = std::fs::read_dir("/proc/self/task").unwrap().filter_map(Result::ok)
                .filter(|e| std::fs::read_to_string(e.path().join("comm"))
                    .map(|s| s.trim() == "cm-early-receip").unwrap_or(false)).count();
            if n >= 2 { break; }
            assert!(Instant::now() < deadline, "early connection was not accepted");
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        listener.set_nonblocking(false).unwrap();
        // Normal startup has completed before the client sends the request.
        client.write_all(&body).unwrap();
        let response = control::wire::read_response(&mut client).unwrap().unwrap();
        let message = response.error.map(|e| e.message).unwrap_or_default();
        assert!(!message.contains("daemon startup in progress"),
            "post-handoff input was incorrectly rejected: {message}");
    }

    /// The doc's acceptance criterion: "running it twice fails fast on
    /// the stale-socket probe."
    ///
    /// Acquires `env_lock` because `bind_socket` transiently mutates
    /// the process umask through `bind_with_tight_umask`; concurrent
    /// tests creating tempdirs would otherwise see the tightened
    /// umask during the race window and end up with directories that
    /// can't be traversed.
    #[test]
    fn second_bind_against_running_daemon_returns_addr_in_use() {
        let _g = env_lock();
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("daemon.sock");

        let _listener = bind_socket(&path).expect("first bind");

        let err = bind_socket(&path).expect_err("second bind must fail");
        assert_eq!(
            err.kind(),
            ErrorKind::AddrInUse,
            "expected AddrInUse, got {:?}",
            err.kind()
        );
    }

    /// A stale socket file with no live listener should be unlinked
    /// and the bind should succeed — that's the recovery path after
    /// a crashed daemon.
    ///
    /// `env_lock` rationale: same as above — `bind_socket` flips
    /// umask during the bind, and a `std::fs::write` racing that
    /// can fail mysteriously with `EACCES`.
    #[test]
    fn second_bind_replaces_stale_socket_file() {
        let _g = env_lock();
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("daemon.sock");

        // Create a regular file at the path — `UnixStream::connect`
        // will refuse, simulating the "stale inode" case.
        std::fs::write(&path, b"stale").expect("write stale file");
        assert!(path.exists());

        let _listener = bind_socket(&path).expect("stale-cleanup bind should succeed");
    }

    /// Proves the atomic guarantee: the `bind(2)` syscall itself lands
    /// the inode at 0o600, *without* relying on the belt-and-suspenders
    /// chmod that `bind_socket` runs afterwards. If the umask scope
    /// regresses (e.g. someone removes it or moves the umask call
    /// outside `bind_with_tight_umask`), this test catches it because
    /// the chmod step isn't on this codepath.
    ///
    /// Closes the bind/chmod TOCTOU window the slice-4 reviewer flagged
    /// on the custom-path case (`CM_DAEMON_SOCKET=/tmp/x.sock`, parent
    /// not chmod'd to 0o700, so other local users could potentially
    /// race a connect between bind and chmod).
    #[test]
    fn umask_scoped_bind_lands_at_0600_before_any_chmod() {
        let _g = env_lock();
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("daemon.sock");

        // SAFETY: process-global umask, serialized via env_lock.
        // Setting 0o000 means a naive AF_UNIX bind would land at 0o666.
        // The umask scope inside `bind_with_tight_umask` must tighten
        // it to 0o600 *during* the bind syscall.
        let prev_umask = unsafe { libc::umask(0o000) };
        let listener_result = bind_with_tight_umask(&path);
        unsafe {
            libc::umask(prev_umask);
        }
        let _listener = listener_result.expect("bind under permissive umask");

        let mode = std::fs::metadata(&path)
            .expect("stat socket")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "bind step alone yielded {:o}; umask scope did not apply",
            mode & 0o777,
        );
    }

    /// End-to-end check on the full `bind_socket` pipeline. With the
    /// umask scope this is now redundant with
    /// `umask_scoped_bind_lands_at_0600_before_any_chmod`, but it
    /// stays as the belt-and-suspenders test: any future regression
    /// that removes BOTH the umask scope and the post-bind chmod
    /// trips this.
    #[test]
    fn socket_is_0600_regardless_of_umask() {
        let _g = env_lock();
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().join("daemon.sock");

        // SAFETY: `umask(2)` is process-global. The `env_lock`
        // mutex above serializes us against any other test that touches
        // process-global state. We restore the previous umask before
        // returning. We do NOT use a Drop-based guard because a panic
        // between the two calls would leave the test-binary's umask
        // permanently at 0o000 — bad for any subsequent test. A
        // straight-line restore is the right shape here; if the bind
        // panics, the test fails anyway and the test binary exits.
        let prev_umask = unsafe { libc::umask(0o000) };
        let bind_result = bind_socket(&path);
        unsafe { libc::umask(prev_umask) };

        let _listener = bind_result.expect("bind under permissive umask");

        let mode = std::fs::metadata(&path)
            .expect("stat socket")
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "socket mode is {:o}, expected 0o600",
            mode & 0o777,
        );
    }

    /// Parent dir is tightened to 0o700 by `bind_socket` *only* when
    /// the path being bound matches the canonical default
    /// `$HOME/.cm/daemon.sock`. To drive that branch, the test points
    /// HOME at a tempdir and binds the canonical path under it.
    ///
    /// Belt-and-suspenders: also clears `$CM_DAEMON_SOCKET` for the
    /// test scope so a shell that exports it doesn't shift `default_socket_path`
    /// without affecting the canonical check — the policy is now
    /// path-driven, but a clean env makes the test's intent obvious.
    #[test]
    fn parent_dir_is_0700_after_bind() {
        let _g = env_lock();
        let dir = TempDir::new().expect("tempdir");

        // Snapshot and clear the two env vars that affect path resolution.
        let prev_home = std::env::var_os("HOME");
        let prev_sock = std::env::var_os("CM_DAEMON_SOCKET");
        std::env::set_var("HOME", dir.path());
        std::env::remove_var("CM_DAEMON_SOCKET");

        // Now the canonical default points inside the tempdir; binding
        // it triggers the parent-hardening branch.
        let parent = dir.path().join(".cm");
        std::fs::create_dir_all(&parent).expect("mkparent");
        // Set permissive perms on purpose so the bind has work to do.
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755))
            .expect("loose parent");

        let path = parent.join("daemon.sock");
        let listener_result = bind_socket(&path);

        // Restore env before assertions so a panic doesn't leak state
        // into adjacent tests sharing `env_lock`.
        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
        if let Some(s) = prev_sock {
            std::env::set_var("CM_DAEMON_SOCKET", s);
        }

        let _listener = listener_result.expect("bind");
        let parent_mode = std::fs::metadata(&parent)
            .expect("stat parent")
            .permissions()
            .mode();
        assert_eq!(
            parent_mode & 0o777,
            0o700,
            "parent mode is {:o}, expected 0o700",
            parent_mode & 0o777,
        );
    }

    /// Counterpart to `parent_dir_is_0700_after_bind`: binding a path
    /// that *isn't* the canonical default must leave its parent alone,
    /// no matter what `$CM_DAEMON_SOCKET` is set to. This is the
    /// behavior change in the slice-6 review fix — pre-fix, an env var
    /// pointing at `/tmp/x.sock` would have caused `bind_socket(&tempdir_path)`
    /// to leave the tempdir parent alone, but `bind_socket(&/tmp/x.sock)`
    /// would have hardened `/tmp`. The new path-driven policy makes
    /// the answer "are we binding the canonical default?" the only
    /// question that matters.
    #[test]
    fn parent_dir_left_alone_on_non_canonical_path() {
        let _g = env_lock();
        let dir = TempDir::new().expect("tempdir");
        let prev_home = std::env::var_os("HOME");
        let prev_sock = std::env::var_os("CM_DAEMON_SOCKET");
        // Set HOME to somewhere that *isn't* the tempdir so that
        // the canonical default and the bound path are guaranteed
        // not to match.
        std::env::set_var("HOME", "/nonexistent-home-for-test");
        // Setting CM_DAEMON_SOCKET to the path we're about to bind
        // would have triggered hardening under the OLD env-driven
        // logic; under the new policy it has no effect on hardening.
        let path = dir.path().join("ambient.sock");
        std::env::set_var("CM_DAEMON_SOCKET", &path);

        // Capture the parent's mode before bind so we can prove it
        // didn't change.
        let parent = dir.path().to_path_buf();
        let before = std::fs::metadata(&parent)
            .expect("stat parent before")
            .permissions()
            .mode()
            & 0o777;

        let listener_result = bind_socket(&path);

        match prev_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
        match prev_sock {
            Some(s) => std::env::set_var("CM_DAEMON_SOCKET", s),
            None => std::env::remove_var("CM_DAEMON_SOCKET"),
        }

        let _listener = listener_result.expect("bind");
        let after = std::fs::metadata(&parent)
            .expect("stat parent after")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            before, after,
            "non-canonical parent must not be modified: was {:o}, now {:o}",
            before, after,
        );
    }

    /// The default path honors `$CM_DAEMON_SOCKET`. Setting the env
    /// var in a test is process-wide; we don't actually bind here,
    /// just resolve. Serialized via `env_lock`.
    #[test]
    fn default_path_respects_env_override() {
        let _g = env_lock();

        struct EnvGuard {
            prev: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.prev.take() {
                    Some(v) => std::env::set_var("CM_DAEMON_SOCKET", v),
                    None => std::env::remove_var("CM_DAEMON_SOCKET"),
                }
            }
        }
        let _restore = EnvGuard {
            prev: std::env::var_os("CM_DAEMON_SOCKET"),
        };

        std::env::set_var("CM_DAEMON_SOCKET", "/tmp/cm-daemon-test-override.sock");
        let p = default_socket_path();
        assert_eq!(p, PathBuf::from("/tmp/cm-daemon-test-override.sock"));
    }

    /// Without `$CM_DAEMON_SOCKET`, the default lands under `$HOME/.cm`.
    /// Serialized via `env_lock`.
    #[test]
    fn default_path_uses_home_dot_cm() {
        let _g = env_lock();

        struct EnvGuard {
            prev_sock: Option<std::ffi::OsString>,
            prev_home: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.prev_sock.take() {
                    Some(v) => std::env::set_var("CM_DAEMON_SOCKET", v),
                    None => std::env::remove_var("CM_DAEMON_SOCKET"),
                }
                match self.prev_home.take() {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
        let _restore = EnvGuard {
            prev_sock: std::env::var_os("CM_DAEMON_SOCKET"),
            prev_home: std::env::var_os("HOME"),
        };

        std::env::remove_var("CM_DAEMON_SOCKET");
        std::env::set_var("HOME", "/home/test-user");
        let p = default_socket_path();
        assert_eq!(p, PathBuf::from("/home/test-user/.cm/daemon.sock"));
    }

    /// The named slice-10c-b review regression: `CM_DAEMON_SOCKET=""`
    /// (literal empty) must NOT be treated as an override. Without
    /// the `env_socket_override` hygiene, `default_socket_path`
    /// would return `PathBuf::from("")` and downstream
    /// `absolutize_socket_path("")` would join cwd — the daemon
    /// would bind to (or poll for) the worktree directory itself.
    ///
    /// With the fix, the fn falls back to `$HOME/.cm/daemon.sock`.
    /// We also check the whitespace-only variant since that's the
    /// other common "accidentally unset" shape (a shell expansion
    /// that produced spaces).
    #[test]
    fn default_path_treats_empty_env_as_unset() {
        let _g = env_lock();

        struct EnvGuard {
            prev_sock: Option<std::ffi::OsString>,
            prev_home: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match self.prev_sock.take() {
                    Some(v) => std::env::set_var("CM_DAEMON_SOCKET", v),
                    None => std::env::remove_var("CM_DAEMON_SOCKET"),
                }
                match self.prev_home.take() {
                    Some(v) => std::env::set_var("HOME", v),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
        let _restore = EnvGuard {
            prev_sock: std::env::var_os("CM_DAEMON_SOCKET"),
            prev_home: std::env::var_os("HOME"),
        };

        std::env::set_var("HOME", "/home/empty-env-test");

        // Case 1: literal empty.
        std::env::set_var("CM_DAEMON_SOCKET", "");
        let p = default_socket_path();
        assert_eq!(
            p,
            PathBuf::from("/home/empty-env-test/.cm/daemon.sock"),
            "literal empty CM_DAEMON_SOCKET must fall back to default — NOT be treated as an override (got {})",
            p.display(),
        );

        // Case 2: whitespace-only.
        std::env::set_var("CM_DAEMON_SOCKET", "   \t ");
        let p = default_socket_path();
        assert_eq!(
            p,
            PathBuf::from("/home/empty-env-test/.cm/daemon.sock"),
            "whitespace-only CM_DAEMON_SOCKET must fall back to default (got {})",
            p.display(),
        );

        // Sanity: padded valid override still resolves (trimmed).
        std::env::set_var("CM_DAEMON_SOCKET", "  /tmp/explicit.sock  ");
        let p = default_socket_path();
        assert_eq!(
            p,
            PathBuf::from("/tmp/explicit.sock"),
            "padded valid override must be trimmed and used",
        );
    }
}

pub mod agent_memory;
#[cfg(test)]
mod review_147_readiness_regression {
    use super::*;
    use std::sync::{Arc, Mutex, atomic::Ordering};
    use std::time::Duration;

    #[test]
    fn startup_input_is_rejected_and_fresh_post_startup_connection_is_dispatched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let state = Arc::new(Mutex::new(state::DaemonState::new()));
        let request = control::protocol::Request {
            id: "readiness".into(),
            caller: control::protocol::Caller::operator("test"),
            method: "send_input".into(),
            params: serde_json::json!({"session_uid":"ts-absent", "text":"hello"}),
        };
        let (stop, worker) = start_early_receipt_listener(&listener, &state).unwrap();
        let mut early = std::os::unix::net::UnixStream::connect(&path).unwrap();
        early.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        control::wire::write_request(&mut early, &request).unwrap();
        let response = control::wire::read_response(&mut early).unwrap().unwrap();
        assert_eq!(response.error.unwrap().message, "daemon startup in progress; retry");
        stop.store(true, Ordering::Release);
        worker.join().unwrap();
        listener.set_nonblocking(false).unwrap();
        let mut ready = std::os::unix::net::UnixStream::connect(&path).unwrap();
        ready.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (server, _) = listener.accept().unwrap();
        let handler = std::thread::spawn(move || handle_connection(server, state));
        control::wire::write_request(&mut ready, &request).unwrap();
        let response = control::wire::read_response(&mut ready).unwrap().unwrap();
        handler.join().unwrap();
        assert!(!response.ok);
        assert!(!response.error.unwrap().message.contains("daemon startup in progress"));
    }
}
