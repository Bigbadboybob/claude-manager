//! Slice 12f: `daemon.toml` schema, loader, and security
//! validation.
//!
//! Phase 3's host model splits "where the TUI runs" from "where
//! the agent process runs". A remote-host cm-daemon (on the
//! cm-manager VM, a Mac mini, etc.) can't borrow the TUI's
//! local env vars (`CM_API_URL`, `CM_API_TOKEN`,
//! `CM_MCP_SERVER` paths) because those refer to TUI-side
//! files. The daemon needs its own config source.
//!
//! `daemon.toml` lives next to the daemon binary (or at
//! `~/.cm/daemon.toml` on a workstation) and is read once at
//! startup. Every spawned agent process inherits env from this
//! config, overriding whatever the TUI's `start_session` RPC
//! sent.
//!
//! ## Security: 0o600 + api_token-leak guard
//!
//! daemon.toml carries `api_token` (planning-API HTTP bearer).
//! Operators sometimes drop it into `/etc/` with world-readable
//! perms — that would leak the bearer to any local user. The
//! loader refuses to start when the file is world-readable AND
//! contains a non-empty `api_token`. Loud failure beats silent
//! leak.
//!
//! ## Missing file: inline defaults
//!
//! For the local workstation case (no daemon.toml on disk), the
//! loader returns sensible defaults that match what the TUI
//! injects today: empty api_url / api_token (planning API
//! disabled), mcp_server_path discovered via the existing
//! `crate::workflow::spawn::mcp_server_path()` resolver, etc.
//! This means existing local deployments keep working without
//! a config-file change.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Per-transport auth model. `daemon.toml`'s `[auth] mode` field.
///
/// - `SshTrust`: SSH session IS the auth boundary. Daemon
///   accepts any Operator-tagged frame on connections from
///   its listen socket. Used by slice 12d (SSH-unix tunnel
///   transport).
/// - `Token`: an `auth.hello` frame is required as the first
///   frame after TLS handshake. Token compared in constant
///   time against `CM_DAEMON_TOKEN`. Used by slice 12h
///   (TLS-TCP transport).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthMode {
    SshTrust,
    Token,
}

impl Default for AuthMode {
    fn default() -> Self {
        // 12d ships first; default to its model so a config
        // file with `[auth]` omitted doesn't accidentally
        // require token-mode handshakes.
        AuthMode::SshTrust
    }
}

/// `[auth]` section.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AuthConfig {
    #[serde(default)]
    pub mode: AuthMode,
}

/// `[tls]` section. Optional — when absent, the daemon binds only
/// its Unix control socket. When present, the daemon ALSO binds a
/// rustls TCP listener on `listen_addr` and requires every
/// connection's first frame to be `auth.hello` carrying the
/// `CM_DAEMON_TOKEN` value (slice 12h).
///
/// All three fields are required. The loader does NOT auto-create
/// or auto-generate certs; operators run the documented openssl
/// invocation on the VM (see PR description / `doc/`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TlsConfig {
    /// PEM-encoded server certificate (or chain). Absolute path;
    /// the daemon reads it at startup. Self-signed certs are
    /// expected — the TUI pins SHA-256 of the leaf, not a chain
    /// of trust.
    pub cert_path: String,
    /// PEM-encoded private key matching `cert_path`. Accepts
    /// `PRIVATE KEY` (PKCS#8), `RSA PRIVATE KEY`, or
    /// `EC PRIVATE KEY` (SEC1) blocks. Mode 0o600 is the
    /// operator's responsibility — the daemon does NOT validate
    /// it here because key/cert perms are usually file-system-
    /// owner enforced (sudo / systemd User=).
    pub key_path: String,
    /// `host:port` to bind. Production: `0.0.0.0:8443` behind a
    /// firewall rule scoped to the operator's IP (NOT
    /// `0.0.0.0/0`).
    pub listen_addr: String,
}

/// `[[repo]]` allowlist entry — a repo the daemon is permitted to clone
/// on demand (Phase 2, remote-session-execution). `name` is matched
/// against the requested repo's shortname and `url` against the requested
/// URL; `url` is also the actual `git clone` source. The allowlist is the
/// default-deny complement to `allow_clone`: cloning arbitrary URLs runs
/// code-fetch on the host, so it's opt-in per-repo (or globally via
/// `allow_clone`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct RepoAllowEntry {
    pub name: String,
    pub url: String,
}

/// `[scheduler]` section — Continuous Tasks Phase 3. Tunables for the daemon's
/// periodic-fire driver (`continuous::scheduler::ContinuousScheduler`, the
/// structural twin of `workflow::poller::WorkflowPoller`). Every field is
/// `#[serde(default)]`, and the section itself is `#[serde(default)]` on
/// `DaemonConfig`, so an existing `daemon.toml` with no `[scheduler]` section
/// still loads (the local-workstation + cm-manager configs predate it).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SchedulerConfig {
    /// Master on/off for the scheduler. `false` makes the scheduler's
    /// `tick_once` a no-op (lib.rs still constructs+starts the thread) so no
    /// Periodic continuous task ever fires. Default `true`.
    #[serde(default = "default_scheduler_enabled")]
    pub enabled: bool,
    /// Tick cadence in MICROSECONDS — same vocab as the poller's `tick_micros`
    /// (`workflow::poller::DEFAULT_TICK_INTERVAL_MICROS = 250_000`). The
    /// scheduler seeds its own `tick_micros` from this value (clamped to a
    /// 1 ms floor, falling back to the default when `0`); keeping it in micros
    /// avoids diverging from the twin and the clamp math. Default `250_000`
    /// (250 ms).
    #[serde(default = "default_scheduler_tick_micros")]
    pub tick_interval: u64,
    /// Disk guard: the maximum number of live worktrees under `~/.cm/worktrees`
    /// the daemon will mint. `None` (default) = unguarded. Enforced at worktree
    /// CREATION (`worktree::create_worktree` / `create_subtask_worktree`, i.e.
    /// every daemon mint path: `continuous.create`, `create_subtask` branch
    /// mode, `mcp_start_session`'s task-worktree mint) — reusing an existing
    /// worktree is always allowed. Wired into the guard at daemon startup via
    /// `worktree::set_max_worktrees`. (Pre-2026-08 this field was parsed but
    /// enforced NOWHERE — the operator believed a disk guard existed while 148
    /// worktrees filled the disk to 99% on 2026-08-17.)
    #[serde(default)]
    pub max_worktrees: Option<u32>,
    /// Default per-fire memory cap, applied to continuous spawns as the
    /// memory-cap triple (`memory_cap_bytes` / `memory_cap_hard_bytes` /
    /// `cgroup_prefix`) unless a task overrides it via
    /// `ContinuousTask::mem_cap_bytes`. `0` opts out (uncapped, the default).
    ///
    /// Accepts either an integer (BYTES) or a unit string: `"6G"`, `"512M"`,
    /// `"4GiB"` (1024-based; suffixes K/M/G/T with optional `iB`/`B`). A
    /// non-zero value below 64 MiB is REJECTED at config load — this field
    /// used to silently accept `default_cap = 3` as a **3-byte** MemoryMax
    /// (set on cm-manager 2026-08-14 in the belief it was a concurrency cap),
    /// so absurd values now fail loudly instead of arming a boot trap.
    ///
    /// A non-zero cap also needs a usable `systemd-run --user --scope` (a
    /// reachable user manager bus — see DESIGN_MEMORY_CAP.md "Daemon-side
    /// capping"); without one the spawn degrades to uncapped with a logged
    /// reason.
    #[serde(
        default = "default_scheduler_default_cap",
        deserialize_with = "de_mem_cap_bytes"
    )]
    pub default_cap: u64,
    /// Continuous Tasks Phase 3b (stuck-story watchdog): how many investigators
    /// the watchdog may spawn for one stuck fresh run before it gives up and
    /// auto-escalates (last_run → Stuck). Counted in
    /// `ContinuousTask::investigation_count` (reset on every fresh fire).
    /// Default `2`.
    #[serde(default = "default_scheduler_max_investigations")]
    pub max_investigations: u32,
    /// Continuous Tasks Phase 3b (stuck-story watchdog): the spawned
    /// investigator's OWN runtime budget in SECONDS — so a wedged investigator
    /// is itself bounded and eventually auto-escalates. The per-task worker
    /// budget is `ContinuousTask::max_runtime_secs` (`None` = watchdog off);
    /// this is the investigator-session analogue. Default `600` (10 min).
    #[serde(default = "default_scheduler_investigator_runtime_secs")]
    pub default_investigator_runtime_secs: u32,
    /// Continuous Tasks: persistent-orchestrator stall detection. A persistent
    /// (long-lived) orchestrator that received a fire but produced NO transcript
    /// growth within this many SECONDS is wedged (e.g. parked at an interactive
    /// rate-limit / trust modal a headless `send_input` can't drive). The
    /// scheduler SURFACES it (daemon-log alert + a `"stalled"` runs.jsonl line),
    /// one alert per fire episode — it does NOT auto-kill or auto-spawn, because
    /// the dominant cause (shared-account rate-limit) would also block any
    /// investigator we spawned; recovery stays the operator's call. `None`
    /// (default) = OFF (opt-in — avoids false positives on genuinely-long tool
    /// calls until the operator has calibrated a budget). A sane value is `1800`
    /// (30 min). Applies to `RunMode::Persistent` only; the Fresh analogue is
    /// per-task `max_runtime_secs` (the watchdog).
    #[serde(default)]
    pub persistent_max_stall_secs: Option<u32>,
    /// Consumer-wedge watchdog (2026-08-03 incident): a Consumer task whose
    /// active run is still `Running` while its live session's transcript ends
    /// in a COMPLETED turn (or a delivered-but-unanswered prompt) and has been
    /// quiet for this many SECONDS is wedged — the agent finished (or died)
    /// without `report_done`, and the run-active due-gate would otherwise skip
    /// every future fire forever. The scheduler auto-closes such a run
    /// (`Running → Failed`, a `"wedge_closed"` runs.jsonl line, an operator
    /// alert) so the due-gate refires naturally — bounded by
    /// [`SchedulerConfig::wedge_close_limit`]. Must comfortably exceed the
    /// longest legitimate "turn ended, waiting for a monitor wake" gap (a
    /// worker the orchestrator parked on can run ~25 min). `0` = OFF.
    /// Default `3600` (1 h — the incident wedge lasted 3.5 DAYS).
    #[serde(default = "default_scheduler_wedge_grace_secs")]
    pub consumer_wedge_grace_secs: u64,
    /// Consecutive wedge auto-closes (no intervening clean completion) after
    /// which the scheduler STOPS closing and escalates instead — a repeatedly
    /// wedging consumer means something systemic, and every auto-close+refire
    /// claims (and acks) real queue items into a broken orchestrator. The
    /// counter is `ContinuousTask::consecutive_wedge_closes`, reset by
    /// `report_done` / a clean exit / an operator `force_done`. Default `3`.
    #[serde(default = "default_scheduler_wedge_close_limit")]
    pub wedge_close_limit: u32,
    /// Staged-Consumer-batch retention: how many `<worktree>/.queue/batch-N.json`
    /// files a Consumer task keeps. Every Consumer fire writes one and nothing
    /// ever deleted them, so a task firing hourly accumulated them forever.
    /// Pruned at STAGE time (newest N by seq survive), and never below what
    /// recovery needs: the batch of a run still `Running` or account-blocked is
    /// always retained, because
    /// `scheduler::replay_account_blocked_consumer_batch` has no other source
    /// for those items (delivery-time ack already moved them to `consumed`, so
    /// the API's claimed→pending requeue cannot reach them). `0` = keep
    /// everything (pruning off). Default `50`.
    #[serde(default = "default_scheduler_consumer_batch_keep")]
    pub consumer_batch_keep: u64,
}

fn default_scheduler_enabled() -> bool {
    true
}

fn default_scheduler_tick_micros() -> u64 {
    // Poller-class cadence — mirrors `workflow::poller::DEFAULT_TICK_INTERVAL_MICROS`.
    250_000
}

fn default_scheduler_default_cap() -> u64 {
    // 0 — UNCAPPED by default. A per-fire memory cap requires a usable
    // `systemd-run --user --scope` (a reachable user manager bus); when the
    // daemon runs as a system service without one, a non-zero default only
    // creates a boot trap for new tasks (they degrade to uncapped anyway, or —
    // before the capability probe — failed the fire outright). Every live
    // continuous task opts out (`mem_cap_bytes: 0`), so the safe, honest
    // default matches usage: no cap unless a task explicitly sets one, or the
    // operator sets `[scheduler] default_cap` on a host where caps work.
    0
}

/// Floor for a NON-ZERO memory cap: 64 MiB. Anything smaller cannot hold any
/// agent process and is diagnostic of the "bare small integer" config mistake
/// (`default_cap = 3` = a 3-byte MemoryMax). `0` (uncapped) is always valid.
pub const MEM_CAP_MIN_BYTES: u64 = 64 * 1024 * 1024;
/// Ceiling: 1 TiB. Nothing this daemon hosts legitimately wants more; a value
/// above it is a units mistake in the other direction.
pub const MEM_CAP_MAX_BYTES: u64 = 1024 * 1024 * 1024 * 1024;

/// Validate a memory-cap byte value (shared by the `[scheduler] default_cap`
/// deserializer and the per-task `mem_cap_bytes` RPC params). `0` = uncapped =
/// always fine; a non-zero value must land in `[MEM_CAP_MIN_BYTES,
/// MEM_CAP_MAX_BYTES]`.
pub fn validate_mem_cap_bytes(v: u64) -> Result<(), String> {
    if v == 0 {
        return Ok(());
    }
    if v < MEM_CAP_MIN_BYTES {
        return Err(format!(
            "memory cap {} parses as a {}-BYTE MemoryMax, which is absurd (this \
             field is bytes, not a count). Use a unit string like \"6G\" / \
             \"512M\", a byte value >= {} (64 MiB), or 0 to disable",
            v, v, MEM_CAP_MIN_BYTES,
        ));
    }
    if v > MEM_CAP_MAX_BYTES {
        return Err(format!(
            "memory cap {} exceeds {} (1 TiB) — almost certainly a units \
             mistake; use a unit string like \"6G\"",
            v, MEM_CAP_MAX_BYTES,
        ));
    }
    Ok(())
}

/// Parse a human memory-size string: bare digits are BYTES; suffixes `K`/`M`/
/// `G`/`T` (case-insensitive, optionally followed by `iB`/`B`) are 1024-based.
/// `"6G"` → 6442450944, `"512MiB"` → 536870912.
pub fn parse_mem_size(s: &str) -> Result<u64, String> {
    let t = s.trim();
    if t.is_empty() {
        return Err("empty memory size".into());
    }
    let digits_end = t
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(t.len());
    if digits_end == 0 {
        return Err(format!("memory size '{}' has no leading number", s));
    }
    let num: u64 = t[..digits_end]
        .parse()
        .map_err(|e| format!("memory size '{}': {}", s, e))?;
    let suffix = t[digits_end..].trim();
    let mult: u64 = match suffix.to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024 * 1024,
        "G" | "GB" | "GIB" => 1024 * 1024 * 1024,
        "T" | "TB" | "TIB" => 1024u64.pow(4),
        other => {
            return Err(format!(
                "memory size '{}': unknown unit '{}' (use K/M/G/T)",
                s, other,
            ))
        }
    };
    num.checked_mul(mult)
        .ok_or_else(|| format!("memory size '{}' overflows u64", s))
}

/// serde deserializer for `[scheduler] default_cap`: accepts an integer
/// (bytes) or a unit string, then validates via [`validate_mem_cap_bytes`] so
/// an absurd value refuses the config at LOAD (the daemon's startup is loud)
/// instead of arming a 3-byte cap.
fn de_mem_cap_bytes<'de, D>(d: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as DeError;
    struct MemCapVisitor;
    impl serde::de::Visitor<'_> for MemCapVisitor {
        type Value = u64;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a byte count or a unit string like \"6G\" (0 = uncapped)")
        }
        fn visit_u64<E: DeError>(self, v: u64) -> Result<u64, E> {
            validate_mem_cap_bytes(v).map_err(E::custom)?;
            Ok(v)
        }
        fn visit_i64<E: DeError>(self, v: i64) -> Result<u64, E> {
            let v = u64::try_from(v)
                .map_err(|_| E::custom(format!("memory cap {} is negative", v)))?;
            self.visit_u64(v)
        }
        fn visit_str<E: DeError>(self, s: &str) -> Result<u64, E> {
            let v = parse_mem_size(s).map_err(E::custom)?;
            validate_mem_cap_bytes(v).map_err(E::custom)?;
            Ok(v)
        }
    }
    d.deserialize_any(MemCapVisitor)
}

fn default_scheduler_max_investigations() -> u32 {
    // Two investigators per stuck run before the watchdog auto-escalates
    // (DESIGN_CONTINUOUS_TASKS.md §11).
    2
}

fn default_scheduler_investigator_runtime_secs() -> u32 {
    // 10 minutes — the investigator session's own runtime budget so a wedged
    // investigator is itself bounded and auto-escalates.
    600
}

fn default_scheduler_wedge_grace_secs() -> u64 {
    // 1 hour of post-turn silence before a Running consumer run is judged
    // wedged. Longest legitimate silent gap is a monitor-parked worker
    // (~25 min budget) + delivery slack; 1 h leaves >2× headroom while
    // detecting in 1 h what the 2026-08-03 incident left invisible for 3.5 d.
    3600
}

fn default_scheduler_consumer_batch_keep() -> u64 {
    // 50 batches ≈ two days of hourly fires — deep enough to debug "what did
    // that run actually get?" long after the fact, bounded enough that a
    // long-lived consumer's worktree doesn't grow without limit.
    50
}

fn default_scheduler_wedge_close_limit() -> u32 {
    // Three consecutive auto-closes, then escalate: enough to self-heal a
    // flaky missed report_done, few enough that a systemically-broken
    // consumer doesn't burn its queue via close→refire churn.
    3
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            enabled: default_scheduler_enabled(),
            tick_interval: default_scheduler_tick_micros(),
            max_worktrees: None,
            default_cap: default_scheduler_default_cap(),
            max_investigations: default_scheduler_max_investigations(),
            default_investigator_runtime_secs: default_scheduler_investigator_runtime_secs(),
            persistent_max_stall_secs: None,
            consumer_wedge_grace_secs: default_scheduler_wedge_grace_secs(),
            wedge_close_limit: default_scheduler_wedge_close_limit(),
            consumer_batch_keep: default_scheduler_consumer_batch_keep(),
        }
    }
}

/// Extra Owner designations, keyed by stable session UID, never a mutable name.
/// These rules can only keep sessions open. They grant no control authority.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct OwnerClose {
    /// Protect these sessions and their immediate workers (e.g. X5 seats).
    pub roots: std::collections::BTreeSet<String>,
    /// Owner-designated or revived sessions at any depth.
    pub sessions: std::collections::BTreeSet<String>,
}

/// Parsed `daemon.toml`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DaemonConfig {
    /// S6 occupancy admission gate. Keep off until all consumers are ready;
    /// observation/fencing remain active regardless of this spawn gate.
    #[serde(default)]
    pub occupancy_admission: OccupancyAdmission,
    /// Experimental fresh-launch engine; host opt-in only.
    #[serde(default)]
    pub antigravity: crate::antigravity::Config,
    /// Session authorization rule; task_tree is the rollback setting.
    #[serde(default)]
    pub session_scope: SessionScope,
    #[serde(default)]
    pub owner_close: OwnerClose,
    /// Task-object auth: task_tree rollback, observational shadow, or item.
    #[serde(default)]
    pub task_object_scope: TaskObjectScope,
    /// Automatically resume a Claude session once after a proven subscription
    /// limit clears. Set false and reload config to disable new attempts.
    #[serde(default = "default_claude_limit_recovery")]
    pub claude_limit_recovery: bool,
    /// Bounded native Codex /fork recovery; applies on the next ticker pass.
    #[serde(default)]
    pub codex_recovery: crate::codex_recovery::Config,
    /// Press Escape (never an option) on Claude's usage-limit menu after a
    /// grace, so sessions do not park on it. Independent of
    /// `claude_limit_recovery`, which alone decides whether a session is
    /// resumed. Set false and reload config to stop new Escapes.
    #[serde(default = "default_claude_limit_menu_clear")]
    pub claude_limit_menu_clear: bool,
    /// Reloadable allocator maintenance. Interval zero disables periodic runs.
    #[serde(default)]
    pub memory: MemoryConfig,
    /// Opt-in S4 display evidence on supported daemon writes. Hot reloadable;
    /// disabling does not cancel writes that already captured evidence.
    #[serde(default)]
    pub s4_min_write: bool,
    /// Accounted search-cache bytes, including an in-progress build. Zero
    /// disables search. Applied on the next messaging RPC after config reload.
    #[serde(default = "default_chat_search_budget_bytes")]
    pub chat_search_budget_bytes: usize,
    /// Host-local chat latency window and alarm thresholds.
    #[serde(default)]
    pub messaging_health: crate::messaging::health::Config,
    /// Journal deletion is a separate rollout: leave original records for
    /// automatic rollback until all rollback images understand folded stores.
    #[serde(default)]
    pub messaging: MessagingConfig,
    /// Project Claude presence into the legacy idle boolean. Disable and call
    /// daemon.reload_config to restore PTY-based idle while keeping agent_state.
    #[serde(default = "default_presence_idle_enabled")]
    pub presence_idle_enabled: bool,
    /// Gate workflow transcript-idle transitions on engine state after rollout
    /// soak. Hot reloadable; off until deliberately enabled.
    #[serde(default)]
    pub workflow_state_gate: bool,
    /// Absolute path to `mcp_server/server.py`. The daemon
    /// injects this into every agent's `CM_MCP_SERVER` env so
    /// the agent's MCP runtime knows where to find the
    /// claude-manager server. Empty string means "let the
    /// agent fall back to the existing
    /// `crate::workflow::spawn::mcp_server_path()` resolver."
    #[serde(default)]
    pub mcp_server_path: String,
    /// Planning API base URL (typically
    /// `http://localhost:8000` on a local workstation,
    /// `http://10.150.0.x:8000` for a cm-manager-hosted
    /// daemon). Injected as `CM_API_URL` so MCP tools like
    /// `propose_task` reach the right server.
    #[serde(default)]
    pub api_url: String,
    /// Planning API bearer token. Injected as `CM_API_TOKEN`.
    /// **Sensitive**: world-readable daemon.toml + non-empty
    /// `api_token` = loud-fail at load.
    #[serde(default)]
    pub api_token: String,
    /// Where the daemon writes its log. Informational —
    /// the daemon's stderr already lands at the systemd
    /// journal in production. Future slices may consult this
    /// to add a file-tailer.
    #[serde(default)]
    pub log_path: String,
    /// Workflows directory the daemon's controller reads
    /// TOML files from. Defaults to today's value when empty.
    #[serde(default)]
    pub workflows_dir: String,
    /// `[auth]` section. Defaults to `mode = "ssh-trust"`
    /// when the section is omitted.
    #[serde(default)]
    pub auth: AuthConfig,
    /// `[tls]` section. `Some` enables the rustls TCP listener
    /// (slice 12h); `None` leaves it disabled — the daemon binds
    /// only its Unix socket. Omitting the section in `daemon.toml`
    /// is the local-workstation default.
    #[serde(default)]
    pub tls: Option<TlsConfig>,
    /// Directory where the daemon clones repos not already on disk
    /// (Phase 2 clone-on-demand). Empty → the `~/.cm/repos` default
    /// (see [`DaemonConfig::repos_dir_or_default`]). Only consulted when
    /// a clone is actually permitted (an allowlist match or
    /// `allow_clone`); with neither, no clone ever happens and this is
    /// unused.
    #[serde(default)]
    pub repos_dir: String,
    /// Open-cloning flag. `false` (default) → only allowlisted URLs may
    /// be cloned. Cloning an arbitrary URL runs code-fetch on the host,
    /// so open cloning is opt-in. `true` → any requested URL may be
    /// cloned on demand.
    #[serde(default)]
    pub allow_clone: bool,
    /// Clone allowlist. Each `[[repo]]` entry permits cloning one repo by
    /// `name` / `url` even when `allow_clone` is false.
    #[serde(default, rename = "repo")]
    pub repos: Vec<RepoAllowEntry>,
    /// `[scheduler]` section — Continuous Tasks Phase 3 tunables (the
    /// periodic-fire driver + per-fire memory cap). Additive +
    /// `#[serde(default)]` so a `daemon.toml` predating it still loads.
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    /// Operator push-alert command (see `crate::notify::notify_operator`).
    /// When set, daemon escalations (auth expiry, wedged consumer runs, stuck
    /// escalations, circuit-breaker pauses, persistent stalls) exec this with
    /// the alert message as the single argument and `CM_NOTIFY_TAG` in the
    /// env — on cm-manager, `/home/lucas/.cm/bin/cm-notify` (the Telegram
    /// script). Use an ABSOLUTE path: the systemd unit's PATH is minimal.
    /// `None`/empty (default) = alerts land on stderr (journal) only. Born
    /// from the 2026-08-03 auth-expiry incident, where every failure was
    /// logged and nothing was pushed.
    #[serde(default)]
    pub notify_command: Option<String>,
    /// Launch Codex sessions with `--no-alt-screen` (inline mode) so their
    /// history lands in the viewer's scrollback. Default on; set `false` and
    /// `daemon.reload_config` if inline rendering misbehaves. Takes effect on
    /// the next Codex spawn or A-R revive, never on a running session.
    #[serde(default = "default_codex_inline_scrollback")]
    pub codex_inline_scrollback: bool,
    /// `[models]` — the engine default models every spawn falls back to
    /// when neither the caller nor the task names one, plus the presets
    /// the TUI offers (`crate::models`). CM never relies on an engine's
    /// own default. Applies to the next spawn; `daemon.reload_config`
    /// picks up edits.
    #[serde(default)]
    pub models: crate::models::ModelConfig,
    /// `[transcript_rotation]` — move an oversized Claude conversation to a
    /// fresh transcript at a safe idle point (#24, `crate::rotation`).
    #[serde(default)]
    pub transcript_rotation: TranscriptRotationConfig,
}

/// Messaging journal maintenance. Deletion changes what older brains can
/// read and must remain disabled until the rollback fleet supports folds.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MessagingConfig {
    pub journal_fold_delete: bool,
    /// Maximum time between settled checkpoints, in seconds.
    pub journal_fold_interval_secs: u64,
    /// Capture earlier when the journal tail reaches this many positions.
    pub journal_fold_tail_records: u64,
}
impl Default for MessagingConfig {
    fn default() -> Self {
        Self { journal_fold_delete: false, journal_fold_interval_secs: 6 * 60 * 60, journal_fold_tail_records: 100_000 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OccupancyAdmission {
    #[default]
    Off,
    On,
}

/// GNU allocator maintenance; defaults are an explicit operator policy, not a
/// measured guarantee of reclaimed bytes or maximum pause time.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryConfig {
    pub trim_interval_secs: u32,
    pub trim_min_free_bytes: u64,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self { trim_interval_secs: 600, trim_min_free_bytes: 1 << 30 }
    }
}

/// `[transcript_rotation]` in `daemon.toml`. Claude Code replays and keeps
/// the whole transcript file in memory on every resume, and compaction never
/// shrinks it, so a long-lived session slows to a crawl (a 1.67 GB file left
/// one idling at ~50% CPU). Past either threshold the daemon forks the
/// session into a fresh transcript at the next safe boundary.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TranscriptRotationConfig {
    /// Default on.
    #[serde(default = "default_rotation_enabled")]
    pub enabled: bool,
    /// Transcript size that triggers a rotation. Default 800 MB (the first
    /// release; to be lowered once big rotations are timed in production).
    #[serde(default = "default_rotation_max_bytes")]
    pub max_bytes: u64,
    /// Compaction count that triggers a rotation (a long session can pass
    /// it while still small). 0 disables the count, the first release's
    /// default: only the size threshold rotates for now.
    #[serde(default = "default_rotation_max_compactions")]
    pub max_compactions: u64,
    /// The session must have been idle this long, with nothing in flight.
    /// Default 300 s.
    #[serde(default = "default_rotation_idle_secs")]
    pub idle_secs: u64,
    /// Owner must not have viewed or typed in the session for this long
    /// (the viewer reports a shown session every 5 minutes). Default 600 s.
    /// Keystrokes since the agent's last turn ended (a possible unsent
    /// draft) block it until a new turn starts, however long ago.
    #[serde(default = "default_rotation_owner_quiet_secs")]
    pub owner_quiet_secs: u64,
    /// How often the policy checks. Default 300 s.
    #[serde(default = "default_rotation_check_secs")]
    pub check_secs: u64,
    /// Maximum time to wait for a fork's composer. Default 600 seconds.
    #[serde(default = "default_rotation_loading_cap_secs")]
    pub loading_cap_secs: u64,
}

impl Default for TranscriptRotationConfig {
    fn default() -> Self {
        Self {
            enabled: default_rotation_enabled(),
            max_bytes: default_rotation_max_bytes(),
            max_compactions: default_rotation_max_compactions(),
            idle_secs: default_rotation_idle_secs(),
            owner_quiet_secs: default_rotation_owner_quiet_secs(),
            check_secs: default_rotation_check_secs(),
            loading_cap_secs: default_rotation_loading_cap_secs(),
        }
    }
}

fn default_rotation_enabled() -> bool { true }
fn default_rotation_max_bytes() -> u64 { 800 * 1000 * 1000 }
fn default_rotation_max_compactions() -> u64 { 0 }
fn default_rotation_idle_secs() -> u64 { 300 }
fn default_rotation_owner_quiet_secs() -> u64 { 600 }
fn default_rotation_check_secs() -> u64 { 300 }
fn default_rotation_loading_cap_secs() -> u64 { 600 }

fn default_presence_idle_enabled() -> bool { true }
fn default_chat_search_budget_bytes() -> usize { 512 * 1024 * 1024 }
fn default_codex_inline_scrollback() -> bool { true }

impl DaemonConfig {
    /// Effective clone directory: the configured `repos_dir`, or the
    /// `~/.cm/repos` default when unset. Daemon-cloned repos live here —
    /// separate from the operator's hand-managed `~/code/projects` (which
    /// `find_local_repo` checks first), alongside the daemon's other
    /// `~/.cm/` state (worktrees, mcp configs, workflow-runs).
    pub fn repos_dir_or_default(&self) -> PathBuf {
        if self.repos_dir.trim().is_empty() {
            crate::path::dot_cm_dir().join("repos")
        } else {
            PathBuf::from(&self.repos_dir)
        }
    }
}

/// Which rule authorizes session operations. Task-object authorization is separate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionScope {
    #[default]
    ManagerChain,
    TaskTree,
}

/// Independent of session control; shadow preserves the entire legacy result.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskObjectScope {
    TaskTree,
    #[default]
    Shadow,
    Item,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            occupancy_admission: OccupancyAdmission::Off,
            session_scope: SessionScope::default(),
            owner_close: OwnerClose::default(),
            task_object_scope: TaskObjectScope::default(),
            claude_limit_recovery: true,
            codex_recovery: Default::default(),
            claude_limit_menu_clear: default_claude_limit_menu_clear(),
            memory: MemoryConfig::default(),
            s4_min_write: false,
            chat_search_budget_bytes: default_chat_search_budget_bytes(),
            messaging_health: crate::messaging::health::Config::default(),
            messaging: MessagingConfig::default(),
            presence_idle_enabled: default_presence_idle_enabled(),
            workflow_state_gate: false,
            mcp_server_path: String::new(),
            api_url: String::new(),
            api_token: String::new(),
            log_path: String::new(),
            workflows_dir: String::new(),
            auth: AuthConfig::default(),
            tls: None,
            repos_dir: String::new(),
            allow_clone: false,
            repos: Vec::new(),
            scheduler: SchedulerConfig::default(),
            notify_command: None,
            codex_inline_scrollback: true,
            models: crate::models::ModelConfig::default(),
            antigravity: Default::default(),
            transcript_rotation: TranscriptRotationConfig::default(),
        }
    }
}

fn default_claude_limit_recovery() -> bool { true }
fn default_claude_limit_menu_clear() -> bool { true }

/// Errors surfaced by `DaemonConfig::load_or_default`.
#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Parse(toml::de::Error),
    /// 12f security gate: file exists, contains a non-empty
    /// `api_token`, and is world-readable (group or other
    /// has read perm). Loud failure to keep the bearer out
    /// of a multi-user system's casual reach.
    InsecurePermsWithSecret {
        path: PathBuf,
        mode: u32,
    },
    /// A value parsed but is unusable (e.g. a `[models]` entry that
    /// isn't a safe model string).
    Invalid(String),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "daemon.toml I/O error: {}", e),
            ConfigError::Parse(e) => write!(f, "daemon.toml parse error: {}", e),
            ConfigError::Invalid(e) => write!(f, "daemon.toml invalid value: {}", e),
            ConfigError::InsecurePermsWithSecret { path, mode } => write!(
                f,
                "daemon.toml at {} is world- or group-readable \
                 (mode = 0o{:o}) AND contains a non-empty `api_token`. \
                 Refusing to start to prevent bearer-token leak. \
                 Fix: `chmod 0600 {}`",
                path.display(),
                mode,
                path.display(),
            ),
        }
    }
}

impl std::error::Error for ConfigError {}

/// Load `daemon.toml` from `path`. Missing file → inline
/// defaults (the local-workstation case keeps working without
/// a config-file change). Present file + 0o600 + valid TOML →
/// parsed config. Present file + world/group-readable +
/// non-empty `api_token` → `InsecurePermsWithSecret` error.
pub fn load_or_default(path: &Path) -> Result<DaemonConfig, ConfigError> {
    let contents = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Missing file is a NORMAL case (workstation with
            // no daemon.toml). Inline defaults: empty
            // api_url/api_token (planning API disabled —
            // matches today's behavior on the local box),
            // empty mcp_server_path (agent's fallback
            // resolver runs).
            return Ok(DaemonConfig::default());
        }
        Err(e) => return Err(ConfigError::Io(e)),
    };

    let cfg: DaemonConfig =
        toml::from_str(&contents).map_err(ConfigError::Parse)?;
    cfg.models.validate().map_err(ConfigError::Invalid)?;

    // Security gate: world- or group-readable file + non-empty
    // api_token = bearer-leak risk. Refuse to load.
    if !cfg.api_token.is_empty() {
        validate_secret_perms(path)?;
    }

    Ok(cfg)
}

/// Permission check on `path`. Returns Err if the file is
/// readable by group OR other. Only called when there's a
/// secret to protect — a config with no `api_token` can be
/// world-readable safely (the rest of the fields are paths
/// and URLs, not credentials).
fn validate_secret_perms(path: &Path) -> Result<(), ConfigError> {
    use std::os::unix::fs::PermissionsExt;
    let meta =
        std::fs::metadata(path).map_err(ConfigError::Io)?;
    let mode = meta.permissions().mode() & 0o777;
    // 0o077 covers group + other read/write/execute. Any bit
    // set in those groups means non-owner can see the bearer.
    if mode & 0o077 != 0 {
        return Err(ConfigError::InsecurePermsWithSecret {
            path: path.to_path_buf(),
            mode,
        });
    }
    Ok(())
}

/// Default config path. Mirrors `path::dot_cm_dir()` for the
/// workstation case; production deployments (cm-manager VM)
/// typically symlink `/etc/cm-daemon/daemon.toml` here or set
/// `CM_DAEMON_CONFIG=<path>`.
pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("CM_DAEMON_CONFIG") {
        return PathBuf::from(p);
    }
    crate::path::dot_cm_dir().join("daemon.toml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// T_g3f_daemon_config_load (named acceptance): a valid
    /// daemon.toml with 0o600 perms parses correctly,
    /// round-trips every field, and resolves the auth mode.
    #[test]
    fn t_g3f_daemon_config_load() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        let content = r#"
mcp_server_path = "/opt/cm-daemon/mcp_server/server.py"
api_url = "http://localhost:8000"
api_token = "secret-token-abc"
log_path = "/var/log/cm-daemon.log"
workflows_dir = "/opt/cm-daemon/workflows/"

[auth]
mode = "ssh-trust"
"#;
        std::fs::write(&path, content).expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("chmod 600");

        let cfg = load_or_default(&path).expect("load");
        assert_eq!(
            cfg.mcp_server_path,
            "/opt/cm-daemon/mcp_server/server.py",
        );
        assert_eq!(cfg.api_url, "http://localhost:8000");
        assert_eq!(cfg.api_token, "secret-token-abc");
        assert_eq!(cfg.log_path, "/var/log/cm-daemon.log");
        assert_eq!(cfg.workflows_dir, "/opt/cm-daemon/workflows/");
        assert_eq!(cfg.auth.mode, AuthMode::SshTrust);
    }

    /// 12f: token-mode auth alternative is accepted.
    #[test]
    fn auth_token_mode_parses() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(
            &path,
            "mcp_server_path = \"\"\n[auth]\nmode = \"token\"\n",
        )
        .expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("chmod");
        let cfg = load_or_default(&path).expect("load");
        assert_eq!(cfg.auth.mode, AuthMode::Token);
    }

    /// 12f: missing daemon.toml → inline defaults (the
    /// local-workstation case). The daemon starts cleanly
    /// without any config file on disk.
    #[test]
    fn missing_file_returns_defaults() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = tmp.path().join("does-not-exist.toml");
        let cfg = load_or_default(&missing).expect("missing file is OK");
        assert!(!cfg.s4_min_write, "S4 evidence defaults off");
        assert_eq!(cfg.mcp_server_path, "");
        assert_eq!(cfg.api_url, "");
        assert_eq!(cfg.api_token, "");
        assert_eq!(cfg.auth.mode, AuthMode::SshTrust);
    }

    /// 12f: world-readable file + non-empty api_token =
    /// refuse-to-load. Bearer leak prevention.
    #[test]
    fn world_readable_with_secret_refuses_to_load() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(&path, "api_token = \"sekrit\"\n")
            .expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o644),
        )
        .expect("chmod 644");
        match load_or_default(&path) {
            Err(ConfigError::InsecurePermsWithSecret { mode, .. }) => {
                assert_eq!(mode & 0o077, 0o044, "mode preserves the offending bits");
            }
            other => panic!(
                "expected InsecurePermsWithSecret; got {:?}",
                other.map(|c| c.api_token),
            ),
        }
    }

    /// 12f: world-readable file is OK as long as api_token
    /// is empty. (mcp_server_path / api_url / workflows_dir
    /// aren't secrets.)
    #[test]
    fn world_readable_without_secret_is_fine() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(
            &path,
            "mcp_server_path = \"/opt/x.py\"\napi_url = \"http://x\"\n",
        )
        .expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o644),
        )
        .expect("chmod 644");
        let cfg = load_or_default(&path).expect("no secret, no problem");
        assert_eq!(cfg.api_url, "http://x");
    }

    /// 12f: group-readable file + non-empty api_token is also
    /// rejected (any non-owner read bit triggers the gate).
    #[test]
    fn group_readable_with_secret_refuses_to_load() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(&path, "api_token = \"sekrit\"\n")
            .expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o640),
        )
        .expect("chmod 640");
        match load_or_default(&path) {
            Err(ConfigError::InsecurePermsWithSecret { .. }) => {}
            other => panic!(
                "expected InsecurePermsWithSecret on group-readable + secret; \
                 got {:?}",
                other.map(|c| c.api_url),
            ),
        }
    }

    /// 12f: malformed TOML surfaces as `Parse` error rather
    /// than a silent default-fill.
    #[test]
    fn malformed_toml_surfaces_parse_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(&path, "this is not = valid = toml\n")
            .expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("chmod");
        match load_or_default(&path) {
            Err(ConfigError::Parse(_)) => {}
            other => panic!(
                "expected Parse error; got {:?}",
                other.map(|c| c.api_url),
            ),
        }
    }

    /// 12f: serde round-trip works (Serialize + Deserialize)
    /// — the doc-prescribed shape parses back to byte-equal
    /// values across the field set.
    #[test]
    fn journal_fold_deletion_requires_explicit_opt_in() {
        assert!(!DaemonConfig::default().messaging.journal_fold_delete);
        assert!(!toml::from_str::<DaemonConfig>("").unwrap().messaging.journal_fold_delete);
        let defaults = MessagingConfig::default();
        assert_eq!(defaults.journal_fold_interval_secs, 21_600);
        assert_eq!(defaults.journal_fold_tail_records, 100_000);
        let configured: MessagingConfig = toml::from_str("journal_fold_interval_secs = 3600\njournal_fold_tail_records = 5000").unwrap();
        assert_eq!((configured.journal_fold_interval_secs, configured.journal_fold_tail_records), (3600, 5000));
        assert!(toml::from_str::<DaemonConfig>("[messaging]\njournal_fold_delete = true")
            .unwrap().messaging.journal_fold_delete);
        assert!(toml::from_str::<DaemonConfig>("[messaging]\njournal_fold_delet = true").is_err());
    }

    #[test]
    fn task_object_scope_defaults_to_shadow_and_accepts_hot_modes() {
        assert_eq!(toml::from_str::<DaemonConfig>("").unwrap().task_object_scope, TaskObjectScope::Shadow);
        for (name, expected) in [("task_tree", TaskObjectScope::TaskTree), ("shadow", TaskObjectScope::Shadow), ("item", TaskObjectScope::Item)] {
            let cfg: DaemonConfig = toml::from_str(&format!("task_object_scope = \"{name}\"")).unwrap();
            assert_eq!(cfg.task_object_scope, expected);
        }
        assert!(toml::from_str::<DaemonConfig>("task_object_scope = \"union\"").is_err());
    }

    #[test]
    fn session_scope_defaults_to_manager_chain_and_accepts_rollback() {
        let default: DaemonConfig = toml::from_str("").unwrap();
        assert_eq!(default.session_scope, SessionScope::ManagerChain);
        let rollback: DaemonConfig = toml::from_str("session_scope = \"task_tree\"").unwrap();
        assert_eq!(rollback.session_scope, SessionScope::TaskTree);
        assert!(toml::from_str::<DaemonConfig>("session_scope = \"union\"").is_err());
    }

    #[test]
    fn serde_round_trip() {
        let original = DaemonConfig {
            occupancy_admission: OccupancyAdmission::Off,
            session_scope: SessionScope::TaskTree,
            owner_close: OwnerClose::default(),
            task_object_scope: Default::default(),
            claude_limit_recovery: true,
            codex_recovery: Default::default(),
            claude_limit_menu_clear: false,
            memory: MemoryConfig::default(),
            s4_min_write: true,
            transcript_rotation: Default::default(),
            chat_search_budget_bytes: 128 * 1024 * 1024,
            messaging_health: Default::default(),
            messaging: MessagingConfig { journal_fold_delete: true, ..Default::default() },
            presence_idle_enabled: false,
            workflow_state_gate: true,
            mcp_server_path: "/opt/x.py".into(),
            api_url: "http://h:8000".into(),
            api_token: "tok".into(),
            log_path: "/var/log/d.log".into(),
            workflows_dir: "/opt/wf/".into(),
            auth: AuthConfig {
                mode: AuthMode::Token,
            },
            tls: None,
            repos_dir: "/home/lucas/.cm/repos".into(),
            allow_clone: true,
            repos: vec![RepoAllowEntry {
                name: "claude-manager".into(),
                url: "https://github.com/u/claude-manager.git".into(),
            }],
            scheduler: SchedulerConfig::default(),
            notify_command: None,
            codex_inline_scrollback: true,
            models: Default::default(),
            antigravity: Default::default(),
        };
        let toml_text = toml::to_string(&original).expect("ser");
        let reparsed: DaemonConfig =
            toml::from_str(&toml_text).expect("de");
        assert!(reparsed.s4_min_write);
        assert_eq!(reparsed.mcp_server_path, original.mcp_server_path);
        assert_eq!(reparsed.presence_idle_enabled, original.presence_idle_enabled);
        assert_eq!(reparsed.claude_limit_menu_clear, original.claude_limit_menu_clear);
        assert_eq!(reparsed.workflow_state_gate, original.workflow_state_gate);
        assert_eq!(reparsed.api_url, original.api_url);
        assert_eq!(reparsed.api_token, original.api_token);
        assert_eq!(reparsed.log_path, original.log_path);
        assert_eq!(reparsed.workflows_dir, original.workflows_dir);
        assert_eq!(reparsed.auth.mode, original.auth.mode);
        assert!(reparsed.tls.is_none());
        assert_eq!(reparsed.repos_dir, original.repos_dir);
        assert_eq!(reparsed.allow_clone, original.allow_clone);
        assert_eq!(reparsed.repos.len(), 1);
        assert_eq!(reparsed.repos[0].name, "claude-manager");
        assert_eq!(reparsed.repos[0].url, "https://github.com/u/claude-manager.git");
    }

    /// Phase 2: the repos section (`repos_dir`, `allow_clone`, and
    /// `[[repo]]` allowlist entries) parses from daemon.toml.
    #[test]
    fn repos_section_parses() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(
            &path,
            r#"
mcp_server_path = ""
repos_dir = "/home/lucas/.cm/repos"
allow_clone = false

[[repo]]
name = "claude-manager"
url = "https://github.com/u/claude-manager.git"

[[repo]]
name = "other"
url = "git@github.com:u/other.git"
"#,
        )
        .expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("chmod");
        let cfg = load_or_default(&path).expect("load");
        assert_eq!(cfg.repos_dir, "/home/lucas/.cm/repos");
        assert!(!cfg.allow_clone);
        assert_eq!(cfg.repos.len(), 2);
        assert_eq!(cfg.repos[0].name, "claude-manager");
        assert_eq!(cfg.repos[1].url, "git@github.com:u/other.git");
    }

    /// Phase 2: no repos section → empty defaults (allow_clone=false,
    /// empty allowlist) so no clone ever happens — today's behavior.
    /// `repos_dir_or_default` falls back to `~/.cm/repos`.
    #[test]
    fn repos_section_absent_defaults_to_no_clone() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(&path, "mcp_server_path = \"\"\n").expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("chmod");
        let cfg = load_or_default(&path).expect("load");
        assert!(!cfg.allow_clone, "default-deny: no open cloning");
        assert!(cfg.repos.is_empty(), "no allowlist entries");
        assert_eq!(cfg.repos_dir, "", "repos_dir unset");
        assert!(
            cfg.repos_dir_or_default().ends_with(".cm/repos"),
            "default clone dir is ~/.cm/repos, got {:?}",
            cfg.repos_dir_or_default(),
        );
    }

    /// Phase 2: a non-empty `repos_dir` is honored verbatim by
    /// `repos_dir_or_default`.
    #[test]
    fn repos_dir_or_default_honors_configured_value() {
        let cfg = DaemonConfig {
            repos_dir: "/srv/clones".into(),
            ..DaemonConfig::default()
        };
        assert_eq!(cfg.repos_dir_or_default(), PathBuf::from("/srv/clones"));
    }

    /// Phase 3: no `[scheduler]` section → every field falls back to its
    /// serde default (enabled, 250_000 µs / poller-class tick, no worktree
    /// guard, 1 GiB cap) so a `daemon.toml` predating Continuous Tasks Phase 3
    /// still loads.
    #[test]
    fn scheduler_section_absent_defaults() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(&path, "mcp_server_path = \"\"\n").expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("chmod");
        let cfg = load_or_default(&path).expect("load");
        assert!(cfg.scheduler.enabled, "scheduler on by default");
        assert_eq!(cfg.scheduler.tick_interval, 250_000, "poller-class µs tick");
        assert!(cfg.scheduler.max_worktrees.is_none(), "unguarded by default");
        assert_eq!(cfg.scheduler.default_cap, 0, "uncapped by default (opt-in caps)");
        // Phase 3b watchdog tunables fall back to their serde defaults too.
        assert_eq!(cfg.scheduler.max_investigations, 2, "two investigators by default");
        assert_eq!(
            cfg.scheduler.default_investigator_runtime_secs, 600,
            "10-minute investigator budget default",
        );
    }

    /// Phase 3: `SchedulerConfig::default()` (used by the missing-file path and
    /// the `DaemonConfig` default) carries the same values as an absent section.
    #[test]
    fn scheduler_config_default_values() {
        let s = SchedulerConfig::default();
        assert!(s.enabled);
        assert_eq!(s.tick_interval, 250_000);
        assert_eq!(s.max_worktrees, None);
        assert_eq!(s.default_cap, 0);
        assert_eq!(s.max_investigations, 2);
        assert_eq!(s.default_investigator_runtime_secs, 600);
        assert_eq!(s.consumer_batch_keep, 50, "staged-batch retention");
    }

    /// `[scheduler] consumer_batch_keep` overrides the staged-batch retention;
    /// an absent key keeps the default, and `0` (pruning off) round-trips.
    #[test]
    fn scheduler_section_parses_consumer_batch_keep() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for (body, expected) in [
            ("[scheduler]\nconsumer_batch_keep = 5\n", 5u64),
            ("[scheduler]\nconsumer_batch_keep = 0\n", 0),
            ("[scheduler]\nmax_investigations = 3\n", 50),
        ] {
            let path = tmp.path().join("daemon.toml");
            std::fs::write(&path, format!("mcp_server_path = \"\"\n\n{}", body))
                .expect("write");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod");
            let cfg = load_or_default(&path).expect("load");
            assert_eq!(cfg.scheduler.consumer_batch_keep, expected, "body: {}", body);
        }
    }

    /// Phase 3: an explicit `[scheduler]` section overrides each field, and a
    /// partial section leaves the unspecified fields at their serde defaults.
    #[test]
    fn scheduler_section_parses_overrides() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(
            &path,
            r#"
mcp_server_path = ""

[scheduler]
enabled = false
tick_interval = 500000
max_worktrees = 32
"#,
        )
        .expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("chmod");
        let cfg = load_or_default(&path).expect("load");
        assert!(!cfg.scheduler.enabled);
        assert_eq!(cfg.scheduler.tick_interval, 500_000);
        assert_eq!(cfg.scheduler.max_worktrees, Some(32));
        // `default_cap` was omitted → its serde default still applies.
        assert_eq!(cfg.scheduler.default_cap, 0);
        // The Phase 3b keys were omitted → their serde defaults still apply.
        assert_eq!(cfg.scheduler.max_investigations, 2);
        assert_eq!(cfg.scheduler.default_investigator_runtime_secs, 600);
    }

    /// Phase 3b: an explicit `[scheduler]` section overrides the watchdog
    /// tunables (`max_investigations`, `default_investigator_runtime_secs`).
    #[test]
    fn scheduler_section_parses_watchdog_overrides() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(
            &path,
            r#"
mcp_server_path = ""

[scheduler]
max_investigations = 5
default_investigator_runtime_secs = 1200
"#,
        )
        .expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("chmod");
        let cfg = load_or_default(&path).expect("load");
        assert_eq!(cfg.scheduler.max_investigations, 5);
        assert_eq!(cfg.scheduler.default_investigator_runtime_secs, 1200);
        // Untouched keys keep their serde defaults.
        assert!(cfg.scheduler.enabled);
        assert_eq!(cfg.scheduler.default_cap, 0);
    }

    /// Memory-cap units + validation (wedge campaign F1): `default_cap`
    /// accepts an integer (bytes) or a unit string, and a non-zero value
    /// below 64 MiB refuses the config at load — the `default_cap = 3`
    /// "3-byte MemoryMax" trap that shipped live on cm-manager 2026-08-14.
    #[test]
    fn default_cap_parses_units_and_rejects_absurd_values() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let write = |body: &str| {
            let path = tmp.path().join("daemon.toml");
            std::fs::write(&path, body).expect("write");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .expect("chmod");
            path
        };

        // Unit string.
        let cfg = load_or_default(&write("[scheduler]\ndefault_cap = \"6G\"\n"))
            .expect("6G loads");
        assert_eq!(cfg.scheduler.default_cap, 6 * 1024 * 1024 * 1024);
        let cfg = load_or_default(&write("[scheduler]\ndefault_cap = \"512MiB\"\n"))
            .expect("512MiB loads");
        assert_eq!(cfg.scheduler.default_cap, 512 * 1024 * 1024);

        // Plain byte integers still parse (existing config key stays).
        let cfg = load_or_default(&write("[scheduler]\ndefault_cap = 6442450944\n"))
            .expect("byte integer loads");
        assert_eq!(cfg.scheduler.default_cap, 6442450944);

        // 0 = uncapped, always valid.
        let cfg =
            load_or_default(&write("[scheduler]\ndefault_cap = 0\n")).expect("0 loads");
        assert_eq!(cfg.scheduler.default_cap, 0);

        // The live cm-manager trap: `default_cap = 3` is a 3-BYTE cap. Reject.
        let err = load_or_default(&write("[scheduler]\ndefault_cap = 3\n"))
            .expect_err("3 bytes must refuse the config");
        let msg = err.to_string();
        assert!(msg.contains("3-BYTE"), "diagnostic names the trap: {}", msg);
        assert!(msg.contains("\"6G\""), "diagnostic names the fix: {}", msg);

        // Garbage unit string rejects.
        assert!(load_or_default(&write("[scheduler]\ndefault_cap = \"6 gallons\"\n"))
            .is_err());
    }

    #[test]
    fn parse_mem_size_units() {
        assert_eq!(parse_mem_size("0").unwrap(), 0);
        assert_eq!(parse_mem_size("123").unwrap(), 123);
        assert_eq!(parse_mem_size("1K").unwrap(), 1024);
        assert_eq!(parse_mem_size("2M").unwrap(), 2 * 1024 * 1024);
        assert_eq!(parse_mem_size("6g").unwrap(), 6 * 1024 * 1024 * 1024);
        assert_eq!(parse_mem_size("1T").unwrap(), 1024u64.pow(4));
        assert_eq!(parse_mem_size(" 512 MB ").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_mem_size("64MiB").unwrap(), MEM_CAP_MIN_BYTES);
        assert!(parse_mem_size("").is_err());
        assert!(parse_mem_size("G").is_err());
        assert!(parse_mem_size("5X").is_err());
        assert!(parse_mem_size("99999999999T").is_err(), "overflow rejects");
    }

    #[test]
    fn validate_mem_cap_bounds() {
        assert!(validate_mem_cap_bytes(0).is_ok(), "0 = uncapped");
        assert!(validate_mem_cap_bytes(MEM_CAP_MIN_BYTES).is_ok());
        assert!(validate_mem_cap_bytes(MEM_CAP_MAX_BYTES).is_ok());
        assert!(validate_mem_cap_bytes(3).is_err(), "the 3-byte trap");
        assert!(validate_mem_cap_bytes(MEM_CAP_MIN_BYTES - 1).is_err());
        assert!(validate_mem_cap_bytes(MEM_CAP_MAX_BYTES + 1).is_err());
    }

    /// 12h: `[tls]` section parses when present. All three fields
    /// (cert_path, key_path, listen_addr) are required — the
    /// loader doesn't auto-fill any defaults because there's no
    /// safe production default for a cert path.
    #[test]
    fn tls_section_parses_when_present() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(
            &path,
            r#"
mcp_server_path = ""
[auth]
mode = "token"

[tls]
cert_path = "/etc/cm-daemon/cert.pem"
key_path = "/etc/cm-daemon/key.pem"
listen_addr = "0.0.0.0:8443"
"#,
        )
        .expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("chmod");
        let cfg = load_or_default(&path).expect("load");
        let tls = cfg.tls.expect("tls section");
        assert_eq!(tls.cert_path, "/etc/cm-daemon/cert.pem");
        assert_eq!(tls.key_path, "/etc/cm-daemon/key.pem");
        assert_eq!(tls.listen_addr, "0.0.0.0:8443");
        // The token-mode auth pair is the natural companion of
        // a TLS listener (auth.hello frame validates the token).
        assert_eq!(cfg.auth.mode, AuthMode::Token);
    }

    /// 12h: omitting `[tls]` keeps the field `None` — the
    /// listener is opt-in.
    #[test]
    fn tls_section_defaults_to_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("daemon.toml");
        std::fs::write(&path, "mcp_server_path = \"\"\n")
            .expect("write");
        std::fs::set_permissions(
            &path,
            std::fs::Permissions::from_mode(0o600),
        )
        .expect("chmod");
        let cfg = load_or_default(&path).expect("load");
        assert!(cfg.tls.is_none());
    }
}
