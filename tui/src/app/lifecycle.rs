//! Session + workspace lifecycle: daemon spawn/attach plumbing, create/close/tombstone, task-bound launch (A-n "Reports to"), daemon state pushes.

use super::*;

/// 12e-r6 (interim fail-fast helper): every spawn site in the
/// TUI builds argv / env / cwd / mcp_config paths on the TUI's
/// LOCAL machine and either runs them locally OR sends them to
/// the daemon for execution. For `host_id == HostId::local()`
/// both are fine (daemon and TUI share the filesystem). For a
/// true remote host (cm-manager VM, Mac mini, etc.), the local
/// paths don't exist on the remote and the spawn either fails
/// opaquely (daemon-routed) or silently mistags the resulting
/// session (local-PTY routed, `ts.host_id` says remote but the
/// process is local).
///
/// Until Phase 3 ships daemon-side path resolution (slice 12g
/// cm-manager VM prep), the only honest behavior is to refuse
/// the operation. Every spawn site that can carry a non-local
/// host_id calls this helper at the TOP — before any work that
/// would need to be undone (worktree creation, file writes,
/// kill RPCs for prior sessions, etc.).
///
/// `op_name` shows up in the error message so operators can
/// tell A-n from A-s from MCP-spawn from workflow-respawn at
/// a glance.
pub(crate) fn guard_local_host_only(
    host_id: &cm_daemon::host_id::HostId,
    op_name: &str,
) -> std::io::Result<()> {
    if host_id == &cm_daemon::host_id::HostId::local() {
        return Ok(());
    }
    Err(std::io::Error::other(format!(
        "{} on non-local host `{}` is not yet supported — \
         daemon-side path resolution is deferred to Phase 3 \
         (see daemon/NOTES.md slice 12g). Retarget this \
         workspace to `local` before retrying, or wait for the \
         follow-up slice that adds remote-execution support.",
        op_name,
        host_id.as_str(),
    )))
}

/// The manifest entry a remote `session.revive` restores from: the
/// tombstone's full entry when it saved one, else one rebuilt from its
/// fields. Same uid, label, task and transcript; the exit is cleared.
pub(crate) fn remote_revive_entry(
    tomb: &SessionTombstone,
    host: &cm_daemon::host_id::HostId,
) -> cm_daemon::manifest::ManifestEntry {
    let mut entry = tomb.entry.clone().unwrap_or_else(|| cm_daemon::manifest::ManifestEntry {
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
        memory_cap_soft_bytes: None,
        memory_cap_hard_bytes: None,
        cgroup_prefix: None,
        uid: tomb.uid.clone(),
        managed_by_uid: tomb.managed_by_uid.clone(),
        generation: tomb.generation,
        label: tomb.label.clone(),
        session_type: tomb.session_type.clone(),
        transcript_id: tomb.last_transcript_id.clone(),
        hidden: false,
        idle_timeout_secs: super::model::DEFAULT_IDLE_TIMEOUT_SECS,
        burst_threshold: 0,
        workflow_run_id: None,
        workflow_role: None,
        continuous_task_id: None,
        task_id: tomb.task_id.clone(),
        notify_on_idle: false,
        color: None,
        global_perms: false,
        seeded_from_snapshot: None,
        last_exit: None,
        host_id: host.clone(),
    });
    entry.uid = tomb.uid.clone();
    if entry.transcript_id.is_none() {
        entry.transcript_id = tomb.last_transcript_id.clone();
    }
    entry.last_exit = None;
    entry.reported_done_at = None;
    entry.report_reason = None;
    entry.host_id = host.clone();
    entry
}

/// migrate-tui-local Issue 1: attach to a daemon session whose
/// UID the daemon already knows. This is the manifest-restore
/// path on TUI startup: the daemon + its PTY children survive
/// across TUI restarts, so the restore must `session.attach` /
/// `attach.open` against the existing entry rather than
/// `start_session` (which would return Conflict on the duplicate
/// UID and drop the session from `ws.sessions`).
///
/// Returns:
///   - `Ok(Session)` — attach succeeded; caller wraps in a
///     TerminalSession that references the same daemon child.
///   - `Err(e)` — attach failed (e.g. the session exited between
///     the `list_sessions` probe and this call). Caller may
///     either surface to the user or fall back to spawning.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_attach_via_daemon_with_deps(
    host_pool: &crate::host_pool::HostPool,
    session_uid: &str,
    workspace_id: &str,
    worktree_path: &Path,
    session_type: &str,
    label: &str,
    cols: u16,
    rows: u16,
    task_id: Option<&str>,
    workflow_run_id: Option<&str>,
    workflow_role: Option<&str>,
    host_id: &cm_daemon::host_id::HostId,
    transcript_path: Option<&str>,
) -> anyhow::Result<Session> {
    attach_via_daemon(
        host_pool, session_uid, workspace_id, worktree_path, session_type, label, cols, rows,
        task_id, workflow_run_id, workflow_role, host_id, transcript_path, Default::default(),
    )
}

/// [`try_attach_via_daemon_with_deps`]; `how` can ask for a screen-first
/// attach (see `Session::history_deferred`) or resume a pane's terminal.
#[allow(clippy::too_many_arguments)]
pub(crate) fn attach_via_daemon(
    host_pool: &crate::host_pool::HostPool,
    session_uid: &str,
    workspace_id: &str,
    worktree_path: &Path,
    session_type: &str,
    label: &str,
    cols: u16,
    rows: u16,
    task_id: Option<&str>,
    workflow_run_id: Option<&str>,
    workflow_role: Option<&str>,
    host_id: &cm_daemon::host_id::HostId,
    transcript_path: Option<&str>,
    how: crate::client_session::AttachHow,
) -> anyhow::Result<Session> {
    let internal_session_type = normalize_session_type_to_internal(session_type);
    let wire_session_type = match internal_session_type {
        "claude" => "claude-code",
        other => other,
    };
    let daemon_socket = host_pool
        .for_host(host_id)
        .map_err(|e| anyhow::anyhow!(
            "host_pool.for_host({}) unavailable: {}",
            host_id.as_str(),
            e,
        ))?
        .socket_path()
        .ok_or_else(|| anyhow::anyhow!(
            "host_pool.for_host({}) has no live socket path",
            host_id.as_str(),
        ))?;
    // The attach path doesn't need argv / env / memory cap
    // fields — the daemon's existing session owns those. We
    // still populate the ClientSessionConfig shape so the
    // attach call has a uniform builder.
    let argv: Vec<String> = Vec::new();
    let env: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    // Per-host token: the daemon behind `host_id` validates against
    // ITS `CM_OPERATOR_TOKEN` (a remote one is unrelated to ours).
    let operator_token_id = host_pool.operator_token_for(host_id);
    let cs_config = crate::client_session::ClientSessionConfig {
        managed_by_uid: None,
        model: None,
        model_source: None,
        starting_model: None,
        capacity_downgrade_owner_locked: false,
        effort: None,
        effort_source: None,
        daemon_socket: &daemon_socket,
        operator_token_id: &operator_token_id,
        uid: session_uid,
        auto_place_owner: false,
        workspace_id,
        label,
        session_type: wire_session_type,
        argv: &argv,
        working_dir: worktree_path,
        env,
        cols,
        rows,
        memory_cap_bytes: None,
        memory_cap_hard_bytes: None,
        cgroup_prefix: None,
        cgroup_path: None,
        worktree_path: Some(worktree_path),
        task_id,
        transcript_path,
        workflow_run_id,
        workflow_role,
        // Attach-only: the live daemon session already holds its
        // grant; nothing is spawned here so the field is inert.
        global_perms: false,
    };
    let session =
        crate::session::Session::new_attached_existing_with_context(cs_config, true, how)?;
    // Legacy daemons may ignore attach dimensions; keep the asynchronous kick.
    session.resize(cols, rows);

    Ok(session)
}

/// migrate-tui-local Issue 3: compute the on-disk transcript
/// path for a session_type + transcript_id pair WITHOUT a live
/// `TerminalSession`. Resume/restore call sites use this to
/// thread the path into `try_spawn_via_daemon_with_deps` so the
/// daemon's `resolve_authorized_session` resolves immediately
/// instead of returning `pending` until the post-spawn detector
/// pushes the path.
///
/// Returns `Some` only for Claude (the file is deterministic in
/// the worktree + transcript_id). Codex's path is discovered by
/// scanning `~/.codex/sessions/`, but on resume the new rollout
/// id is fresh post-spawn — pre-spawn the path is unknown, so
/// the post-spawn detector + `push_transcript_path_to_daemon_if_attached`
/// continues to handle codex resumes.
pub(crate) fn pre_spawn_transcript_path(
    session_type: &str,
    worktree_path: &Path,
    transcript_id: &str,
) -> Option<String> {
    let internal = normalize_session_type_to_internal(session_type);
    match internal {
        "claude" => crate::agent::claude_transcript_path(worktree_path, transcript_id)
            .map(|p| p.to_string_lossy().to_string()),
        _ => None,
    }
}

/// Build the `gcloud` argv that opens a live, READ-ONLY attach to a
/// cloud backtest worker's tmux. The backtest pipeline runs inside a
/// ROOT-owned tmux session named `backtest` (see
/// `worker/backtest_startup.sh`), so the remote command uses `sudo` to
/// reach root's tmux server and `tmux attach -r` (read-only) so the
/// watcher's input is not forwarded into the live run's pane. (This is
/// a run-safety convenience, not a security boundary — the attach is
/// root-over-ssh on a VM the operator already controls with their own
/// gcloud creds.)
///
/// `ssh -t` forces PTY allocation (tmux won't render otherwise) and the
/// `TERM=xterm-256color` prefix gives tmux a sane terminal type.
///
/// `use_iap` routes through `--tunnel-through-iap` — needed when the
/// client can't reach the VM's port 22 directly. When the target
/// project's firewall already exposes tcp:22 (the PMS
/// `default-allow-ssh 0.0.0.0/0` rule does), a direct SSH is ~3-5s
/// faster and needs no rule change, so `false` is the default.
///
/// `vm` / `project` / `zone` are passed as discrete argv elements (this
/// is spawned via `portable-pty`'s exec, NOT a shell), so no shell
/// metacharacter escaping is required or possible — and the remote
/// command string is a fixed literal with no interpolation, so a
/// hostile VM name cannot inject into it.
pub(crate) fn backtest_watch_ssh_args(
    vm: &str,
    project: &str,
    zone: &str,
    use_iap: bool,
) -> Vec<String> {
    let mut args = vec![
        "compute".to_string(),
        "ssh".to_string(),
        vm.to_string(),
        format!("--project={}", project),
        format!("--zone={}", zone),
    ];
    if use_iap {
        args.push("--tunnel-through-iap".to_string());
    }
    // `--` ends gcloud's own flags; everything after is passed to ssh.
    // `-t` forces a TTY; the final element is the remote command.
    args.push("--".to_string());
    args.push("-t".to_string());
    args.push(BACKTEST_WATCH_REMOTE_CMD.to_string());
    args
}

/// The remote command run over ssh to open a read-only view of the
/// backtest tmux.
///
/// It waits (bounded, ~120s) for the `backtest` session to appear before
/// attaching, because `worker_vm`/`ttyd_url` are stamped at VM-CREATE
/// time — before the in-VM startup script has created the tmux — so an
/// operator who hits `A-w` the instant the task shows a VM would
/// otherwise race the session into existence and get an immediate "no
/// sessions" exit. When it appears, `exec tmux attach -r` replaces the
/// wrapper (`-r` = read-only, the core safety guarantee); if it never
/// does, it prints a clear message and exits non-zero so the session
/// closes cleanly rather than hanging.
///
/// `sudo` is required because the pipeline tmux is ROOT-owned. On GCE
/// the ssh login user has passwordless sudo (google-sudoers), verified
/// against a live worker.
pub(crate) const BACKTEST_WATCH_REMOTE_CMD: &str = "TERM=xterm-256color sudo sh -c 'i=0; while [ $i -lt 60 ]; do tmux has-session -t backtest 2>/dev/null && exec tmux attach -r -t backtest; i=$((i+1)); sleep 2; done; echo \"cm-watch: backtest tmux not present after 120s\"; exit 1'";

/// Pure parse of the `CM_BACKTEST_SSH_IAP` toggle value: `None`
/// (unset) or an unrecognized value = direct SSH; a recognized truthy
/// token = tunnel through IAP. Kept separate from the env read so it can
/// be unit-tested without mutating the process-global environment (which
/// would race the other unit tests in this binary's parallel threads).
pub(crate) fn iap_flag_enabled(val: Option<&str>) -> bool {
    matches!(val.map(str::trim), Some("1" | "true" | "yes" | "on"))
}

/// Resolve whether the watch attach should tunnel through IAP. Direct
/// SSH is the default (port 22 already open on the backtest project);
/// the operator can force IAP — needed if their network blocks outbound
/// :22 — with `CM_BACKTEST_SSH_IAP=1`.
pub(crate) fn backtest_watch_use_iap() -> bool {
    iap_flag_enabled(std::env::var("CM_BACKTEST_SSH_IAP").ok().as_deref())
}

/// migrate-tui-local: free-function form of `App::try_spawn_via_daemon`
/// so spawn sites that don't have `&App` (workflow respawn path,
/// controller fresh-context respawn) can share the same daemon-
/// routing body. `App::try_spawn_via_daemon` is now a thin
/// wrapper around this; both forms produce identical wire
/// behavior.
///
/// Returns:
///   - `Some(Ok(Session))` — daemon spawn succeeded.
///   - `Some(Err(e))` — daemon spawn failed; caller surfaces.
///   - `None` — the session_type isn't daemon-eligible
///     (post-migrate this should not happen for the three
///     supported types `claude` / `codex` / `bash`; callers
///     surface `None` as an internal-invariant error).
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_spawn_via_daemon_with_deps(
    host_pool: &crate::host_pool::HostPool,
    config: &crate::config::Config,
    memory_cap_status: &crate::memory_cap::MemoryCapAvailability,
    session_uid: &str,
    workspace_id: &str,
    worktree_path: &Path,
    session_type: &str,
    label: &str,
    resume_session_id: Option<&str>,
    cols: u16,
    rows: u16,
    task_id: Option<&str>,
    workflow_run_id: Option<&str>,
    workflow_role: Option<&str>,
    host_id: &cm_daemon::host_id::HostId,
    // migrate-tui-local Issue 3: pre-known transcript path for
    // resume/restore flows. Fresh spawns pass `None` (post-spawn
    // detector + `push_transcript_path_to_daemon_if_attached`
    // handles them). Resume/restore callers thread the path so
    // the daemon's `resolve_authorized_session` flips ready
    // immediately and MCP `read_session_output` can serve.
    transcript_path: Option<&str>,
    auto_place_owner: bool,
    // Global-permissions grant applied at spawn — see
    // `ClientSessionConfig::global_perms` for the contract and the
    // respawn-at-same-uid incident it closes.
    global_perms: bool,
    // The caller's model choice (explicit form field, the row's recorded
    // model, or the task default). `None` takes the configured engine
    // default: CM never leaves the model to the engine.
    model: Option<&str>,
    // Where `model` came from (`ModelSource::as_str`), recorded with it.
    model_source: Option<&str>,
    // The reasoning effort and its source, like `model`. `None` takes the
    // configured default.
    effort: Option<&str>,
    effort_source: Option<&str>,
    managed_by_uid: Option<&str>,
    lineage: Option<&cm_daemon::manifest::ManifestEntry>,
) -> Option<anyhow::Result<Session>> {
    // 10f: daemon-eligibility is now driven solely by
    // session_type. Pre-flip a `CM_USE_DAEMON_SOCKET` opt-in
    // gate sat here; with the daemon always-on it served no
    // purpose. Map TUI session_type to engine + program
    // builder. gcloud and other ad-hoc shells aren't daemon-
    // eligible — fall through to local.
    //
    // 12e-r5 F2: normalize the wire vocabulary to the
    // internal form ONCE at the top so every downstream
    // consumer (argv match, wire_session_type mapping,
    // memory_cap_for lookup) sees the same value.
    let internal_session_type = normalize_session_type_to_internal(session_type);
    // migrate-tui-local Issue 2: build the WorkflowMeta tuple
    // ONCE here so `build_args` writes `CM_WORKFLOW_RUN_ID` +
    // `CM_ROLE` into the MCP server's env block. Pre-fix the
    // workflow tuple was constructed by the local spawn path
    // (spawn_agent_session) but dropped on the daemon-routed
    // shared helper — daemon stored workflow context on the
    // session record but the spawned MCP server child saw no
    // CM_WORKFLOW_RUN_ID env, so `workflow_transition` /
    // `workflow_done` from inside the role failed.
    let workflow_meta = match (workflow_run_id, workflow_role) {
        (Some(run_id), Some(role)) => {
            Some(crate::mcp_config::WorkflowMeta { run_id, role })
        }
        _ => None,
    };
    let resolved_model = spawn_model(internal_session_type, model);
    let resolved_effort = spawn_effort(internal_session_type, effort);
    let argv_result = match internal_session_type {
        "claude" => crate::mcp_config::build_args(
            crate::mcp_config::SpawnTarget::Daemon,
            &crate::workflow::toml_schema::Engine::ClaudeCode,
            session_uid,
            workflow_meta.clone(),
            resume_session_id,
            resolved_model.as_deref().unwrap_or_default(),
            resolved_effort.as_deref().unwrap_or_default(),
        ),
        "codex" => crate::mcp_config::build_args(
            crate::mcp_config::SpawnTarget::Daemon,
            &crate::workflow::toml_schema::Engine::Codex,
            session_uid,
            workflow_meta.clone(),
            resume_session_id,
            resolved_model.as_deref().unwrap_or_default(),
            resolved_effort.as_deref().unwrap_or_default(),
        ),
        "bash" => Ok(("/bin/bash".to_string(), Vec::new())),
        _ => return None,
    };
    let (program, args) = match argv_result {
        Ok(v) => v,
        Err(e) => {
            return Some(Err(anyhow::anyhow!(
                "build_args(SpawnTarget::Daemon) for {} failed: {}",
                session_type,
                e
            )));
        }
    };

    // Memory cap wrap (slice 10c-e-3b parity). Same resolution
    // the local `spawn_agent_session` path uses — preflight
    // status × per-engine config bytes. When the cap is
    // None, `wrap_with_systemd_run` is a passthrough.
    let memory_cap = match (
        memory_cap_status,
        // 12e-r5 F2: look caps up by the INTERNAL
        // vocabulary (`"claude"` not `"claude-code"`).
        config.memory_cap_for(internal_session_type),
    ) {
        (
            crate::memory_cap::MemoryCapAvailability::Available { cgroup_prefix },
            Some((soft_bytes, hard_bytes)),
        ) => Some(crate::memory_cap::MemoryCap {
            soft_bytes,
            hard_bytes,
            session_uid: session_uid.to_string(),
            cgroup_prefix: cgroup_prefix.clone(),
        }),
        _ => None,
    };
    let (final_program, final_args, cgroup_path) =
        crate::session::wrap_with_systemd_run(&program, &args, &memory_cap);

    // Compose final argv as Vec<String> for the wire.
    let mut argv = Vec::with_capacity(final_args.len() + 1);
    argv.push(final_program);
    argv.extend(final_args);

    // Daemon-spawned child's process env. Mirrors what the
    // local `spawn_agent_session` injects (CM_TUI_SESSION_ID
    // is the only one — the MCP routing pin lives in the MCP
    // config file via `build_args` above, not in the parent
    // process env).
    let mut env: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    env.insert("CM_TUI_SESSION_ID".into(), session_uid.to_string());

    // 12e-r2 F1: route through `host_pool.for_host(host_id)`,
    // NOT `default_handle`. Pre-r2 this dialed the default
    // daemon while the resulting `TerminalSession.host_id`
    // was tagged `active_host` — subsequent per-session
    // RPCs (via `host_pool.for_host(&ts.host_id)`) would
    // hit a daemon that had no record of the UID.
    let daemon_socket = match host_pool.for_host(host_id) {
        Ok(h) => h.socket_path().expect(
            "socket_path returns Some after ensure_alive succeeded",
        ),
        Err(e) => {
            return Some(Err(anyhow::anyhow!(
                "host_pool.for_host({}) unavailable: {}",
                host_id.as_str(),
                e,
            )));
        }
    };
    // Memory-cap wire fields. When `memory_cap` is Some, the
    // soft byte count signals the daemon to populate
    // `SpawnParams.kills_dir`.
    let memory_cap_bytes = memory_cap.as_ref().map(|c| c.soft_bytes);
    // Map TUI's session_type to the canonical wire vocabulary
    // the daemon dispatches on ("claude-code" / "codex" /
    // "bash"). The branches above gate to these three values.
    let wire_session_type = match internal_session_type {
        "claude" => "claude-code",
        "codex" => "codex",
        "bash" => "bash",
        other => other,
    };
    let operator_token_id = host_pool.operator_token_for(host_id);
    let cs_config = crate::client_session::ClientSessionConfig {
        managed_by_uid,
        daemon_socket: &daemon_socket,
        operator_token_id: &operator_token_id,
        uid: session_uid,
        auto_place_owner,
        workspace_id,
        label,
        session_type: wire_session_type,
        argv: &argv,
        working_dir: worktree_path,
        env,
        cols,
        rows,
        memory_cap_bytes,
        memory_cap_hard_bytes: memory_cap.as_ref().map(|c| c.hard_bytes),
        cgroup_prefix: memory_cap.as_ref().map(|c| c.cgroup_prefix.as_path()),
        cgroup_path: cgroup_path.as_deref(),
        worktree_path: Some(worktree_path),
        task_id,
        // migrate-tui-local Issue 3: thread the caller-supplied
        // transcript path so the daemon registers the session
        // with the path already known. Resume/restore callers
        // pass `Some(...)`; fresh spawns pass `None` and let the
        // post-spawn detector + `push_transcript_path_to_daemon_if_attached`
        // resolve it.
        transcript_path,
        workflow_run_id,
        workflow_role,
        global_perms,
        model: resolved_model.as_deref(),
        starting_model: lineage.and_then(|e|e.starting_model.as_deref().or(e.model.as_deref())).or(model).or(resolved_model.as_deref()),
        capacity_downgrade_owner_locked: lineage.is_some_and(|e|e.capacity_downgrade_owner_locked),
        model_source: match (model, resolved_model.is_some()) {
            (_, false) => None,
            (Some(_), true) => model_source,
            (None, true) => Some(cm_daemon::models::ModelSource::Engine.as_str()),
        },
        effort: resolved_effort.as_deref(),
        effort_source: match (effort, resolved_effort.is_some()) {
            (_, false) => None,
            (Some(_), true) => effort_source,
            (None, true) => Some(cm_daemon::models::ModelSource::Engine.as_str()),
        },
    };
    Some(crate::session::Session::new_attached(cs_config))
}

/// The effort a TUI spawn of `session_type` runs: the caller's choice,
/// else the configured default. `None` for bash.
pub(crate) fn spawn_effort(session_type: &str, chosen: Option<&str>) -> Option<String> {
    let engine = normalize_session_type_to_internal(session_type);
    if !cm_daemon::models::takes_model(engine) {
        return None;
    }
    match chosen.map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) => Some(e.to_ascii_lowercase()),
        None => cm_daemon::models::default_effort(engine),
    }
}

/// The model a TUI spawn of `session_type` runs: the caller's choice, else
/// the configured engine default (`[models]` in tui-settings.toml). `None`
/// for bash, which has no model.
pub(crate) fn spawn_model(session_type: &str, chosen: Option<&str>) -> Option<String> {
    let engine = normalize_session_type_to_internal(session_type);
    if !cm_daemon::models::takes_model(engine) {
        return None;
    }
    match chosen.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) => Some(m.to_string()),
        None => cm_daemon::models::default_model(engine),
    }
}

/// One-time offer (Owner, 2026-11-05): workspaces whose agents went before
/// the last-agent close shipped still hold only bash panes. Asked once,
/// this long after start so sessions have attached; the marker file records
/// that it was asked, whatever the answer.
pub(crate) const BASH_SWEEP_DELAY: Duration = Duration::from_secs(20);

pub(crate) fn bash_sweep_marker() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/tmp")).join(".cm/bash-only-sweep-asked")
}

/// Who ended a workspace's last agent: Owner (A-w, asked first) or an
/// agent's kill (closed without asking).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LastAgentClose {
    Owner,
    AgentKill,
}

/// A bash-pane check for `App::check_and_close_workspace`: the daemon uids
/// asked about, and the busy ones as `(uid, command)` (Err: no answer).
pub(crate) struct LastAgentVerdict {
    pub(crate) ws_id: String,
    pub(crate) trigger: LastAgentClose,
    pub(crate) checked: Vec<SessionKey>,
    pub(crate) busy: Result<Vec<(SessionKey, String)>, String>,
}

impl App {
    /// The task's default model or effort for `session_type` (its own,
    /// else inherited from its nearest ancestor).
    pub(crate) fn task_default(
        &self,
        task_id: &str,
        session_type: &str,
        setting: cm_daemon::models::Setting,
    ) -> Option<String> {
        let engine = normalize_session_type_to_internal(session_type);
        self.planning.task_default(task_id, engine, setting).map(|(v, _)| v)
    }

    /// The A-e task form's model slots: the task's own defaults, and what
    /// each would inherit (its parent's, else the engine default).
    pub(super) fn task_models_edit(&self, task_id: &str) -> super::model_field::TaskModelsEdit {
        use cm_daemon::models::Setting;
        let own = self.planning.task_own(task_id, Setting::Model);
        let own_efforts = self.planning.task_own(task_id, Setting::Effort);
        let parent = self.planning.task_parent_id(task_id);
        let engines = super::model_field::TASK_MODEL_ENGINES;
        super::model_field::TaskModelsEdit::with_efforts(
            engines.map(|e| own.get(e).cloned()),
            engines.map(|e| parent.as_deref().and_then(|p| self.task_default(p, e, Setting::Model))),
            engines.map(|e| own_efforts.get(e).cloned()),
            engines.map(|e| parent.as_deref().and_then(|p| self.task_default(p, e, Setting::Effort))),
        )
    }

    /// The task's inherited default model or effort per engine.
    pub(crate) fn task_defaults(
        &self,
        task_id: &str,
        setting: cm_daemon::models::Setting,
    ) -> std::collections::BTreeMap<String, String> {
        ["claude", "codex"]
            .into_iter()
            .filter_map(|e| Some((e.to_string(), self.task_default(task_id, e, setting)?)))
            .collect()
    }

    /// A Model field (with its Effort) prefilled from the task's defaults.
    pub(crate) fn model_field_for_task(&self, session_type: &str, task_id: Option<&str>) -> super::model_field::ModelField {
        use cm_daemon::models::Setting;
        match task_id {
            None => super::model_field::ModelField::new(session_type),
            Some(task) => super::model_field::ModelField::for_task(
                session_type, self.task_defaults(task, Setting::Model),
                self.task_defaults(task, Setting::Effort), self.planning.task_chain_complete(task),
            ),
        }
    }

    /// Slice 10c-e-3: opt-in daemon spawn branch.
    ///
    /// When `CM_USE_DAEMON_SOCKET=1`, route the spawn through the
    /// daemon's RPC dance (`start_session` → `session.attach` →
    /// dial → `attach.open`) and return a `Session` whose
    /// `pty_writer` is `None` — `Session::write` falls back through
    /// the EventLoop's input channel, which encodes keystrokes as
    /// `StreamKind::Input` frames on the attach socket.
    ///
    /// Returns:
    ///   - `Some(Ok(Session))` — daemon spawn succeeded; caller
    ///     should use it directly (skip the local PTY path).
    ///   - `Some(Err(e))` — opt-in was on but the daemon spawn
    ///     failed. Caller surfaces the error — we DO NOT silently
    ///     fall back to the local path, because that would mask
    ///     daemon issues during the smoke test (the opt-in's
    ///     purpose is to exercise the daemon path end-to-end).
    ///   - `None` — opt-in is off OR the session_type isn't in the
    ///     daemon's allowlist (e.g. `gcloud` SSH paths). Caller
    ///     proceeds with the existing local spawn.
    ///
    /// ## Argv parity (slice 10c-e-3b)
    ///
    /// The daemon execs argv verbatim — no agent-specific
    /// reconstruction. We build `argv` and `env` here using the
    /// same `mcp_config::build_args(SpawnTarget::Daemon, ...)` that
    /// the local `Session::new` path uses (with `SpawnTarget::TuiLocal`)
    /// so the spawned child sees `--mcp-config` / Codex MCP
    /// overrides / `--resume` tokens identically to a local spawn.
    /// Memory cap wrapping (`wrap_with_systemd_run`) is applied
    /// here too so the daemon-spawned PTY runs under the same
    /// scope unit a local cap would produce.
    ///
    /// `session_type` is the TUI's own label (`"claude"` / `"codex"`
    /// / `"bash"`).
    pub fn try_spawn_via_daemon(
        &self,
        session_uid: &str,
        workspace_id: &str,
        worktree_path: &Path,
        session_type: &str,
        label: &str,
        resume_session_id: Option<&str>,
        cols: u16,
        rows: u16,
        // Sub-2a Finding #1: caller passes the task_id this
        // session is being spawned under, so the daemon's
        // DaemonSession.task_id is set at spawn time. None for
        // genuinely taskless flows (A-n create_local_session).
        task_id: Option<&str>,
        // 10d-2c-1 review round-5 (F1): workflow context at
        // spawn time, when the caller spawns a daemon-attached
        // session that's already a workflow participant. `None`
        // for the regular A-n / A-s paths; the workflow-launch
        // on existing daemon-attached sessions uses
        // `rpc_set_workflow_context` after the fact.
        workflow_run_id: Option<&str>,
        workflow_role: Option<&str>,
        // 12e-r2 F1: the host this session is being spawned
        // ON. The caller passes a snapshot of `App.active_host`
        // taken at the top of the user-action handler (NOT
        // re-read here, NOT re-read at the TerminalSession
        // construction site). The daemon socket is resolved
        // via `host_pool.for_host(host_id)`; the resulting
        // `ts.host_id` MUST also equal this value so every
        // subsequent per-session RPC (kill, set_transcript,
        // set_workflow_context, push_*) routes to the daemon
        // we actually spawned against.
        host_id: &cm_daemon::host_id::HostId,
        // migrate-tui-local Issue 3: caller-known transcript
        // path for resume/restore flows. Fresh A-n / A-s
        // spawns pass `None`.
        transcript_path: Option<&str>,
        auto_place_owner: bool,
        // Global-permissions grant applied AT SPAWN (see
        // `ClientSessionConfig::global_perms`). Restore / revive
        // pass the manifest entry's grant so a respawn-at-same-uid
        // keeps it; `spawn_managed_session` passes the (already
        // escalation-checked) agent request; fresh A-n / A-s
        // spawns pass `false`.
        global_perms: bool,
        // Explicit or recorded model; `None` = this task's default
        // (inherited through its parents), else the engine default.
        model: Option<&str>,
        // Explicit or recorded effort, resolved the same way.
        effort: Option<&str>,
        managed_by_uid: Option<&str>,
    ) -> Option<anyhow::Result<Session>> {
        use cm_daemon::models::Setting;
        let resume = resume_session_id.map(|id| (worktree_path, transcript_path, id));
        let (model, model_source) = self.pick_spawn_setting(Setting::Model, session_type, model, task_id, resume);
        let (effort, effort_source) = self.pick_spawn_setting(Setting::Effort, session_type, effort, task_id, resume);
        let model = model.as_deref();
        let effort = effort.as_deref();
        // migrate-tui-local: thin wrapper around the free
        // `try_spawn_via_daemon_with_deps` helper so workflow
        // respawn paths (which don't have `&App`) can share the
        // same daemon-routing body. App stays the canonical
        // entry point for sites that already hold &self.
        try_spawn_via_daemon_with_deps(
            &self.host_pool,
            &self.config,
            &self.memory_cap_status,
            session_uid,
            workspace_id,
            worktree_path,
            session_type,
            label,
            resume_session_id,
            cols,
            rows,
            task_id,
            workflow_run_id,
            workflow_role,
            host_id,
            transcript_path,
            auto_place_owner,
            global_perms,
            model,
            model_source,
            effort,
            effort_source,
            managed_by_uid,
            None,
        )
    }

    /// Resolve a TUI-composed spawn's model and where it came from: the
    /// caller's model (`explicit` for a new spawn, `recorded` for a
    /// resume) → when resuming, the model the conversation's transcript
    /// names (`transcript`) → the task default (inherited) → the engine
    /// default. A resume that falls back to a default is
    /// `default_on_resume`: the conversation may have run another model.
    /// The effort resolves the same way.
    pub(crate) fn pick_spawn_setting(
        &self,
        setting: cm_daemon::models::Setting,
        session_type: &str,
        given: Option<&str>,
        task_id: Option<&str>,
        resume: Option<(&Path, Option<&str>, &str)>,
    ) -> (Option<String>, Option<&'static str>) {
        use cm_daemon::models::ModelSource;
        let engine = normalize_session_type_to_internal(session_type);
        if !cm_daemon::models::takes_model(engine) {
            return (None, None);
        }
        if let Some(m) = given.map(str::trim).filter(|m| !m.is_empty()) {
            let src = if resume.is_some() { ModelSource::Recorded } else { ModelSource::Explicit };
            return (Some(m.to_string()), Some(src.as_str()));
        }
        if let Some((worktree, path, id)) = resume {
            let file = cm_daemon::models::session_transcript(engine, Some(worktree), path, Some(id));
            if let Some(m) = file.and_then(|f| setting.from_transcript(engine, &f)) {
                return (Some(m), Some(ModelSource::Transcript.as_str()));
            }
        }
        // The shared resolver replaces a task value the engine can't take
        // (a codex `max` effort) with the config default, reported as
        // `task_invalid_fallback`, instead of spawning with it.
        let task = task_id.and_then(|t| self.task_default(t, session_type, setting));
        let (m, src) = match setting.resolve(engine, None, task.as_deref().map(|v| (v, ModelSource::Task))) {
            Ok(Some((m, src))) => (Some(m), src),
            _ => (None, ModelSource::Engine),
        };
        let src = match src {
            ModelSource::Task | ModelSource::Engine if resume.is_some() => ModelSource::DefaultOnResume,
            src => src,
        };
        (m, Some(src.as_str()))
    }

    /// List all .jsonl file stems in the Claude project directory for a worktree.
    pub(crate) fn list_jsonl_files(worktree_path: &Path) -> Vec<String> {
        let home = match dirs::home_dir() {
            Some(h) => h,
            None => return Vec::new(),
        };
        let path_str = match worktree_path.to_str() {
            Some(s) => s,
            None => return Vec::new(),
        };
        let encoded = path_str.replace('/', "-").replace('.', "-");
        let session_dir = home.join(format!(".claude/projects/{}", encoded));
        if !session_dir.is_dir() {
            return Vec::new();
        }
        let mut files = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&session_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        files.push(stem.to_string());
                    }
                }
            }
        }
        files
    }

    /// Detect a new session_id by finding .jsonl files that weren't in the existing list.
    /// Returns the newest new file's stem.
    pub(crate) fn detect_session_id(worktree_path: &Path, existing_files: &[String]) -> Option<String> {
        let home = dirs::home_dir()?;
        let path_str = worktree_path.to_str()?;
        let encoded = path_str.replace('/', "-").replace('.', "-");
        let session_dir = home.join(format!(".claude/projects/{}", encoded));
        if !session_dir.is_dir() {
            return None;
        }
        let mut newest: Option<(std::time::SystemTime, String)> = None;
        for entry in std::fs::read_dir(&session_dir).ok()?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if !existing_files.contains(&stem.to_string()) {
                        if let Ok(meta) = entry.metadata() {
                            if let Ok(modified) = meta.modified() {
                                if newest.as_ref().map_or(true, |(t, _)| modified > *t) {
                                    newest = Some((modified, stem.to_string()));
                                }
                            }
                        }
                    }
                }
            }
        }
        newest.map(|(_, id)| id)
    }

    /// List codex session IDs (UUIDs) that were started in the given worktree.
    pub(crate) fn list_codex_sessions(worktree_path: &Path) -> Vec<String> {
        Self::list_codex_sessions_with_mtime(worktree_path)
            .into_iter()
            .map(|(_, id)| id)
            .collect()
    }

    fn list_codex_sessions_with_mtime(worktree_path: &Path) -> Vec<(SystemTime, String)> {
        let home = match dirs::home_dir() {
            Some(h) => h,
            None => return Vec::new(),
        };
        let sessions_dir = home.join(".codex/sessions");
        if !sessions_dir.is_dir() {
            return Vec::new();
        }
        let wt_str = match worktree_path.to_str() {
            Some(s) => s.to_string(),
            None => return Vec::new(),
        };
        let mut ids = Vec::new();
        Self::walk_codex_sessions(&sessions_dir, &wt_str, &mut ids);
        ids
    }

    fn walk_codex_sessions(dir: &Path, wt_str: &str, ids: &mut Vec<(SystemTime, String)>) {
        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                Self::walk_codex_sessions(&path, wt_str, ids);
            } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                // Read just the first line — the JSONL files grow into the
                // megabytes and there are hundreds of them.
                let Some(first) = workflow::transcript::read_first_line(&path) else { continue };
                let Ok(val) = serde_json::from_str::<serde_json::Value>(first.trim()) else { continue };
                if val.pointer("/payload/cwd").and_then(|v| v.as_str()) != Some(wt_str) {
                    continue;
                }
                if let Some(id) = val.pointer("/payload/id").and_then(|v| v.as_str()) {
                    let modified = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(UNIX_EPOCH);
                    ids.push((modified, id.to_string()));
                }
            }
        }
    }

    /// Detect a new codex session_id by comparing against known IDs. Uses the
    /// user's default codex home.
    pub(crate) fn detect_codex_session_id(worktree_path: &Path, existing_ids: &[String]) -> Option<String> {
        Self::list_codex_sessions_with_mtime(worktree_path)
            .into_iter()
            .filter(|(_, id)| !existing_ids.contains(id))
            .max_by_key(|(modified, _)| *modified)
            .map(|(_, id)| id)
    }

    /// Reopen a past workspace by id: flip `is_closed` back to false and
    /// PATCH any bound done tasks back to `running` so the workspace
    /// re-enters the active sidebar. Refuses when a local worktree is gone;
    /// remote paths are validated by their owning host at launch/cleanup,
    /// never against the viewer's filesystem or via blocking SSH here.
    /// Returns true on success — callers in modal mode use it to close
    /// the picker only when the reopen actually went through.
    pub(super) fn reopen_workspace_by_id(&mut self, ws_id: &str) -> bool {
        let Some(wi) = self.workspaces.iter().position(|w| w.id == ws_id) else {
            self.set_status_msg("Workspace no longer in manifest");
            return false;
        };
        let worktree_path = self.workspaces[wi].worktree_path.clone();
        match worktree_path.as_deref() {
            Some(_) if self.workspaces[wi].local_worktree_exists() != Some(false) => {}
            Some(p) => {
                self.set_status_msg(&format!(
                    "Worktree gone: {} — can't reopen",
                    p.display()
                ));
                return false;
            }
            None => {
                self.set_status_msg("Workspace has no worktree to reopen");
                return false;
            }
        }

        self.workspaces[wi].is_closed = false;
        // Owner's reopen claims the workspace: it is no longer an agent
        // wrapper to auto-close, and no sweep may hide it again this run.
        self.auto_close_workspaces.remove(ws_id);
        self.user_reopened.insert(ws_id.to_string());

        let bound_done: Vec<String> = self
            .tasks
            .iter()
            .filter(|t| t.workspace_id.as_deref() == Some(ws_id))
            .filter(|t| matches!(t.api_status, TaskStatus::Done))
            .filter_map(|t| t.task_id.clone())
            .collect();
        for tid in &bound_done {
            let mut fields = HashMap::new();
            fields.insert(
                "status".to_string(),
                serde_json::Value::String("running".to_string()),
            );
            self.backend.update_task(tid.clone(), fields);
        }
        for tid in &bound_done {
            if let Some(entry) = self
                .tasks
                .iter_mut()
                .find(|t| t.task_id.as_deref() == Some(tid.as_str()))
            {
                entry.api_status = TaskStatus::Running;
            }
            self.planning.mark_task_running_by_id(tid);
        }

        let respawned = self.resurrect_designer_sessions_for_workspace(wi);

        self.save_session_manifest();
        self.cursor = Cursor::Workspace(wi);
        self.clamp_cursor();

        // Designer sessions tagged by `metadata.resume.designer_session_uid`
        // were already auto-resurrected above. If any tombstones remain
        // (workflow participants, ad-hoc sessions, etc.), offer to restore
        // them via the confirm dialog. Task status / workspace_id are
        // already wired up by this point.
        let tombstone_count = self.workspaces[wi].tombstones.len();
        if tombstone_count > 0 {
            self.input_mode = InputMode::Confirm {
                prompt: format!(
                    "Restore {} closed session{} in this workspace?",
                    tombstone_count,
                    if tombstone_count == 1 { "" } else { "s" },
                ),
                action: ConfirmAction::RestoreTombstones {
                    ws_id: ws_id.to_string(),
                },
            };
        } else if respawned > 0 {
            self.set_status_msg(&format!(
                "Workspace reopened — resurrected {} designer session{}",
                respawned,
                if respawned == 1 { "" } else { "s" },
            ));
        } else {
            self.set_status_msg("Workspace reopened — A-s to add session");
        }
        true
    }

    /// Respawn one PTY per tombstone in the named workspace. Claude/Codex
    /// sessions are revived via `--resume <transcript_id>`; bash starts
    /// fresh in the worktree (no transcript to resume). Tombstones that
    /// successfully spawn are consumed from the workspace; failures stay
    /// in the list and surface in the status bar so the user can retry.
    pub(super) fn restore_tombstones_for_workspace(&mut self, ws_id: &str) {
        let Some(wi) = self.workspaces.iter().position(|w| w.id == ws_id) else {
            self.set_status_msg("Workspace no longer exists");
            return;
        };
        if self.workspaces[wi].tombstones.is_empty() {
            return;
        }
        let (cols, rows) = self.last_term_size;
        let worktree = self.workspaces[wi].worktree_path.clone();
        let workspace_id_owned = self.workspaces[wi].id.clone();
        // Restore INTO this workspace → use the workspace's host (not the
        // global active_host, which could mismatch the worktree's host).
        let active_host = self.workspaces[wi].host_id.clone();
        // A remote workspace's sessions live on their host: revive each
        // tombstone there (same uid, label, task and transcript), as
        // remote A-R does. The local spawn below sends local-only paths.
        if active_host != cm_daemon::host_id::HostId::local() {
            self.start_remote_restore(wi);
            self.cursor = Cursor::Workspace(wi);
            self.clamp_cursor();
            return;
        }
        // A local workspace may also contain tombstones originating on other
        // hosts. Restore those through their own daemon, not the local spawn.
        let has_remote_tombstones = self.workspaces[wi].tombstones.iter().any(|t|
            t.entry.as_ref().is_some_and(|e| e.host_id != active_host));
        if has_remote_tombstones { self.start_remote_restore(wi); }
        // Below this point the spawn sends local-only paths (worktree +
        // per-session MCP config); the guard keeps that invariant explicit.
        if let Err(e) = guard_local_host_only(
            &active_host,
            "A-O restore-tombstones-for-workspace",
        ) {
            self.set_status_msg(&format!("{}", e));
            return;
        }

        // Move tombstones out so the spawn loop can call &mut self helpers
        // without aliasing through `self.workspaces[wi]`.
        let all_tombstones = std::mem::take(&mut self.workspaces[wi].tombstones);
        let (tombstones, remote): (Vec<SessionTombstone>, Vec<SessionTombstone>) = all_tombstones
            .into_iter().partition(|t| t.entry.as_ref().is_none_or(|e| e.host_id == active_host));
        self.workspaces[wi].tombstones = remote;
        let total = tombstones.len();
        if total == 0 && has_remote_tombstones {
            self.cursor = Cursor::Workspace(wi);
            self.clamp_cursor();
            return;
        }
        let mut restored = 0;
        let mut failed: Vec<SessionTombstone> = Vec::new();

        for tomb in tombstones {
            let session_uid = new_session_uid();
            // #24: a moved Claude conversation restores the newest session
            // in its `continued-in` chain, and the row binds to it.
            let followed_resume: Option<String> = (tomb.session_type == "claude")
                .then(|| Some((worktree.as_deref()?, tomb.last_transcript_id.as_deref()?)))
                .flatten()
                .and_then(|(wt, id)| super::persist::follow_claude_id(wt, id));
            let result = match tomb.session_type.as_str() {
                "claude" | "codex" | "bash" => {
                    // migrate-tui-local: route restored claude/codex/bash
                    // tombstones through the daemon. The `--resume
                    // <transcript_id>` arg is threaded as
                    // resume_session_id so daemon's start_session
                    // registers the session with the resumed
                    // transcript bound from spawn time — no rebind
                    // dance, no /resume-inside-PTY workaround.
                    //
                    // migrate-tui-local Issue H: bash joins the
                    // daemon-routed arm. A-s spawns bash daemon-
                    // owned; pre-fix the tombstone restore fell
                    // back to `Session::new("/bin/bash", ...)`
                    // and produced a local TUI-owned session,
                    // breaking the "every local session is
                    // daemon-owned" invariant and potentially
                    // colliding with a still-live daemon bash
                    // session under the same UID. Bash carries
                    // no transcript, so `resume` and
                    // `pre_spawn_transcript` resolve to None
                    // naturally.
                    let session_type = tomb.session_type.as_str();
                    let Some(wt_path) = worktree.as_deref() else {
                        self.set_status_msg(
                            "Restore failed: workspace has no worktree",
                        );
                        failed.push(tomb);
                        continue;
                    };
                    let resume = followed_resume.as_deref().or(tomb.last_transcript_id.as_deref());
                    // migrate-tui-local Issue 3: claude tombstone
                    // restores have a deterministic transcript
                    // path (worktree + transcript_id); hand it
                    // to the daemon up front so MCP reads serve
                    // immediately. Codex resumes get None
                    // (post-spawn detector handles rebind).
                    let pre_spawn_transcript = resume.and_then(|sid| {
                        pre_spawn_transcript_path(session_type, wt_path, sid)
                    });
                    // migrate-tui-local Issue K: the label arg
                    // is what the daemon stores on
                    // `DaemonSession.title` and what MCP
                    // `list_sessions` surfaces. Pre-fix this
                    // passed `session_type` (e.g. "claude" /
                    // "codex" / "bash"), clobbering the user-
                    // visible label the tombstone carried (e.g.
                    // "reviewer", "planner"). The session_type
                    // belongs in the slot immediately above
                    // (which is the daemon's type field); the
                    // label slot takes `&tomb.label`.
                    match self.try_spawn_via_daemon(
                        &session_uid,
                        &workspace_id_owned,
                        wt_path,
                        session_type,
                        &tomb.label,
                        resume,
                        cols,
                        rows,
                        tomb.task_id.as_deref(),
                        None,
                        None,
                        &active_host,
                        pre_spawn_transcript.as_deref(),
                        false, // restore/revive is not a fresh owner placement
                        false, // global_perms
                        tomb.entry.as_ref().and_then(|e| e.model.as_deref()),
                        tomb.entry.as_ref().and_then(|e| e.effort.as_deref()),
                        tomb.managed_by_uid.as_deref(),
                    ) {
                        Some(Ok(s)) => Ok(s),
                        Some(Err(e)) => {
                            self.set_status_msg(&format!(
                                "Restore failed (daemon spawn): {}",
                                e
                            ));
                            failed.push(tomb);
                            continue;
                        }
                        None => {
                            self.set_status_msg(
                                "Internal: try_spawn_via_daemon returned None for daemon-eligible type",
                            );
                            failed.push(tomb);
                            continue;
                        }
                    }
                }
                _ => Session::new(
                    "/bin/bash",
                    &[],
                    cols,
                    rows,
                    worktree.clone(),
                    Default::default(),
                    None,
                ),
            };

            match result {
                Ok(s) => {
                    let pending = match tomb.session_type.as_str() {
                        "claude" => worktree.as_ref().map(|p| Self::list_jsonl_files(p)),
                        "codex" => worktree.as_ref().map(|p| Self::list_codex_sessions(p)),
                        _ => None,
                    };
                    let mut ts = make_simple_session_with_uid(
                        session_uid,
                        &tomb.label,
                        &tomb.session_type,
                        s,
                        pending,
                    );
                    ts.task_id = tomb.task_id.clone();
                    // migrate-tui-local: claude/codex sessions are
                    // daemon-owned now; pin host to the snapshot
                    // taken at the top of this method. Bash bypass
                    // also tags local (which is what active_host
                    // is in non-cloud reopen flows).
                    ts.host_id = active_host.clone();
                    // For Claude `--resume` keeps writing to the same JSONL,
                    // so the transcript id IS the live id immediately. For
                    // Codex the live id is rebound by the detector when the
                    // post-resume rollout appears in `pending_jsonl_files`.
                    if tomb.session_type == "claude" {
                        ts.transcript_id = followed_resume.clone().or_else(|| tomb.last_transcript_id.clone());
                    }
                    self.workspaces[wi].sessions.push(ts);
                    restored += 1;
                }
                Err(e) => {
                    self.set_status_msg(&format!("Restore failed: {}", e));
                    failed.push(tomb);
                }
            }
        }

        // Put any failures back so the user can A-O again later.
        self.workspaces[wi].tombstones.extend(failed);
        self.save_session_manifest();
        self.cursor = Cursor::Workspace(wi);
        self.clamp_cursor();
        self.set_status_msg(&format!(
            "Restored {}/{} session{}",
            restored,
            total,
            if total == 1 { "" } else { "s" },
        ));
    }

    /// Soft-close the workspace under the cursor: kill its session PTYs
    /// and hide from the sidebar. Worktree stays on disk; bindings persist.
    /// Each closed session leaves behind a `SessionTombstone` so the
    /// resolver can still answer `read_session_output` for it.
    pub(super) fn close_active_workspace(&mut self) {
        let Some(wi) = self.active_workspace_index() else {
            return;
        };
        if self.cancel_standby_workspace(wi){return;}
        // Tombstone every session before dropping. Helper persists the
        // manifest as a side-effect so a TUI crash mid-close doesn't
        // resurrect tombstoned sessions.
        self.tombstone_and_remove(wi, |_| true);
        if let Some(ws) = self.workspaces.get_mut(wi) {
            ws.is_closed = true;
            self.user_reopened.remove(&ws.id);
        }
        // Persist again in case `is_closed` flipped after the helper
        // already saved (cheap, just rewrites the same JSON).
        self.save_session_manifest();
        if let Some((nwi, _)) = self
            .workspaces
            .iter()
            .enumerate()
            .find(|(_, w)| !w.is_closed)
        {
            self.cursor = Cursor::Workspace(nwi);
        }
        self.clamp_cursor();
        self.set_status_msg("Workspace closed");
    }

    /// Cleanup may close only non-shell sessions confirmed in its preview.
    pub(super) fn close_cleanup_workspace(&mut self, approved: &std::collections::HashSet<SessionKey>) {
        let Some(wi) = self.active_workspace_index() else { return; };
        self.tombstone_and_remove(wi, |ts| {
            ts.continuous_task_id.is_none() && ts.workflow_run_id.is_none()
                && ts.session_type != "bash" && ts.session_type != "shell"
                && !is_open_assistant_row(ts)
                && approved.contains(&session_key(&ts.host_id, ts.session.daemon_session_uid.as_deref().unwrap_or(&ts.uid)))
        });
        if self.workspaces[wi].sessions.is_empty() {
            self.workspaces[wi].is_closed = true;
            self.user_reopened.remove(&self.workspaces[wi].id);
        }
        self.save_session_manifest();
        self.clamp_cursor();
        self.set_status_msg("Workspace cleanup submitted; unfinished sessions remain open unless included.");
    }

    /// Resurrect tombstoned sessions referenced by a bound task's
    /// `metadata.resume.designer_session_uid`. Generic by design — any
    /// skill that stashes a session uid under that key gets the same
    /// behavior on workspace reopen. First and currently only caller is
    /// the design-doc bundle (skill writes the uid; reopen brings the
    /// session back as a live `claude --resume <transcript_id>`).
    ///
    /// Returns the number of tombstones successfully respawned so
    /// callers can include it in status messages. Failures (missing
    /// transcript id, spawn error, unsupported session type) leave the
    /// tombstone in place so a subsequent reopen can retry.
    fn resurrect_designer_sessions_for_workspace(&mut self, wi: usize) -> usize {
        if wi >= self.workspaces.len() {
            return 0;
        }
        let ws_id = self.workspaces[wi].id.clone();
        let target_uids: Vec<String> = self
            .tasks
            .iter()
            .filter(|t| t.workspace_id.as_deref() == Some(ws_id.as_str()))
            .filter_map(|t| {
                t.metadata
                    .as_ref()
                    .and_then(|m| m.get("resume"))
                    .and_then(|r| r.get("designer_session_uid"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .collect();
        if target_uids.is_empty() {
            return 0;
        }

        let (cols, rows) = self.last_term_size;
        // Resurrect INTO this workspace → use the workspace's host (not the
        // global active_host).
        let active_host = self.workspaces[wi].host_id.clone();
        // A remote workspace's designer tombstones stay listed: the reopen's
        // restore prompt revives them on their host with the others.
        if active_host != cm_daemon::host_id::HostId::local() {
            return 0;
        }
        // migrate-tui-local Issue C: the resurrect path resolves a
        // claude transcript path on the local filesystem and
        // hands it (plus the workspace's worktree) to the daemon.
        // Fail fast on a non-local active host so we don't send
        // local-only paths to a remote daemon. Matches the
        // canonical guard pattern used by A-n / A-s / A-l.
        if let Err(e) = guard_local_host_only(
            &active_host,
            "designer-session resurrect",
        ) {
            self.set_status_msg(&format!("{}", e));
            return 0;
        }
        let workspace_id_owned = self.workspaces[wi].id.clone();
        let mut respawned = 0usize;
        for uid in target_uids {
            // Skip if the uid is already live (e.g. a previous resurrect
            // hop already brought it back) — never spawn a duplicate.
            if self.workspaces[wi]
                .sessions
                .iter()
                .any(|s| s.uid == uid && s.host_id == active_host)
            {
                continue;
            }
            let Some(ti) = self.workspaces[wi]
                .tombstones
                .iter()
                .position(|t| t.uid == uid && t.entry.as_ref().is_none_or(|e| e.host_id == active_host))
            else {
                continue;
            };
            let tomb = &self.workspaces[wi].tombstones[ti];
            if tomb.session_type != "claude" {
                continue;
            }
            let Some(transcript_id) = tomb.last_transcript_id.clone() else {
                continue;
            };
            let worktree_path = tomb
                .worktree_path
                .clone()
                .or_else(|| self.workspaces[wi].worktree_path.clone());
            let label = tomb.label.clone();
            let task_id = tomb.task_id.clone();
            let tomb_model = tomb.entry.as_ref().and_then(|e| e.model.clone());
            let tomb_effort = tomb.entry.as_ref().and_then(|e| e.effort.clone());

            let Some(wt_path) = worktree_path.as_deref() else {
                // No worktree — can't daemon-spawn. Leave tombstone
                // for retry on next reopen.
                continue;
            };

            // migrate-tui-local: route the resume through the
            // daemon RPC with --resume <transcript_id> threaded as
            // resume_session_id. The daemon registers the session
            // with the resumed transcript bound from spawn time.
            //
            // migrate-tui-local Issue 3: hand the deterministic
            // claude transcript path to the daemon up front.
            let pre_spawn_transcript = pre_spawn_transcript_path(
                "claude",
                wt_path,
                transcript_id.as_str(),
            );
            match self.try_spawn_via_daemon(
                &uid,
                &workspace_id_owned,
                wt_path,
                "claude",
                &label,
                Some(transcript_id.as_str()),
                cols,
                rows,
                task_id.as_deref(),
                None,
                None,
                &active_host,
                pre_spawn_transcript.as_deref(),
                false, // transcript resume is not a fresh owner placement
                false, // global_perms
                tomb_model.as_deref(),
                tomb_effort.as_deref(),
                tomb.managed_by_uid.as_deref(),
            ) {
                Some(Ok(s)) => {
                    let mut ts = make_simple_session_with_uid(
                        uid.clone(),
                        &label,
                        "claude",
                        s,
                        None,
                    );
                    ts.transcript_id = Some(transcript_id);
                    ts.task_id = task_id;
                    ts.host_id = active_host.clone();
                    self.workspaces[wi].sessions.push(ts);
                    self.workspaces[wi].tombstones.remove(ti);
                    respawned += 1;
                }
                Some(Err(_)) | None => {
                    // Spawn failed (or daemon returned None for an
                    // unexpected reason) — leave the tombstone in
                    // place so the user can retry.
                }
            }
        }
        if respawned > 0 {
            self.save_session_manifest();
        }
        respawned
    }

    pub(super) fn toggle_session_hidden(&mut self) {
        let (wi, si) = match &self.cursor {
            Cursor::Session(wi, si) => (*wi, *si),
            Cursor::Workspace(wi) => {
                // Toggle hidden on every session of the workspace (the task
                // header it replaced did this for its task's sessions).
                // Uses the majority-hidden state as the "current" so one
                // keypress always flips everything in unison.
                let wi = *wi;
                let Some(ws) = self.workspaces.get_mut(wi) else {
                    return;
                };
                if ws.sessions.is_empty() {
                    return;
                }
                let hidden_count = ws.sessions.iter().filter(|ts| ts.hidden).count();
                let new_hidden = hidden_count * 2 < ws.sessions.len();
                for ts in &mut ws.sessions {
                    ts.hidden = new_hidden;
                }
                self.save_session_manifest();
                self.needs_redraw = true;
                return;
            }
            // Backtest rows have no hidden bit — the group folds instead;
            // section headers likewise.
            Cursor::Backtest(_) | Cursor::Section(_) | Cursor::Division(_) | Cursor::Org(_) => return,
        };
        if let Some(ts) = self
            .workspaces
            .get_mut(wi)
            .and_then(|w| w.sessions.get_mut(si))
        {
            ts.hidden = !ts.hidden;
            self.save_session_manifest();
            self.needs_redraw = true;
        }
    }

    /// Enter input mode to create a new workspace (empty, no task binding).
    pub(super) fn start_new_session(&mut self) {
        // Seed with the first repo from config, sorted by name so the picker
        // is deterministic. ←/→ cycles through the rest.
        let repo_url = match sorted_repo_urls(&self.config.repos).first() {
            Some(url) => url.clone(),
            None => {
                self.set_status_msg("No repos configured");
                return;
            }
        };

        self.new_session_reports_to = Default::default();
        self.new_session_picker = None;
        let engine = self.global_settings.staffing.engine();
        self.form_model = super::model_field::ModelField::new(engine.as_session_type());
        self.input_mode = InputMode::NewSession {
            engine,
            label_text: String::new(),
            branch_text: String::new(),
            idle_timeout_text: DEFAULT_IDLE_TIMEOUT_SECS.to_string(),
            repo_url,
            seed_from: None,
            // Default the host to `local` (the overwhelmingly common case)
            // rather than a global mode the operator has to remember to set —
            // the global active_host is retired (DESIGN_REMOVE_GLOBAL_HOST.md).
            // ←/→ on the host field still picks any configured host per-task.
            host_id: self.default_launch_host(),
            active_field: 0,
        };
    }

    /// Enter input mode to add a terminal session to the active workspace.
    /// The new session inherits the task of the cursor's row: a session's
    /// task, or the workspace's task on its header.
    pub(super) fn start_new_terminal_session(&mut self) {
        let wi = match self.active_workspace_index() {
            Some(wi) => wi,
            None => {
                self.set_status_msg("No workspace selected");
                return;
            }
        };
        let task_id = self.cursor_scope_task_id();
        // Capture workspace_id (stable) instead of the index — backend
        // events fired while the form is open can reorder workspaces,
        // and a stored index would silently target the wrong workspace
        // by submit time.
        let workspace_id = self.workspaces[wi].id.clone();
        self.session_form_host = Some(self.workspaces[wi].host_id.clone());
        let engine = self.global_settings.staffing.engine();
        self.form_model =
            self.model_field_for_task(engine.as_session_type(), task_id.as_deref());
        self.input_mode = InputMode::NewTerminalSession {
            workspace_id,
            session_type: engine.as_session_type().to_string(),
            task_id,
            seed_from: None,
            resume_from: None,
            active_field: 0,
        };
    }

    /// Public wrapper exposed to the control-socket method handlers
    /// (which live in `crate::control::methods`).
    pub(crate) fn tombstone_session_pub(ws: &mut Workspace, si: usize) {
        Self::tombstone_session(ws, si);
    }

    /// 12e: route through `host_pool.for_host(&ts.host_id)` so a
    /// session pinned to a non-default host (created via `A-H`
    /// + `A-n`) gets its kill RPC fired against the right
    /// daemon. Pre-12e this dialed `cm_daemon::default_socket_path()`
    /// — fine for local-only but wrong the moment 12e ships
    /// multi-host UX.
    pub(crate) fn kill_daemon_session_if_attached(
        host_pool: &crate::host_pool::HostPool,
        ts: &TerminalSession,
    ) {
        if let Some(uid) = ts.session.daemon_session_uid.as_deref() {
            let socket = match host_pool.for_host(&ts.host_id) {
                Ok(h) => match h.socket_path() {
                    Some(p) => p,
                    None => {
                        eprintln!(
                            "cm-tui: A-w kill_session({}) skipped — \
                             host_pool for {} has no live socket path",
                            uid,
                            ts.host_id.as_str(),
                        );
                        return;
                    }
                },
                Err(e) => {
                    eprintln!(
                        "cm-tui: A-w kill_session({}) skipped — \
                         host_pool.for_host({}) failed: {}",
                        uid,
                        ts.host_id.as_str(),
                        e,
                    );
                    return;
                }
            };
            if let Err(e) = crate::client_session::rpc_kill_session(
                &socket,
                &host_pool.operator_token_for(&ts.host_id),
                uid,
            ) {
                eprintln!(
                    "cm-tui: A-w kill_session({}) failed: {} \
                     (orphan child will be reaped when it exits)",
                    uid, e,
                );
            }
        }
    }

    /// Close-path kill. Nothing follows at the same uid, so a remote kill
    /// runs on a worker instead of this input thread (a slow link made each
    /// A-w wait out the 5 s RPC budget). Local kills stay synchronous: the
    /// socket is on this machine and callers' ordering expectations hold.
    pub(crate) fn kill_daemon_session_for_close(
        host_pool: &std::sync::Arc<crate::host_pool::HostPool>,
        ts: &TerminalSession,
    ) {
        // A local non-assistant keeps today's synchronous kill. An assistant
        // (by its row's stamp) closes through `org.close_assistant`, which
        // waits on the planning API, so it runs off the input thread on any
        // host (O5).
        if ts.session.daemon_session_uid.is_none()
            || (ts.host_id == cm_daemon::host_id::HostId::local() && !is_open_assistant_row(ts))
        {
            Self::kill_daemon_session_if_attached(host_pool, ts);
            return;
        }
        let pool = std::sync::Arc::clone(host_pool);
        let host = ts.host_id.clone();
        let uid = ts.session.daemon_session_uid.clone().unwrap_or_default();
        let spawned = std::thread::Builder::new()
            .name("cm-close-kill".into())
            .spawn(move || {
                let Some(socket) = pool.for_host(&host).ok().and_then(|h| h.socket_path()) else {
                    eprintln!("cm-tui: A-w kill_session({uid}) skipped — host {} has no live socket", host.as_str());
                    return;
                };
                if let Err(e) = crate::client_session::close_session_deliberately(&socket, &pool.operator_token_for(&host), &uid) {
                    eprintln!("cm-tui: A-w kill_session({uid}) failed: {e} (orphan child will be reaped when it exits)");
                }
            });
        if spawned.is_err() {
            Self::kill_daemon_session_if_attached(host_pool, ts);
        }
    }

    /// Sub-2b-1 (review #1): push the resolved transcript path
    /// to the daemon when the TUI's detector binds (or rebinds)
    /// `ts.transcript_id` for a daemon-attached session. Without
    /// this, the daemon's `resolve_authorized_session` returns
    /// `state: "pending"` forever — the wire would tell the
    /// Python MCP `read_session_output` tool to poll, and the
    /// tool would never see a transcript.
    ///
    /// **No-ops when**:
    ///   - opt-in is off (no daemon to push to).
    ///   - session is not daemon-attached (`daemon_session_uid`
    ///     is `None` → the TUI's own `resolve_authorized_session`
    ///     serves the resolver leg).
    ///   - the agent module can't resolve a path (rare; e.g.
    ///     transcript_id became invalid or the agent type has
    ///     no transcript like bash).
    ///
    /// Called from every site that sets `ts.transcript_id` to
    /// `Some`. Re-pushing on rebind (`/clear`, codex-resume) is
    /// intentional — the daemon stores the latest value.
    /// Best-effort: log on RPC error and continue (the next
    /// rebind retries).
    pub(crate) fn push_transcript_path_to_daemon_if_attached(
        host_pool: &crate::host_pool::HostPool,
        ts: &TerminalSession,
        ws: &Workspace,
    ) {
        let Some(daemon_uid) = ts.session.daemon_session_uid.as_deref() else {
            return;
        };
        // 10f: daemon-mandatory; no opt-in gate. `daemon_session_uid`
        // being Some already implies a daemon-spawned session.
        // Resolve path via the engine-specific agent module
        // (the TUI's source of truth for Claude/Codex conventions).
        let Some(wt) = ws.worktree_path.as_deref() else {
            return;
        };
        let Some(agent) = crate::agent::agent_for(&ts.session_type) else { return; };
        let ctx = crate::agent::AgentCtx { ts, worktree_path: wt };
        let Some(path) = agent.transcript_path(ctx) else {
            return;
        };
        let path_str = path.to_string_lossy().to_string();
        // 12e: route through `host_pool.for_host(&ts.host_id)`
        // so a session on a non-default host pushes its
        // transcript path to the right daemon.
        let socket = match host_pool.for_host(&ts.host_id) {
            Ok(h) => match h.socket_path() {
                Some(p) => p,
                None => {
                    eprintln!(
                        "cm-tui: set_transcript_path({}) skipped — \
                         host_pool for {} has no live socket path",
                        daemon_uid,
                        ts.host_id.as_str(),
                    );
                    return;
                }
            },
            Err(e) => {
                eprintln!(
                    "cm-tui: set_transcript_path({}) skipped — \
                     host_pool.for_host({}) failed: {}",
                    daemon_uid,
                    ts.host_id.as_str(),
                    e,
                );
                return;
            }
        };
        if let Err(e) = crate::client_session::rpc_set_transcript_path(
            &socket,
            &host_pool.operator_token_for(&ts.host_id),
            daemon_uid,
            &path_str,
        ) {
            eprintln!(
                "cm-tui: session.set_transcript_path({}, {}) failed: {} \
                 (daemon's resolve_authorized_session will stay pending \
                 until the next rebind retries)",
                daemon_uid, path_str, e,
            );
        }
    }

    /// Sub-2a Finding #1: full-replace task tree push to the
    /// daemon. Called after every `self.tasks` mutation so the
    /// daemon's `DaemonState.task_tree` stays current for the
    /// Session-caller descendant-task auth walk.
    ///
    /// Gated on `CM_USE_DAEMON_SOCKET=1`. With opt-in off the
    /// daemon isn't running and a connect attempt would just
    /// log noise; skip the RPC entirely. With opt-in on the
    /// daemon was launched at startup (see `main.rs:60`), so a
    /// connect failure here is a real fault — log it and
    /// continue (the next push will retry; auth meanwhile
    /// falls back to the pre-push tree).
    ///
    /// Full-replace semantics: the daemon's `task_update_tree`
    /// method clears + re-inserts on every call. Cheaper than
    /// computing diffs in the TUI and avoids drift if a single
    /// incremental push is lost.
    /// 10d-1: push the TUI's session snapshot to the daemon so
    /// the daemon recognizes TUI-minted sessions. Lands in
    /// `daemon::state::DaemonState::tui_sessions` via
    /// `tui.update_sessions_snapshot`. Full-replace semantics
    /// (replace-not-merge), same shape as
    /// [`push_task_tree_to_daemon`].
    ///
    /// **No auth consumer yet**: 10d-1 lands the push + storage.
    /// The workflow-method auth consumer in 10d-2 reads from
    /// `state.tui_sessions`; without that push wired here, 10d-2
    /// would have nothing to read.
    /// Build a per-host owned snapshot of TUI sessions and hand
    /// it off to the background `push_worker`. Main-thread cost:
    /// one clone of each session's small strings + an mpsc
    /// `send`. The fanout (per-host dial, RPC, reachability cache
    /// updates) happens on the worker thread — keystroke handling
    /// no longer waits on network RTT.
    pub(crate) fn push_tui_sessions_to_daemon(&self) {
        self.push_worker.push_tui_sessions(self.tui_sessions_to_push());
    }

    pub(super) fn tui_sessions_to_push(&self) -> HashMap<cm_daemon::host_id::HostId, Vec<crate::push_worker::TuiSessionRow>> {
        // Pre-seed each configured host with an empty vec so an
        // empty snapshot still produces a (host, []) entry and
        // clears the daemon's `tui_sessions` map on the
        // worker-side full-replace.
        let mut per_host: HashMap<
            cm_daemon::host_id::HostId,
            Vec<crate::push_worker::TuiSessionRow>,
        > = HashMap::new();
        for host in &self.hosts.hosts {
            per_host.insert(host.id.clone(), Vec::new());
        }
        // Rows with unknown display preferences omit them until learned or
        // explicitly edited. The worker excludes attached rows from the auth
        // snapshot: the daemon already owns those sessions.
        // Bucket by pinned host so preferences never cross daemon identities.
        for w in &self.workspaces {
            // 5d: carry the workspace identity + checkout on every row.
            // The daemon's `list_sessions` previously reported
            // `workspace_id: null` and no `worktree_path` at all for
            // TUI-owned sessions, so an agent could not see that a
            // TUI-launched sibling shares its worktree.
            let worktree_path =
                w.worktree_path.as_ref().map(|p| p.display().to_string());
            for ts in &w.sessions {
                if let Some(bucket) = per_host.get_mut(&ts.host_id) {
                    bucket.push(crate::push_worker::TuiSessionRow {
                        preferences: (!self.unknown_session_preferences.contains(&(ts.host_id.clone(), ts.uid.clone()))
                            && !self.conflicted_session_preferences.contains(&(ts.host_id.clone(), ts.uid.clone())))
                            .then(|| cm_daemon::resume_identity::Preferences::from_entry(&ts.to_manifest_entry())),
                        daemon_attached: ts.session.daemon_session_uid.is_some(),
                        uid: ts.uid.clone(),
                        task_id: ts.task_id.clone(),
                        label: Some(ts.label.clone()),
                        session_type: Some(ts.session_type.clone()),
                        hidden: ts.hidden,
                        workflow_run_id: ts.workflow_run_id.clone(),
                        workflow_role: ts.workflow_role.clone(),
                        global_perms: ts.global_perms,
                        workspace_id: Some(w.id.clone()),
                        worktree_path: worktree_path.clone(),
                    });
                }
            }
        }
        // Keep final preferences in the coalesced snapshot even if the row
        // was edited and closed before the worker sent its previous update.
        for ws in &self.workspaces {
            for tomb in &ws.tombstones {
                let Some(e) = &tomb.entry else { continue; };
                if self.workspaces.iter().flat_map(|w| &w.sessions)
                    .any(|ts| ts.uid == e.uid && ts.host_id == e.host_id) { continue; }
                if let Some(bucket) = per_host.get_mut(&e.host_id) {
                    bucket.push(crate::push_worker::TuiSessionRow {
                        preferences: (!self.unknown_session_preferences.contains(&(e.host_id.clone(), e.uid.clone()))
                            && !self.conflicted_session_preferences.contains(&(e.host_id.clone(), e.uid.clone())))
                            .then(|| cm_daemon::resume_identity::Preferences::from_entry(e)),
                        daemon_attached: true, uid: e.uid.clone(), task_id: None,
                        label: None, session_type: None, hidden: e.hidden,
                        workflow_run_id: None, workflow_role: None, global_perms: false,
                        workspace_id: None, worktree_path: None,
                    });
                }
            }
        }
        per_host
    }

    /// 10d-1: unified state-snapshot push. Sites that mutate
    /// EITHER the task tree OR the session list should call
    /// this single helper. Pre-10d-1 those sites called
    /// `push_task_tree_to_daemon` directly; replacing with
    /// `push_state_to_daemon` means session-list mutations
    /// (add, remove, hide, label, task rebind) automatically
    /// keep the daemon's TUI-session view current.
    pub(crate) fn push_state_to_daemon(&self) {
        self.push_task_tree_to_daemon();
        self.push_tui_sessions_to_daemon();
        self.push_sidebar_to_daemon();
        // 10d-2c-2-1: workflow definitions are static after TOML
        // load, but bundling the push here is the simplest way to
        // ensure they reach the daemon at least once during the
        // normal startup chain (App::new → first mutation →
        // push_state). The re-push cost is a small JSON object
        // over a local UDS — cheaper than wiring a one-shot at
        // startup-complete.
        self.push_workflow_definitions_to_daemon();
    }

    /// 10d-1 graceful-shutdown clear (now a no-op, post-review
    /// finding #14): pushing an empty snapshot at TUI shutdown
    /// locked out any TUI-local workflow participant whose PTY
    /// outlived the TUI (Session::Drop is detach-only — the
    /// child PTY survives until `kill_session` or natural exit).
    /// The orphan agent's MCP `workflow_transition` call then
    /// hit daemon-side `lookup_session_any` with an empty
    /// `tui_sessions` map and got Unauthorized mid-flight.
    ///
    /// The stale-rows concern that motivated the original clear
    /// is bounded the same way the crash case always was: the
    /// next TUI restart's first `reconcile_tasks` /
    /// `restore_sessions` push REPLACES (not merges) the
    /// snapshot. Any rows from the prior TUI session disappear
    /// the moment the next TUI launches. Until then, the rows
    /// are harmless to readers that gate on
    /// `state.sessions.contains_key(uid)` first (the daemon's
    /// dispatch paths do), and useful to the workflow-auth path
    /// for orphaned participants that need to keep transitioning.
    pub(crate) fn clear_tui_sessions_on_daemon(&self) {
        // Intentional no-op. See doc comment.
    }

    /// 10d-2c-2-1: push the in-memory workflow-definitions map
    /// (loaded from `workflows/*.toml`) to the daemon. Opt-in
    /// gated on `CM_USE_DAEMON_SOCKET` — same gate as the other
    /// daemon-side pushes. Errors are logged-and-continued so a
    /// daemon hiccup doesn't kill TUI startup.
    ///
    /// Called once at `App::new`, immediately after the TOML load.
    /// Workflow definitions are static after launch, so a single
    /// startup push is sufficient; the upcoming 2c-2-2 daemon
    /// driver reads from `DaemonState.workflow_definitions`.
    /// Clone the in-memory workflow-definitions map and hand off
    /// to the background `push_worker`. Static after TOML load;
    /// the worker's dedup will short-circuit re-pushes after the
    /// startup propagation.
    pub(crate) fn push_workflow_definitions_to_daemon(&self) {
        let hosts: Vec<cm_daemon::host_id::HostId> =
            self.hosts.hosts.iter().map(|h| h.id.clone()).collect();
        self.push_worker.push_workflow_defs(self.workflows.clone(), hosts);
    }

    /// Build owned task-tree + workspaces vecs and hand off to
    /// the background `push_worker`. Was the main source of the
    /// 5s-tick lag spike (reconcile_tasks fires this on every
    /// `TasksUpdated` event); now non-blocking on the main thread.
    pub(crate) fn push_task_tree_to_daemon(&self) {
        let tasks = self.task_tree_push_entries();
        let workspaces: Vec<(String, Option<String>, u64)> = self
            .workspaces
            .iter()
            .filter(|w|w.standby_launch().is_none())
            .map(|w| {
                (
                    w.id.clone(),
                    w.worktree_path
                        .as_ref()
                        .map(|p| p.display().to_string()),
                    cm_daemon::org_bridge::binding_epoch(w.org.as_ref()).unwrap_or(0),
                )
            })
            .collect();
        let hosts: Vec<cm_daemon::host_id::HostId> =
            self.hosts.hosts.iter().map(|h| h.id.clone()).collect();
        self.push_worker.push_task_tree(tasks, workspaces, hosts);
    }

    /// The `task.update_tree` rows: the sidebar's running/blocked tasks with
    /// their workspaces, then the parent edge of every other subtask in the
    /// last planning snapshot (done, backlog, draft, archived). The daemon's
    /// descendant-scope checks walk this tree; pre-fix it carried only the
    /// sidebar rows, so a finished subtask fell out of its parent's scope.
    /// Top-level tasks outside the sidebar are left out: a task the tree
    /// doesn't know already reads as top-level.
    pub(crate) fn task_tree_push_entries(&self) -> Vec<(String, Option<String>, Option<String>)> {
        let mut entries: Vec<(String, Option<String>, Option<String>)> = self
            .tasks
            .iter()
            .filter_map(|t| {
                t.task_id.as_ref().map(|id| {
                    (id.clone(), t.parent_task_id.clone(), t.workspace_id.clone())
                })
            })
            .collect();
        let pushed: std::collections::HashSet<String> =
            entries.iter().map(|(id, _, _)| id.clone()).collect();
        let mut subtasks: Vec<(String, Option<String>, Option<String>)> = self
            .planning_task_edges()
            .filter(|(id, _)| !pushed.contains(*id))
            .map(|(id, parent)| (id.to_string(), Some(parent.to_string()), None))
            .collect();
        subtasks.sort();
        entries.extend(subtasks);
        entries
    }

    /// Register a just-minted subtask with its host daemon SYNCHRONOUSLY
    /// (fix-launch-mcmp). `push_task_tree_to_daemon` above hands the
    /// snapshot to `PushWorker` and returns immediately, which is right for
    /// the steady-state pushes it was built for and WRONG for a mint the
    /// caller is about to act on: `mcp_start_session(isolated=true)` calls
    /// `create_subtask` on the TUI socket and `mcp_start_session` on the
    /// daemon socket inside one MCP tool call, so the spawn reaches the
    /// daemon before the push does and bounces with `unauthorized: task
    /// '<id>' is not the caller's task or a descendant`.
    ///
    /// Blocking here is safe: the control-socket handler that calls this
    /// already blocks on the planning API's `create_task` and on `git
    /// worktree add`, both orders of magnitude slower than a unix-socket
    /// round trip, and `rpc_round_trip` bounds the read/write anyway.
    pub(crate) fn register_agent_subtask_with_daemon(
        &self,
        host_id: &cm_daemon::host_id::HostId,
        task_id: &str,
        parent_task_id: &str,
        workspace_id: &str,
        worktree_path: Option<&std::path::Path>,
        workspace_kind: Option<&str>,
    ) -> Result<(), String> {
        let daemon_socket = self
            .host_pool
            .for_host(host_id)
            .map_err(|e| {
                format!("host_pool.for_host({}) unavailable: {}", host_id.as_str(), e)
            })?
            .socket_path()
            .ok_or_else(|| {
                format!("host_pool.for_host({}) has no live socket path", host_id.as_str())
            })?;
        crate::client_session::rpc_register_agent_subtask(
            &daemon_socket,
            &self.host_pool.operator_token_for(host_id),
            task_id,
            parent_task_id,
            workspace_id,
            worktree_path,
            workspace_kind,
        )
        .map_err(|e| e.to_string())
    }

    /// Bulk session removal that preserves the tombstone invariant.
    /// Walks `ws.sessions`, tombstones each entry where `should_drop`
    /// returns true, marks the PTY exited, and removes it. Use this
    /// instead of `ws.sessions.retain(...)` or `ws.sessions.clear()` —
    /// otherwise `read_session_output` for the closed sessions returns
    /// `not_found` instead of `state: "exited"`.
    ///
    /// **Persists the manifest before returning** when anything was
    /// removed. This is deliberate — every previous round of review
    /// found another caller that forgot to persist, breaking Phase 2b
    /// across TUI crashes. Pushing the save into the helper makes it
    /// impossible to forget. Callers can ignore the return value if
    /// they don't need the count; the persist is unconditional.
    pub(crate) fn tombstone_and_remove(
        &mut self,
        ws_index: usize,
        should_drop: impl FnMut(&TerminalSession) -> bool,
    ) -> usize {
        self.tombstone_and_remove_inner(ws_index, should_drop, true)
    }

    pub(crate) fn tombstone_exited_and_remove(
        &mut self, ws_index: usize, should_drop: impl FnMut(&TerminalSession) -> bool,
    ) -> usize {
        self.tombstone_and_remove_inner(ws_index, should_drop, false)
    }

    fn tombstone_and_remove_inner(
        &mut self, ws_index: usize, mut should_drop: impl FnMut(&TerminalSession) -> bool,
        kill: bool,
    ) -> usize {
        // 12e: snapshot the pool Arc so we can call
        // `kill_daemon_session_if_attached` while `ws` holds a
        // mutable borrow of `self.workspaces`.
        let pool = std::sync::Arc::clone(&self.host_pool);
        // Collected here so reconnect bookkeeping can be cleared AFTER the
        // `&mut self.workspaces` borrow ends (forget_reconnect_state needs
        // `&mut self`).
        let mut removed_uids: Vec<(cm_daemon::host_id::HostId, String)> = Vec::new();
        {
            let Some(ws) = self.workspaces.get_mut(ws_index) else {
                return 0;
            };
            let mut i = 0;
            while i < ws.sessions.len() {
                if should_drop(&ws.sessions[i]) {
                    // Slice 10c-e-3b-fix2: operator-driven kill
                    // before drop. See `kill_daemon_session_if_attached`
                    // for rationale. Bulk-cleanup paths (task close,
                    // workspace teardown) flow through here too.
                    if kill {
                        Self::kill_daemon_session_for_close(&pool, &ws.sessions[i]);
                    }
                    Self::tombstone_session(ws, i);
                    ws.sessions[i].session.exited = true;
                    removed_uids.push((ws.sessions[i].host_id.clone(), ws.sessions[i].uid.clone()));
                    ws.sessions.remove(i);
                } else {
                    i += 1;
                }
            }
        }
        // Cancel reconnect/reattach for every removed session so a
        // closed-while-offline remote session isn't resurrected on reconnect.
        for (host, uid) in &removed_uids {
            self.forget_reconnect_state_for_host(host, uid);
        }
        let removed = removed_uids.len();
        if removed > 0 {
            self.save_session_manifest();
        }
        removed
    }

    /// Build a tombstone from `ws.sessions[si]` and push it onto
    /// `ws.tombstones`. Doesn't remove the session — caller does that
    /// to keep the borrow flow simple. Snapshots the workspace's
    /// `worktree_path` into the tombstone so post-close mutations of
    /// the workspace (e.g. `push_active` clearing the path) don't
    /// silently break `read_session_output`.
    fn tombstone_session(ws: &mut Workspace, si: usize) {
        let Some(ts) = ws.sessions.get(si) else {
            return;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let worktree_snapshot = ws.worktree_path.clone();
        ws.tombstones.push(SessionTombstone {
            entry: Some(ts.to_manifest_entry()),
            uid: ts.uid.clone(),
            managed_by_uid: ts.managed_by_uid.clone(),
            label: ts.label.clone(),
            session_type: ts.session_type.clone(),
            task_id: ts.task_id.clone(),
            last_transcript_id: ts.transcript_id.clone(),
            worktree_path: worktree_snapshot,
            generation: ts.generation,
            exited_at: now,
        });
    }

    /// Close the current session: extract a `SessionTombstone` from its
    /// metadata, push it onto the workspace's tombstone list, then drop
    /// the live entry (which tears down the PTY). The resolver can still
    /// answer `read_session_output` for the closed session via the
    /// tombstone.
    pub(super) fn close_active_session(&mut self) {
        // 12e: snapshot the pool Arc for the same reason as
        // `tombstone_and_remove` — workspaces takes a mut
        // borrow of self below.
        let pool = std::sync::Arc::clone(&self.host_pool);
        match self.cursor.clone() {
            Cursor::Session(wi, si) => {
                if let Some(ws) = self.workspaces.get_mut(wi) {
                    if si < ws.sessions.len() {
                        // Slice 10c-e-3b-fix2: operator-driven
                        // kill BEFORE drop. Daemon-attached
                        // sessions need an explicit kill_session
                        // RPC because Drop is detach-only by
                        // design.
                        Self::kill_daemon_session_for_close(&pool, &ws.sessions[si]);
                        Self::tombstone_session(ws, si);
                        let closed_uid = ws.sessions[si].uid.clone();
                        let closed_host = ws.sessions[si].host_id.clone();
                        let was_agent = ws.sessions[si].session_type != "bash";
                        ws.sessions.remove(si);
                        if ws.sessions.is_empty() {
                            self.cursor = Cursor::Workspace(wi);
                        } else {
                            let new_si = si.min(ws.sessions.len() - 1);
                            self.cursor = Cursor::Session(wi, new_si);
                        }
                        // Cancel any reconnect/reattach for the closed session
                        // so it isn't resurrected once the tunnel returns.
                        self.forget_reconnect_state_for_host(&closed_host, &closed_uid);
                        self.save_session_manifest();
                        self.set_status_msg("Session closed");
                        if was_agent {
                            self.after_agent_gone(wi, LastAgentClose::Owner);
                        }
                    }
                }
            }
            Cursor::Workspace(wi) => {
                let task = self.workspace_task(wi);
                let Some(ws) = self.workspaces.get_mut(wi) else { return };
                if ws.sessions.len() == 1 {
                    // Same operator-kill semantics as the
                    // Session-cursor arm above.
                    Self::kill_daemon_session_for_close(&pool, &ws.sessions[0]);
                    Self::tombstone_session(ws, 0);
                    let closed_uid = ws.sessions[0].uid.clone();
                    let closed_host = ws.sessions[0].host_id.clone();
                    let was_agent = ws.sessions[0].session_type != "bash";
                    ws.sessions.remove(0);
                    self.cursor = Cursor::Workspace(wi);
                    // Cancel any reconnect/reattach for the closed session.
                    self.forget_reconnect_state_for_host(&closed_host, &closed_uid);
                    self.save_session_manifest();
                    self.set_status_msg("Session closed");
                    if was_agent {
                        self.after_agent_gone(wi, LastAgentClose::Owner);
                    }
                } else if ws.sessions.len() > 1 {
                    // The workspace row stands for its task (it replaced the
                    // task header, 2026-11-05): close every session of that
                    // task. Shells and other tasks' sessions stay. Tombstone
                    // each so `read_session_output` keeps working.
                    let Some(target) = task else {
                        self.set_status_msg(
                            "Focus a session to close it (A-W closes the workspace)",
                        );
                        return;
                    };
                    let removed = self.tombstone_and_remove(wi, |ts| {
                        ts.task_id.as_deref() == Some(target.as_str())
                    });
                    if removed > 0 {
                        // Helper already saved the manifest.
                        self.set_status_msg(&format!("Closed {} session(s)", removed));
                        self.after_agent_gone(wi, LastAgentClose::Owner);
                    } else {
                        self.set_status_msg("No session of this workspace's task to close");
                    }
                }
            }
            Cursor::Backtest(_) => {
                self.set_status_msg(
                    "Backtest runs have no local session to close — they leave \
                     the group on their own",
                );
            }
            Cursor::Section(_) => {
                self.set_status_msg("A section has no session to close (A-x deletes the section)");
            }
            Cursor::Division(_) => {
                self.set_status_msg("A division header has no session to close");
            }
            Cursor::Org(_) => {
                self.set_status_msg("A team or member header has no session to close");
            }
        }
    }

    /// Create a fresh standalone workspace — A-n flow. No task binding.
    /// Load the named snapshot and materialize it into `worktree_path`'s
    /// expected on-disk locations. Returns the full `ClonedSession` so
    /// the caller can pass `transcript_id` as `resume_session_id` to
    /// `build_args` / `codex_args` AND, if a later step (build_args,
    /// spawn) fails, remove the cloned `transcript_path` to keep retries
    /// unblocked. On clone/load error, toasts and returns `None`.
    ///
    /// **Engine-asymmetric integration** (see ClonedSession rustdoc):
    /// - Claude Code: returned id IS the live transcript id; caller sets
    ///   `ts.transcript_id = Some(id)`, `pending_jsonl_files = None`.
    /// - Codex: returned id is a *resume-source* id only — `codex resume`
    ///   reads our seed file once, then mints a fresh rollout. Caller
    ///   leaves `ts.transcript_id = None` and primes
    ///   `pending_jsonl_files` AFTER this call so the detector picks up
    ///   the new rollout (not the seed file).
    fn clone_snapshot_for_spawn(
        &mut self,
        name: &str,
        engine: Engine,
        worktree_path: &Path,
    ) -> Option<agent_memory::ClonedSession> {
        let snap = match agent_memory::load(name) {
            Ok(s) => s,
            Err(e) => {
                self.set_status_msg(&format!("Snapshot load failed: {e}"));
                return None;
            }
        };
        if snap.manifest.engine != engine {
            // Picker filters by engine but a hand-crafted manifest or a
            // stale form could still reach this branch — refuse rather
            // than producing an incoherent clone.
            self.set_status_msg(
                "Snapshot engine doesn't match this session type",
            );
            return None;
        }
        match agent_memory::clone_into_session(&snap, worktree_path) {
            Ok(cloned) => Some(cloned),
            Err(e) => {
                self.set_status_msg(&format!("Snapshot clone failed: {e}"));
                None
            }
        }
    }

    /// Undo a snapshot clone when a later step (build_args, PTY spawn)
    /// fails. Removes the transcript AND restores every merged memory
    /// file to its pre-clone state — otherwise a subsequent unseeded
    /// Claude session in the same worktree would silently inherit the
    /// snapshot's memory entries (the merge wrote them to disk and only
    /// the transcript would have been removed by a partial cleanup).
    pub(super) fn cleanup_failed_clone(cloned: &agent_memory::ClonedSession) {
        agent_memory::cleanup_clone(cloned);
    }

    pub(super) fn create_local_session(
        &mut self,
        chosen_host: &cm_daemon::host_id::HostId,
        repo_url: &str,
        label: &str,
        engine: LaunchEngine,
        start_branch: Option<&str>,
        idle_timeout_secs: u16,
        seed_from: Option<&str>,
        in_place: bool,
        // The form's explicit Model; `None` = engine default.
        model: Option<&str>,
        effort: Option<&str>,
    ) {
        // Host-picker (A-n): the host is now an explicit per-A-n choice on the
        // form (defaulting to `active_host`), passed in as `chosen_host` —
        // NOT read from the global `self.active_host`. Snapshot it ONCE here
        // and thread the same value through `try_spawn_via_daemon` AND the
        // TerminalSession.host_id assignment below, so a concurrent A-H cycle
        // can't tag the session with a different host mid-create. (Was the
        // 12e-r2 F1 active_host snapshot before the picker landed.)
        let active_host = chosen_host.clone();
        // Sidebar sections: a workspace created while the cursor is inside a
        // section (its header, or any row of a member workspace) joins that
        // section. Captured BEFORE the spawn moves the cursor.
        let inherit_section = self.cursor_section_id();
        // Phase 3 (remote-session-execution): a non-local chosen host routes
        // A-n to the daemon-resolved `create_session` path — the daemon makes
        // the worktree and builds argv/env on its OWN filesystem, then the TUI
        // attaches over the host's socket. Local A-n runs the existing path
        // below, unchanged (it always passed the old `guard_local_host_only`,
        // so removing that guard is a no-op for the local branch).
        if active_host != crate::hosts::HostId::local() || engine == LaunchEngine::Antigravity {
            self.create_remote_session(
                &active_host,
                repo_url,
                label,
                engine,
                start_branch,
                idle_timeout_secs,
                seed_from,
                in_place,
                model, effort,
            );
            return;
        }
        let main_repo = match worktree::find_local_repo(repo_url) {
            Some(p) => p,
            None => {
                self.set_status_msg("Repo not found locally");
                return;
            }
        };

        let slug = worktree::slugify(label);
        if slug.is_empty() {
            self.set_status_msg("Invalid name");
            return;
        }

        // Fail-fast on snapshot load BEFORE touching git. Without this,
        // a non-existent / corrupt snapshot would leave a freshly-created
        // worktree + branch orphaned on disk, and a retry would fail
        // because the worktree path is taken. The later
        // `clone_snapshot_for_spawn` re-validates (load is idempotent
        // and cheap) — this early check just keeps git off the failure
        // path.
        if let Some(name) = seed_from {
            if let Err(e) = validate_seed_loadable(name) {
                self.set_status_msg(&e);
                return;
            }
        }

        // In-place: the working directory IS the main checkout. Skip BOTH
        // `create_worktree` (would mint a `cm/<slug>` branch + worktree dir)
        // AND `setup_worktree` (would re-run `setup_worktree.sh` against the
        // live repo). Cloning `main_repo` keeps `worktree_path` byte-equal to
        // `main_repo_path` so `Workspace::is_in_place()` is true.
        let worktree_path = if in_place {
            main_repo.clone()
        } else {
            match worktree::create_worktree(&main_repo, &slug, start_branch) {
                // `_created` flag (created-vs-reused) is unused on this path.
                Ok((p, _created)) => p,
                Err(e) => {
                    self.set_status_msg(&format!("Worktree: {}", e));
                    return;
                }
            }
        };
        if !in_place {
            worktree::setup_worktree(&main_repo, &worktree_path);
        }

        let session_type = engine.as_session_type();
        // Materialize the seed before taking the transcript baseline so a
        // Codex resume discovers the new rollout rather than its seed file.
        let cloned: Option<agent_memory::ClonedSession> = match seed_from {
            Some(name) => match self.clone_snapshot_for_spawn(
                name,
                match engine {
                    LaunchEngine::Claude => Engine::ClaudeCode,
                    LaunchEngine::Codex => Engine::Codex,
                    LaunchEngine::Antigravity => unreachable!("daemon-only launch"),
                },
                &worktree_path,
            ) {
                Some(c) => Some(c),
                None => return, // clone failure already toasted
            },
            None => None,
        };

        let (cols, rows) = self.last_term_size;
        // Generate uid first so the MCP config carries the matching
        // CM_TUI_SESSION_ID. A-n sessions are taskless — pass None for
        // workflow meta.
        let session_uid = new_session_uid();
        let cloned_transcript_id = cloned.as_ref().map(|c| c.transcript_id.clone());
        // Claude resumes keep their transcript; Codex resumes mint a fresh
        // rollout, which must be discovered after spawn (same as A-s).
        let pending = match (engine, cloned.is_some()) {
            (LaunchEngine::Claude, true) => None,
            (LaunchEngine::Claude, false) => Some(Self::list_jsonl_files(&worktree_path)),
            (LaunchEngine::Codex, _) => Some(Self::list_codex_sessions(&worktree_path)),
            (LaunchEngine::Antigravity, _) => unreachable!("daemon-only launch"),
        };

        // Slice 10c-e-3: pre-generate the workspace id so the
        // daemon spawn branch can auto-register it on
        // `start_session`. The Workspace struct below picks this
        // same id up — that's what makes the daemon's view of the
        // workspace and the TUI's view share an identity.
        let workspace_id_pre = new_workspace_id();

        // migrate-tui-local Issue 3: seeded clones already
        // have a transcript_id at construction (the clone's
        // id); the JSONL is on disk and claude --resume keeps
        // writing to it, so the path is deterministic and we
        // can hand it to the daemon up front. Plain A-n spawns
        // (no seed) leave transcript_path None — the post-spawn
        // detector handles the fresh transcript.
        let pre_spawn_transcript = cloned_transcript_id.as_deref().and_then(|sid| {
            pre_spawn_transcript_path(session_type, &worktree_path, sid)
        });
        let s = match self.try_spawn_via_daemon(
            &session_uid,
            &workspace_id_pre,
            &worktree_path,
            session_type,
            session_type,
            cloned_transcript_id.as_deref(),
            cols,
            rows,
            // A-n / create_local_session is taskless by design
            // (the user creates the workspace before any task
            // is bound). The session is taskless from the
            // daemon's POV too — auth uses the taskless-caller
            // same-workspace branch.
            None,
            // A-n / create_local_session is not a workflow
            // participant at spawn time; if the user later
            // launches a workflow on this session,
            // `rpc_set_workflow_context` updates the daemon copy.
            None,
            None,
            &active_host,
            pre_spawn_transcript.as_deref(),
            true, // fresh A-n, including a seeded snapshot clone
            false, // global_perms
            model,
            effort,
            None,
        ) {
            Some(Ok(s)) => s,
            Some(Err(e)) => {
                if let Some(c) = cloned.as_ref() {
                    Self::cleanup_failed_clone(c);
                }
                self.set_status_msg(&format!(
                    "Daemon spawn failed: {}",
                    e
                ));
                return;
            }
            None => {
                // Both launch engines are daemon-eligible, so this never
                // returns None here. Surface loudly if it does.
                if let Some(c) = cloned.as_ref() {
                    Self::cleanup_failed_clone(c);
                }
                self.set_status_msg(&format!(
                    "Internal: try_spawn_via_daemon returned None for '{session_type}'",
                ));
                return;
            }
        };

        let ts = TerminalSession {
            org: None,
            model: s.spawn_model.clone(),
            model_source: s.spawn_model_source.clone(),
            starting_model: s.spawn_model.clone(),
            capacity_downgrade_owner_locked: false,
            effort: s.spawn_effort.clone(),
            effort_source: s.spawn_effort_source.clone(),
            color: None,
            uid: session_uid,
            label: session_type.to_string(),
            session_type: session_type.to_string(),
            session: s,
            status: SessionStatus::Running,
            idle_since: None,
            last_write_at: None,
            transcript_id: if engine == LaunchEngine::Claude {
                cloned_transcript_id
            } else {
                None
            },
            generation: 0,
            pending_jsonl_files: pending,
            hidden: false,
            idle_timeout_secs,
            burst_threshold: 0,
            pending_prompt: None,
            pending_clear: None,
            workflow_run_id: None,
            workflow_role: None,
            continuous_task_id: None,
            last_delivery: None,
            task_id: None,
            notify_on_idle: false,
            global_perms: false,
            pending_enter: None,
            created_at: Instant::now(),
            managed_by_uid: None,
            seeded_from_snapshot: seed_from.map(str::to_string),
            preserved_last_exit: None,
            // 12e-r2 F1: use the active_host SNAPSHOT taken at
            // the top of this function — same value the spawn
            // dialed against. Reading `self.active_host` here
            // would race a concurrent cycle and tag the
            // session with the wrong host.
            host_id: active_host.clone(),
        };
        let ws = Workspace {
            org: None,
            color: None,
            pinned: false,
            id: workspace_id_pre,
            name: label.to_string(),
            is_closed: false,
            is_cloud: false,
            repo_url: Some(repo_url.to_string()),
            worktree_path: Some(worktree_path),
            main_repo_path: Some(main_repo),
            worker_vm: None,
            worker_zone: None,
            // Same host the session was spawned on (the snapshot above).
            host_id: active_host.clone(),
            sessions: vec![ts],
            tombstones: Vec::new(),
        };
        let new_wi = self.workspaces.len();
        let new_ws_id = ws.id.clone();
        self.workspaces.push(ws);
        if let Some(sid) = inherit_section {
            // Persisted by the manifest save further down this path.
            self.workspace_sections.insert(new_ws_id, sid);
        }
        // Sub-2b-1 review-r#2 #3: seeded sessions have a known
        // transcript_id at construction time (the clone's id —
        // see `cloned_transcript_id`). The discovery loop's
        // `initial_bind` branch won't fire for them
        // (transcript_id is already Some), so push the
        // transcript_path here explicitly. No-op for local-only
        // sessions (the push helper gates on
        // `daemon_session_uid.is_some()`).
        if let Some(ws) = self.workspaces.get(new_wi) {
            if let Some(ts) = ws.sessions.get(0) {
                Self::push_transcript_path_to_daemon_if_attached(&self.host_pool, ts, ws);
            }
        }
        self.cursor = Cursor::Session(new_wi, 0);
        self.save_session_manifest();
        // Sub-2b-3 review-5 #2: A-n added a new workspace with
        // a fresh worktree_path. The daemon needs that mapping
        // BEFORE a freshly-spawned agent calls mcp_start_session
        // (descendant-task resolution looks up the workspace
        // via state.workspaces). Without this push, the agent
        // would race the next API-driven reconcile.
        self.push_state_to_daemon();
        self.set_status_msg("Workspace created");
    }

    /// Phase 3 (remote-session-execution): A-n on a REMOTE daemon host.
    /// The daemon resolves the repo, creates the worktree, and builds
    /// argv/env on its OWN filesystem (`create_session` RPC); the TUI sends
    /// only the high-level request — NO local argv/env/working_dir/MCP-path/
    /// cgroup_prefix — then attaches over the host's socket via
    /// `try_attach_via_daemon_with_deps` and builds a `TerminalSession`
    /// pinned to that host.
    ///
    /// In-place work and snapshot materialization are resolved by the host.
    fn create_remote_session(
        &mut self,
        host: &cm_daemon::host_id::HostId,
        repo_url: &str,
        label: &str,
        engine: LaunchEngine,
        start_branch: Option<&str>,
        idle_timeout_secs: u16,
        seed_from: Option<&str>,
        in_place: bool,
        model: Option<&str>,
        effort: Option<&str>,
    ) {
        let slug = worktree::slugify(label);
        if slug.is_empty() {
            self.set_status_msg("Invalid name");
            return;
        }
        // The TUI is the source of truth for uid + workspace identity (same
        // as the local path); the daemon auto-registers the workspace from
        // the worktree it creates. Checkout setup can outlast a control-RPC
        // budget, so the create and attach run off the input thread.
        let section = self.cursor_section_id();
        self.start_remote_create(super::remote_create::RemoteCreateSpec {
            host: host.clone(),
            repo_url: repo_url.to_string(),
            label: label.to_string(),
            slug,
            engine,
            start_branch: start_branch.map(str::to_owned),
            idle_timeout_secs,
            seed_from: seed_from.map(str::to_owned),
            in_place,
            uid: new_session_uid(),
            workspace_id: new_workspace_id(),
            section,
            model: model.map(str::to_owned), effort: effort.map(str::to_owned),
        });
    }

    /// Attach to the active workspace (SSH for cloud, claude for local, bash fallback).
    /// A-R: revive the focused session in place, keeping its uid,
    /// label, task binding, and conversation — the recovery for an
    /// accidental ctrl-c / crashed agent that previously required a full
    /// TUI restart (whose manifest restore is the only other path that
    /// resurrects dead sessions).
    ///
    /// A LIVE session is a forced RESTART: the daemon child is killed
    /// (kill RPC + bounded reap wait, on the `restart.rs` worker), then
    /// the same revive flow runs. The use case is picking up a new
    /// agent binary / model without losing the conversation: the old
    /// process predates the update and only a respawn-resumed replaces it.
    ///
    /// Local sessions re-run the startup-restore primitive for ONE slot
    /// (`spawn_restored_session`): re-attach if the daemon still holds the
    /// uid live (the TUI merely lost its stream), else re-spawn at the
    /// SAME uid with the transcript resumed (claude `--resume` / codex
    /// `resume`; bash respawns fresh). Remote sessions can't spawn
    /// TUI-side (`guard_local_host_only` — local argv/paths are wrong on
    /// the remote), so they ask the session's host daemon to
    /// `session.revive` (same-uid resumed respawn composed daemon-side)
    /// and then ride the existing deferred-reattach machinery to rebind
    /// the slot once the spawn lands.
    /// Alt+T: move the focused Claude session's conversation to a fresh
    /// transcript at the same session (#24). Owner asked, so the daemon
    /// does it now rather than waiting for an idle point; the session comes
    /// back in place.
    /// Alt+T: ask before moving the focused Claude session to a fresh
    /// transcript (it restarts in place), naming the session and its size.
    pub(super) fn rotate_active_session(&mut self) {
        let Cursor::Session(wi, si) = self.cursor.clone() else {
            self.set_status_msg("Focus a Claude or Codex session to rotate its transcript");
            return;
        };
        let Some(ts) = self.workspaces.get(wi).and_then(|w| w.sessions.get(si)) else { return };
        if !matches!(ts.session_type.as_str(), "claude" | "codex") {
            self.set_status_msg("Only Claude and Codex sessions rotate their transcript");
            return;
        }
        if ts.session.exited {
            self.set_status_msg("The session is not running; A-R revives it");
            return;
        }
        let size = self
            .transcript_bytes(ts)
            .map(super::agent_state::short_size)
            .unwrap_or_else(|| "size unknown".into());
        let prompt = format!(
            "Rotate '{}' ({size} transcript) now? It restarts in place, continuing from its latest \
             compaction in a fresh transcript. [y/N]",
            sanitize_for_display(&ts.label)
        );
        self.input_mode = InputMode::Confirm { prompt, action: ConfirmAction::RotateTranscript { uid: ts.uid.clone(), host: ts.host_id.clone() } };
    }

    /// The confirmed Alt+T: a forced rotation (the idle and Owner-quiet waits
    /// are skipped; anything in flight still refuses).
    pub(super) fn rotate_session(&mut self, host: &cm_daemon::host_id::HostId, uid: &str) {
        let Some(ts) = self.workspaces.iter().flat_map(|w| w.sessions.iter()).find(|s| s.uid == uid && &s.host_id == host) else {
            self.set_status_msg("Session no longer in the sidebar");
            return;
        };
        let (uid, host) = (ts.uid.clone(), ts.host_id.clone());
        let socket = match self.host_pool.for_host(&host).ok().and_then(|h| h.socket_path()) {
            Some(socket) => socket,
            None => {
                self.set_status_msg(&format!("Host `{}` not reachable", host.as_str()));
                return;
            }
        };
        let token = self.host_pool.operator_token_for(&host);
        self.set_status_msg("Moving the conversation to a fresh transcript…");
        self.run_in_background(Some(format!("rotate:{uid}")), move || {
            let result = crate::client_session::rpc_rotate_transcript(&socket, &token, &uid, true);
            Box::new(move |app: &mut App| match result {
                Ok(v) if v["armed"] == true => app.set_status_msg(&format!(
                    "Rotation armed: it starts as soon as the current turn ends ({}); new messages wait for it",
                    v["deferred"].as_str().unwrap_or("busy")
                )),
                Ok(v) => {
                    let from = v.pointer("/rotation/from_bytes").and_then(|b| b.as_u64()).unwrap_or(0);
                    app.set_status_msg(&format!(
                        "Rotating ({} transcript); the session restarts in place and says so in its first message",
                        super::agent_state::short_size(from)
                    ));
                }
                // #114: a rotation already running is progress, not an error.
                Err(e) if e.to_string().contains(super::restart::ROTATION_BUSY) => app.set_status_msg(&format!(
                    "Already rotating: {}",
                    super::restart::rotation_progress(&e.to_string())
                )),
                Err(e) => app.set_status_msg(&format!("Rotation refused: {e}")),
            })
        });
    }

    /// Alt+t cancels a queued rotation without interrupting an active one.
    pub(super) fn cancel_active_rotation(&mut self) {
        let Cursor::Session(wi, si) = self.cursor.clone() else {
            self.set_status_msg("Focus a session to cancel its queued rotation");
            return;
        };
        let Some(ts) = self.workspaces.get(wi).and_then(|w| w.sessions.get(si)) else { return };
        let uid = ts.uid.clone();
        let host = ts.host_id.clone();
        let Some(socket) = self.host_pool.for_host(&host).ok().and_then(|h| h.socket_path()) else {
            self.set_status_msg(&format!("Host `{}` not reachable", host.as_str()));
            return;
        };
        let token = self.host_pool.operator_token_for(&host);
        self.run_in_background(Some(format!("rotation-cancel:{uid}")), move || {
            let result = crate::client_session::rpc_cancel_rotation(&socket, &token, &uid);
            Box::new(move |app: &mut App| match result {
                Ok(v) if v["in_progress"] == true => app.set_status_msg("Queued rotation cancelled; the active rotation continues"),
                Ok(v) if v["cancelled"] == true => app.set_status_msg("Queued rotation cancelled"),
                Ok(_) => app.set_status_msg("No queued rotation"),
                Err(e) => app.set_status_msg(&format!("Rotation cancellation failed: {e}")),
            })
        });
    }

    pub(super) fn revive_active_session(&mut self) {
        let (wi, si) = match self.cursor.clone() {
            Cursor::Session(wi, si) => (wi, si),
            Cursor::Workspace(wi)
                if self
                    .workspaces
                    .get(wi)
                    .is_some_and(|w| w.sessions.len() == 1) =>
            {
                (wi, 0)
            }
            _ => {
                self.set_status_msg("Focus a session to revive");
                return;
            }
        };
        let Some(ws) = self.workspaces.get(wi) else { return };
        let Some(ts) = ws.sessions.get(si) else { return };
        if ts.workflow_run_id.is_some() {
            self.set_status_msg(
                "Workflow participant — the workflow owns its lifecycle (A-U resumes the run)",
            );
            return;
        }
        if ts.continuous_task_id.is_some() {
            self.set_status_msg(
                "Continuous session — the scheduler owns its respawn (supervision / trigger)",
            );
            return;
        }
        // A rotation or handoff stopped it: the row only looks live (it is
        // waiting for the respawn), so revive rather than kill, and let the
        // daemon decide. It refuses while CM is still bringing the session
        // back (the row then keeps waiting) and revives one the rotation or
        // handoff left down.
        let in_respawn_gap = self.respawning.remove(&session_key(&ts.host_id, &ts.uid)).is_some();
        if ws.worktree_path.is_none() {
            self.set_status_msg("Workspace has no worktree path — can't revive");
            return;
        }
        // A LIVE session is a forced restart: kill the daemon child and wait
        // for the reaper to clear the uid, then revive. A remote revive is an
        // RPC too. Both run on a worker (`restart.rs`), never this input
        // thread: over a slow link they took minutes and froze every pane.
        let was_live = !ts.session.exited && !in_respawn_gap;
        if in_respawn_gap {
            let uid = ts.uid.clone();
            let host = ts.host_id.clone();
            self.pending_remote_reattach.retain(|p| p.entry.uid != uid || p.entry.host_id != host);
            self.attaching.remove(&session_key(&host, &uid));
        }
        if was_live || ts.host_id != cm_daemon::host_id::HostId::local()
            || matches!(ts.session_type.as_str(), "claude" | "claude-code" | "antigravity") {
            self.start_restart(wi, si, was_live);
            return;
        }
        self.respawn_local_session(wi, si, false);
    }

    /// Local A-R: one-slot rerun of the startup restore. `was_live` means
    /// the restart worker already killed the old child.
    pub(super) fn respawn_local_session(&mut self, wi: usize, si: usize, was_live: bool) {
        let ws = &self.workspaces[wi];
        let ts = &ws.sessions[si];
        let mut entry = ts.to_manifest_entry();
        entry.last_exit = None;
        let (cols, rows) = self.last_term_size;
        // Live-uid probe decides attach-vs-spawn, exactly like startup
        // restore. An unreachable daemon yields an empty set → the spawn
        // path, whose own RPC then surfaces the real error.
        let live_uids = self
            .host_pool
            .for_host(&cm_daemon::host_id::HostId::local())
            .ok()
            .and_then(|h| h.socket_path())
            .and_then(|socket| {
                crate::client_session::rpc_list_session_uids(
                    &socket,
                    crate::daemon_launch::operator_token(),
                )
                .ok()
            })
            .unwrap_or_default();
        let spawned = {
            let ws = &self.workspaces[wi];
            self.spawn_restored_session(&entry, ws, (cols, rows), &live_uids)
        };
        match spawned {
            Some((mut fresh, outcome)) => {
                self.revive_failed.remove(&session_key(&fresh.host_id, &fresh.uid));
                // Same post-swap kick as the workflow respawn path: force
                // the daemon PTY to the pane size so the pane repaints.
                fresh.session.resize(cols, rows);
                self.workspaces[wi].sessions[si] = fresh;
                self.save_session_manifest();
                self.set_status_msg(match (was_live, outcome) {
                    (true, _) => {
                        "Session restarted — respawned with its conversation resumed"
                    }
                    (false, RestoreOutcome::Attached) => {
                        "Session revived — reattached to the still-live daemon session"
                    }
                    (false, RestoreOutcome::Spawned) => {
                        "Session revived — respawned with its conversation resumed"
                    }
                });
            }
            None => {
                let ts = &self.workspaces[wi].sessions[si];
                let (host, uid) = (ts.host_id.clone(), ts.uid.clone());
                self.note_revive_failure(&host, &uid, "could not respawn the session (details in the TUI log)");
            }
        }
    }

    /// A failed A-R keeps its row: exit prunes skip it, the row shows
    /// `✗ revive failed`, and the error stays in the status line. Pre-fix a
    /// forced restart whose revive failed (its worktree had been deleted)
    /// lost the row to the next exit prune and the error to a transient
    /// status line Owner never saw (2026-10-08).
    pub(super) fn note_revive_failure(&mut self, host: &cm_daemon::host_id::HostId, uid: &str, error: &str) {
        eprintln!("cm-tui: revive of {uid} failed: {error}");
        self.revive_failed.insert(session_key(host, uid), error.to_owned());
        self.set_status_msg(&format!("Revive failed: {error} — the row is kept; fix and press A-R again"));
        self.needs_redraw = true;
    }

    pub(super) fn attach_active(&mut self) {
        let wi = match self.active_workspace_index() {
            Some(wi) => wi,
            None => return,
        };
        let (cols, rows) = self.last_term_size;

        {
            let ws = &self.workspaces[wi];
            if !ws.sessions.is_empty() {
                self.set_status_msg("Workspace already has sessions");
                return;
            }
        }

        // Host comes from the WORKSPACE (global-host removal). attach_active
        // runs on an EMPTY workspace, so for a REMOTE workspace A-a means
        // "reconnect the daemon-owned remote session", NOT "spawn a fresh
        // local one": the worktree is a path on the remote host that doesn't
        // exist locally, so a local spawn would land claude in $HOME and
        // orphan the real session (the reported bug). Re-arm the
        // deferred-reattach worklist (picking up any entry stranded in
        // `skipped_manifest_entries`) and let `drain_deferred_remote_reattach`
        // resolve it — it reattaches if the session is still alive on the
        // daemon, or the row stays a ghost (close with A-w) if it ended.
        let spawn_host = self.workspaces[wi].host_id.clone();
        if spawn_host != crate::hosts::HostId::local() {
            let ws_id = self.workspaces[wi].id.clone();
            let n = self.rearm_remote_reattach_for_workspace(&ws_id);
            if n > 0 {
                self.set_status_msg(&format!(
                    "Reconnecting remote session on `{}`…",
                    spawn_host,
                ));
            } else {
                self.set_status_msg(&format!(
                    "Nothing to reconnect on `{}` — the remote session ended; A-w to close this row",
                    spawn_host,
                ));
            }
            return;
        }

        let ws = &self.workspaces[wi];
        if ws.is_cloud && ws.worker_vm.is_none() {
            self.set_status_msg("Waiting for cloud VM assignment...");
            return;
        }

        // Borrow `ws` only for the snapshots needed below the
        // dispatch — `try_spawn_via_daemon` reborrows `self`.
        let worker_vm = ws.worker_vm.clone().filter(|s| !s.is_empty());
        let worker_zone = ws.worker_zone.clone();
        let worktree_path = ws.worktree_path.clone();
        let workspace_id = ws.id.clone();

        let ts = if let Some(vm) = worker_vm {
            let zone = worker_zone
                .unwrap_or_else(|| self.config.gcp_zone.clone());
            let args = vec![
                "compute".to_string(),
                "ssh".to_string(),
                vm,
                format!("--zone={}", zone),
                format!("--project={}", self.config.gcp_project),
                "--".to_string(),
                "-t".to_string(),
                "TERM=xterm-256color sudo su - worker -c 'tmux attach -t claude'".to_string(),
            ];
            Session::new("gcloud", &args, cols, rows, None, Default::default(), None)
                .ok()
                .map(|s| make_simple_session("ssh", "bash", s, None))
        } else if let Some(wt) = worktree_path {
            // migrate-tui-local Issue C: the local-agent branch
            // sends the workspace's local-filesystem worktree
            // (and per-session MCP config under `~/.cm/mcp/...`)
            // to the daemon. `spawn_host` is already proven `local`
            // by the remote early-return above, so this guard is now
            // defensive (a future caller that reaches here with a
            // non-local host still fail-fasts rather than mistagging
            // a session). The cloud-VM branch above and the
            // bash-fallback below don't talk to the daemon.
            if let Err(e) = guard_local_host_only(&spawn_host, "A-a attach-active") {
                self.set_status_msg(&format!("{}", e));
                None
            } else {
                let session_uid = new_session_uid();
                let engine = LaunchEngine::default();
                let session_type = engine.as_session_type();
                let pending = match engine {
                    LaunchEngine::Claude => Self::list_jsonl_files(&wt),
                    LaunchEngine::Codex => Self::list_codex_sessions(&wt),
                    LaunchEngine::Antigravity => return,
                };
                match self.try_spawn_via_daemon(
                    &session_uid,
                    &workspace_id,
                    &wt,
                    session_type,
                    session_type,
                    None,
                    cols,
                    rows,
                    None,
                    None,
                    None,
                    &spawn_host,
                    // attach_active is a fresh spawn — post-spawn
                    // detector will discover the transcript path.
                    None,
                    true, // fresh attach-active agent spawn
                    false, // global_perms
                    None,
                    None,
                    None,
                ) {
                    Some(Ok(s)) => Some(make_simple_session_with_uid(
                        session_uid,
                        session_type,
                        session_type,
                        s,
                        Some(pending),
                    )),
                    Some(Err(e)) => {
                        self.set_status_msg(&format!("Attach (daemon spawn): {}", e));
                        None
                    }
                    None => {
                        self.set_status_msg(&format!(
                            "Internal: try_spawn_via_daemon returned None for '{session_type}'",
                        ));
                        None
                    }
                }
            }
        } else {
            // No worktree + no VM: bash-only fallback for orphan
            // workspaces. Stays local because the daemon needs a
            // worktree-bound workspace to auto-register on
            // start_session.
            Session::new("/bin/bash", &[], cols, rows, None, Default::default(), None)
                .ok()
                .map(|s| make_simple_session("bash", "bash", s, None))
        };

        if let Some(ts) = ts {
            // 10e-d: release any stale cap-kill de-dup entry for
            // this uid before publishing the new session into the
            // workspace. In production `new_session_uid` is
            // monotonic so the set never holds this uid yet — this
            // is defensive and exists for test paths that reuse
            // uids (and to keep the spawn-path contract explicit:
            // "fresh session → fresh toast window").
            self.clear_cap_kill_toast_state(&ts.uid);
            let si = self.workspaces[wi].sessions.len();
            self.workspaces[wi].sessions.push(ts);
            self.cursor = Cursor::Session(wi, si);
        }
    }

    /// `A-w` in the planning panel: attach a live, READ-ONLY terminal
    /// view of a cloud backtest's worker tmux, rendered like any other
    /// CM session. Spawns a LOCAL `gcloud compute ssh …` session (the
    /// operator's laptop gcloud auth reaches the backtest project) that
    /// runs `tmux attach -r -t backtest` on the worker VM.
    ///
    /// Graceful cases:
    ///   - non-backtest task → status message, no spawn.
    ///   - backtest not yet dispatched (no `worker_vm`) → status
    ///     message, no spawn.
    ///   - VM already gone → the `gcloud ssh` child fails and the
    ///     session exits cleanly (surfaced as a normal exited session),
    ///     no zombie.
    pub(super) fn watch_backtest(
        &mut self,
        task_id: &str,
        kind: &str,
        worker_vm: Option<String>,
        vm_project: Option<String>,
        vm_zone: Option<String>,
        title: &str,
    ) {
        if kind != "backtest" {
            self.set_status_msg(&format!(
                "A-w watches cloud backtest runs — '{}' is kind={}",
                title, kind
            ));
            return;
        }
        let vm = match worker_vm.filter(|s| !s.is_empty()) {
            Some(vm) => vm,
            None => {
                self.set_status_msg(
                    "Backtest not dispatched yet — no worker VM assigned. Retry once it's running.",
                );
                return;
            }
        };
        // metadata.vm.project is authoritative: backtest VMs run in a
        // DIFFERENT GCP project than the CM default (config.gcp_project),
        // so falling back to the config default is a last-resort guard,
        // not the expected path.
        let project = vm_project
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.config.gcp_project.clone());
        let zone = vm_zone
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.config.gcp_zone.clone());

        let args = backtest_watch_ssh_args(&vm, &project, &zone, backtest_watch_use_iap());
        let (cols, rows) = self.last_term_size;
        let session = match Session::new(
            "gcloud",
            &args,
            cols,
            rows,
            None,
            Default::default(),
            None,
        ) {
            Ok(s) => s,
            Err(e) => {
                self.set_status_msg(&format!("watch backtest: spawn failed: {}", e));
                return;
            }
        };
        let mut ts = make_simple_session(&format!("watch {}", title), "bash", session, None);
        ts.task_id = Some(task_id.to_string());

        // Home the watch session in the backtest task's own cloud
        // workspace (auto-provisioned during reconcile once worker_vm
        // lands). Fall back to matching by VM, then to provisioning a
        // minimal cloud workspace so the session always has a sidebar
        // row.
        let ws_idx = self
            .tasks
            .iter()
            .find(|t| t.task_id.as_deref() == Some(task_id))
            .and_then(|t| t.workspace_id.clone())
            .and_then(|wid| resolve_workspace_by_id(&self.workspaces, &wid))
            .or_else(|| {
                self.workspaces
                    .iter()
                    .position(|w| w.is_cloud && w.worker_vm.as_deref() == Some(vm.as_str()))
            });
        let ws_idx = match ws_idx {
            Some(i) => i,
            None => {
                let ws = Workspace {
                    org: None,
                    color: None,
                    pinned: false,
                    id: new_workspace_id(),
                    name: title.to_string(),
                    is_closed: false,
                    is_cloud: true,
                    repo_url: None,
                    worktree_path: None,
                    main_repo_path: None,
                    worker_vm: Some(vm.clone()),
                    worker_zone: Some(zone.clone()),
                    host_id: cm_daemon::host_id::HostId::local(),
                    sessions: vec![],
                    tombstones: Vec::new(),
                };
                self.workspaces.push(ws);
                self.workspaces.len() - 1
            }
        };

        self.clear_cap_kill_toast_state(&ts.uid);
        let si = self.workspaces[ws_idx].sessions.len();
        self.workspaces[ws_idx].sessions.push(ts);
        self.cursor = Cursor::Session(ws_idx, si);
        self.view_mode = ViewMode::Sessions;
        self.set_status_msg(&format!("Watching backtest {} (read-only) on {}", title, vm));
    }

    /// Spawn a session on an existing workspace by type ("claude" / "codex" / "bash").
    /// If `task_id` is Some, the new session is tagged with that task (it
    /// shows under its workspace like any other session).
    pub(super) fn spawn_session_on_workspace(
        &mut self,
        workspace_id: &str,
        session_type: &str,
        task_id: Option<String>,
        seed_from: Option<&str>,
        resume_from: Option<&str>,
        // The form's Model field; `None` = task default, else engine default.
        model: Option<&str>,
        effort: Option<&str>,
    ) {
        // Host is a property of the WORKSPACE, not the global active_host
        // (which only seeds NEW workspaces). The spawn host is resolved and
        // guarded from the target workspace below, once ws_index is known.
        // Resolve workspace_id → current index. If the workspace
        // disappeared while the form was open (delete, reconcile drop,
        // etc.), bail cleanly rather than spawning into an unrelated
        // workspace at whatever happens to sit at the stale index now.
        let ws_index = match resolve_workspace_by_id(&self.workspaces, workspace_id) {
            Some(i) => i,
            None => {
                self.set_status_msg(
                    "Workspace no longer exists — session not started",
                );
                return;
            }
        };
        if self.workspaces[ws_index].is_cloud && self.workspaces[ws_index].worker_vm.is_none() {
            self.set_status_msg("Waiting for cloud VM assignment...");
            return;
        }

        let (cols, rows) = self.last_term_size;

        // Cloud workspace + bash session type → SSH into the VM.
        if let Some(vm) = self.workspaces[ws_index].worker_vm.clone().filter(|s| !s.is_empty()) {
            if session_type == "bash" {
                let zone = self.workspaces[ws_index]
                    .worker_zone
                    .clone()
                    .unwrap_or_else(|| self.config.gcp_zone.clone());
                let si = self.workspaces[ws_index].sessions.len();
                let tmux_name = format!("bash-{}", si);
                let args = vec![
                    "compute".to_string(),
                    "ssh".to_string(),
                    vm,
                    format!("--zone={}", zone),
                    format!("--project={}", self.config.gcp_project),
                    "--".to_string(),
                    "-t".to_string(),
                    format!(
                        "TERM=xterm-256color sudo su - worker -c 'cd /workspace && tmux new-session -As {}'",
                        tmux_name
                    ),
                ];
                match Session::new("gcloud", &args, cols, rows, None, Default::default(), None) {
                    Ok(s) => {
                        let mut ts = make_simple_session(&tmux_name, "bash", s, None);
                        ts.task_id = task_id.clone();
                        let si = self.workspaces[ws_index].sessions.len();
                        self.workspaces[ws_index].sessions.push(ts);
                        self.cursor = Cursor::Session(ws_index, si);
                        self.save_session_manifest();
                        self.set_status_msg("Started SSH bash session");
                    }
                    Err(e) => self.set_status_msg(&format!("Spawn: {}", e)),
                }
                return;
            }
        }

        // The new session runs on the workspace's host (its worktree lives
        // there) — inherit from an existing session, else local. NOT the
        // global active_host (which only seeds NEW workspaces). Remote spawns
        // from the TUI aren't supported yet (doc/remote-session-execution.md);
        // guard with a clear message rather than mistag/misroute.
        let spawn_host = self.workspaces[ws_index].sessions.first().map(|session| session.host_id.clone()).unwrap_or_else(|| self.workspaces[ws_index].host_id.clone());
        // Let the owning daemon resolve any inherited task setting, even for
        // a local workspace: the viewer's task snapshot may be incomplete.
        if spawn_host != crate::hosts::HostId::local() || resume_from.is_some() || session_type == "antigravity"
            || (task_id.is_some() && (model.is_none() || effort.is_none()))
        {
            self.add_remote_session(
                &spawn_host,
                ws_index,
                session_type,
                task_id,
                seed_from,
                resume_from,
                model, effort,
            );
            return;
        }
        let wt = self.workspaces[ws_index].worktree_path.clone();

        // Clone the seed snapshot BEFORE computing the baseline (Codex)
        // or building args (both engines). For Codex, the cloned seed
        // file must be in the baseline so the post-spawn detector picks
        // the new rollout id rather than rebinding to the seed file.
        let cloned: Option<agent_memory::ClonedSession> =
            match (seed_from, session_type, wt.as_ref()) {
                (Some(name), "claude", Some(p)) => {
                    match self.clone_snapshot_for_spawn(name, Engine::ClaudeCode, p) {
                        Some(c) => Some(c),
                        None => return,
                    }
                }
                (Some(name), "codex", Some(p)) => {
                    match self.clone_snapshot_for_spawn(name, Engine::Codex, p) {
                        Some(c) => Some(c),
                        None => return,
                    }
                }
                (Some(_), _, _) => {
                    // Bash or no worktree — seed_from is meaningless.
                    // The form prevents this combination but defend
                    // against it.
                    self.set_status_msg(
                        "Snapshots only apply to claude / codex sessions",
                    );
                    return;
                }
                (None, _, _) => None,
            };

        // For Claude with a clone, the JSONL is already on disk and
        // --resume keeps writing to it, so pending_jsonl_files = None
        // (detector path isn't used). For Codex, baseline is taken AFTER
        // the clone so the seed file is excluded and the detector picks
        // the freshly-minted rollout id post-resume.
        // proper-resume: a picked transcript rides the SAME plumbing a
        // cloned snapshot does — `--resume <id>` / `codex resume <id>`
        // at spawn, the claude row bound to the id from construction
        // (claude appends to the same file), codex rebound by the
        // detector to the fresh rollout the resume mints. A seed wins
        // when both are set (the form makes them mutually exclusive).
        let resume_id: Option<String> = cloned
            .as_ref()
            .map(|c| c.transcript_id.clone())
            .or_else(|| match session_type {
                "claude" | "codex" => resume_from.map(str::to_string),
                _ => None,
            });
        let pending = match (session_type, resume_id.is_some()) {
            ("claude", true) => None,
            ("claude", false) => wt.as_ref().map(|p| Self::list_jsonl_files(p)),
            ("codex", _) => wt.as_ref().map(|p| Self::list_codex_sessions(p)),
            _ => None,
        };
        // Pre-generate uid so MCP env carries the same CM_TUI_SESSION_ID
        // the TerminalSession will hold. Sessions added on a workspace
        // are taskless from MCP's POV (they inherit a task_id below for
        // sidebar grouping but no workflow context).
        let session_uid_pre = new_session_uid();
        let cloned_transcript_id = resume_id;
        // migrate-tui-local: A-s spawns route through the daemon
        // for all three engines (claude / codex / bash). Workspaces
        // here always have a worktree (the cloud / VM branch above
        // already early-returned), so the `wt.is_none()` arm
        // surfaces a developer-visible error rather than fall back
        // to local PTY spawn.
        let workspace_id = self.workspaces[ws_index].id.clone();
        let Some(wt_path) = wt.as_deref() else {
            if let Some(c) = cloned.as_ref() {
                Self::cleanup_failed_clone(c);
            }
            self.set_status_msg(
                "A-s spawn: workspace has no worktree — daemon spawn requires one",
            );
            return;
        };
        // migrate-tui-local Issue 3: seeded Claude A-s spawns
        // know the transcript_id (cloned id) at construction;
        // hand its deterministic path to the daemon so
        // resolve_authorized_session resolves immediately. The
        // codex seed produces a fresh rollout id post-resume —
        // pre_spawn_transcript_path correctly returns None for
        // codex, so the post-spawn detector continues to
        // handle that case.
        let pre_spawn_transcript = cloned_transcript_id.as_deref().and_then(|sid| {
            pre_spawn_transcript_path(session_type, wt_path, sid)
        });
        let result: anyhow::Result<Session> = match self.try_spawn_via_daemon(
            &session_uid_pre,
            &workspace_id,
            wt_path,
            session_type,
            session_type,
            cloned_transcript_id.as_deref(),
            cols,
            rows,
            // Sub-2a Finding #1: A-s spawns a session under
            // an existing task — pass the task_id through
            // so the daemon's DaemonSession.task_id is
            // populated at spawn time, not left None.
            task_id.as_deref(),
            // A-s spawns a session under an existing task,
            // but workflow membership is decided later (when
            // the user runs A-f on it). No workflow context
            // at spawn time.
            None,
            None,
            &spawn_host,
            pre_spawn_transcript.as_deref(),
            true, // fresh A-s agent spawn, including a seeded clone
            false, // global_perms
            model,
            effort,
            None,
        ) {
            Some(Ok(s)) => Ok(s),
            Some(Err(e)) => {
                if let Some(c) = cloned.as_ref() {
                    Self::cleanup_failed_clone(c);
                }
                self.set_status_msg(&format!(
                    "Daemon spawn failed: {}",
                    e
                ));
                return;
            }
            None => {
                if let Some(c) = cloned.as_ref() {
                    Self::cleanup_failed_clone(c);
                }
                self.set_status_msg(&format!(
                    "Unsupported session_type '{}' for daemon spawn",
                    session_type
                ));
                return;
            }
        };
        match result {
            Ok(s) => {
                // Use the same uid we baked into MCP env for claude/codex.
                // bash sessions don't have MCP config and the uid is just
                // for sidebar tracking — but we still use the pre-gen one
                // for consistency.
                let mut ts = make_simple_session_with_uid(
                    session_uid_pre,
                    session_type,
                    session_type,
                    s,
                    pending,
                );
                ts.task_id = task_id;
                ts.seeded_from_snapshot = seed_from.map(str::to_string);
                // The new session inherits the WORKSPACE's host (the worktree
                // lives there) — the same value the spawn dialed against —
                // NOT the global active_host (which only seeds new workspaces).
                ts.host_id = spawn_host.clone();
                // Engine-asymmetric transcript_id wiring — see
                // `ClonedSession` rustdoc. For Claude the cloned id IS
                // the live transcript id; for Codex it's a seed-file id
                // and the live id is filled in by detection.
                if session_type == "claude" {
                    ts.transcript_id = cloned_transcript_id;
                }
                let si = self.workspaces[ws_index].sessions.len();
                self.workspaces[ws_index].sessions.push(ts);
                // Sub-2b-1 review-r#2 #3: same as
                // `create_local_session` — seeded Claude
                // sessions know their transcript_id at
                // construction (cloned id), so push to the
                // daemon now. The discovery loop's
                // `initial_bind` arm won't fire because
                // transcript_id is already Some. Codex's id is
                // a seed-file id; the discovery loop's
                // codex_resume_rebind window catches that and
                // pushes when the actual rollout file appears.
                if let Some(ws) = self.workspaces.get(ws_index) {
                    if let Some(ts) = ws.sessions.get(si) {
                        Self::push_transcript_path_to_daemon_if_attached(&self.host_pool, ts, ws);
                    }
                }
                self.cursor = Cursor::Session(ws_index, si);
                self.save_session_manifest();
                match (resume_from, seed_from) {
                    (Some(id), None) => self.set_status_msg(&format!(
                        "Started {} session resumed from {}",
                        session_type,
                        transcripts::short_id(id),
                    )),
                    _ => self.set_status_msg(&format!("Started {} session", session_type)),
                }
            }
            Err(e) => {
                if let Some(c) = cloned.as_ref() {
                    Self::cleanup_failed_clone(c);
                }
                self.set_status_msg(&format!("Spawn: {}", e));
            }
        }
    }

    /// Phase 3 (remote-session-execution): A-s on a REMOTE-hosted workspace.
    /// Adds another session to the workspace's EXISTING remote worktree via
    /// the daemon's `add_session` RPC (no `repo_url`/`slug`/`start_branch` —
    /// the daemon looks up the workspace's worktree), then attaches over the
    /// host's socket and builds a `TerminalSession` pinned to that host.
    ///
    /// Snapshot seeding and transcript resumes use files on this host.
    pub(super) fn add_remote_session(
        &mut self,
        host: &cm_daemon::host_id::HostId,
        ws_index: usize,
        session_type: &str,
        task_id: Option<String>,
        seed_from: Option<&str>,
        resume_from: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
    ) {
        // An unconfigured host fails now. Warming its tunnel, the add RPC
        // and the attach run on a worker (`restart.rs`): over a slow link
        // they held keyboard input to every pane.
        if let Err(e) = self.host_pool.for_host(host) {
            self.set_status_msg(&format!("Remote host `{}` not reachable ({e})", host.as_str()));
            return;
        }
        let (cols, rows) = self.last_term_size;
        self.start_remote_add(super::restart::RemoteAdd {
            host: host.clone(),
            workspace_id: self.workspaces[ws_index].id.clone(),
            uid: new_session_uid(),
            session_type: session_type.to_owned(),
            task_id,
            seed_from: seed_from.map(str::to_owned),
            resume_from: resume_from.map(str::to_owned),
            model: model.map(str::to_owned), effort: effort.map(str::to_owned),
            cols,
            rows,
        });
    }

    /// The UI-thread half of remote A-s: bind the attached session (or
    /// queue the reattach of a resumed one) into its workspace.
    pub(super) fn finish_remote_add(
        &mut self,
        job: super::restart::RemoteAdd,
        res: crate::client_session::AddSessionResult,
        restored_entry: Option<cm_daemon::manifest::ManifestEntry>,
        session: Result<Session, String>,
    ) {
        let host = &job.host;
        let session_type = job.session_type.as_str();
        // The original identity may belong to another workspace/task. A picker
        // selection must not reparent it to the row that opened the dialog.
        let workspace_id = res.workspace_id.clone().unwrap_or_else(|| job.workspace_id.clone());
        let ws_index = match self.workspaces.iter().position(|w| w.id == workspace_id && w.host_id == *host) {
            Some(i) => i,
            None => {
                let i = self.workspaces.len();
                let path = PathBuf::from(&res.worktree_path);
                self.workspaces.push(Workspace {
                    org: None,
                    id: workspace_id.clone(),
                    name: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| workspace_id.clone()),
                    worktree_path: Some(path), host_id: host.clone(),
                    is_closed: false, is_cloud: false, repo_url: None, main_repo_path: None,
                    worker_vm: None, worker_zone: None, color: None, pinned: false,
                    sessions: vec![], tombstones: vec![],
                });
                i
            }
        };
        let session = match session {
            Ok(s) => s,
            Err(e) => {
                // Only a resume reaches here: the worker kills a fresh
                // session whose attach failed.
                self.set_status_msg(&format!("Session resumed; attach will retry: {}", e));
                if let Some(entry) = restored_entry {
                    self.forget_reconnect_state_for_host(&entry.host_id, &entry.uid);
                    self.pending_remote_reattach.push(super::remote::PendingRemoteReattach::new(workspace_id.clone(), entry.clone()));
                    self.skipped_manifest_entries.entry(workspace_id.clone()).or_default().push(entry);
                    self.workspaces[ws_index].is_closed = false;
                }
                self.save_session_manifest();
                return;
            }
        };
        let task_id = restored_entry.as_ref().map(|e| e.task_id.clone()).unwrap_or(job.task_id.clone());
        let ts = if let Some(entry) = restored_entry {
            Self::build_remote_terminal_session(&entry, session)
        } else {
            let mut ts = make_simple_session_with_uid(res.session_uid, session_type, session_type, session, None);
            ts.task_id = task_id;
            ts.transcript_id = if session_type == "claude" || job.seed_from.is_none() { res.resume_id } else { None };
            ts.seeded_from_snapshot = job.seed_from.clone();
            ts.host_id = host.clone();
            ts.model = res.model.clone();
            ts.model_source = res.model_source.clone();
            ts.effort = res.effort.clone();
            ts.effort_source = res.effort_source.clone();
            ts
        };
        self.workspaces[ws_index].is_closed = false;
        // Replace any exited row for this UID, including a still-queued attach.
        self.forget_reconnect_state_for_host(&ts.host_id, &ts.uid);
        for ws in &mut self.workspaces {
            ws.sessions.retain(|s| s.uid != ts.uid || s.host_id != *host);
            let workspace_host = ws.host_id.clone();
            ws.tombstones.retain(|t| {
                let tomb_host = t.entry.as_ref().map(|e| &e.host_id).unwrap_or(&workspace_host);
                t.uid != ts.uid || tomb_host != host
            });
        }
        for entries in self.skipped_manifest_entries.values_mut() {
            entries.retain(|e| e.uid != ts.uid || e.host_id != *host);
        }
        let label = ts.label.clone();
        let si = self.workspaces[ws_index].sessions.len();
        self.workspaces[ws_index].sessions.push(ts);
        self.cursor = Cursor::Session(ws_index, si);
        self.save_session_manifest();
        let action = if job.resume_from.is_some() { "Resumed" } else { "Started" };
        self.set_status_msg(&format!("{} {} on `{}`", action, label, host.as_str()));
    }

    /// Mark the task of the cursor's row done via the API: a session's
    /// task, or on a workspace row the workspace's task. Refuses when
    /// several unrelated tasks share the workspace (ambiguous).
    pub(super) fn mark_active_done(&mut self) {
        let task = self.cursor_scope_task_id();
        self.mark_done_in_workspace(task);
    }

    /// [`App::mark_active_done`] for an explicit task of the cursor's
    /// workspace (the A-d cleanup dialog's choice); `None` resolves it
    /// from the workspace's bound tasks.
    pub(super) fn mark_done_in_workspace(&mut self, scoped_tid: Option<String>) {
        self.mark_done_in_workspace_inner(scoped_tid, None);
    }

    pub(super) fn mark_done_in_workspace_confirmed(&mut self, scoped_tid: Option<String>, confirmed: &std::collections::HashSet<SessionKey>) {
        self.mark_done_in_workspace_inner(scoped_tid, Some(confirmed));
    }

    fn mark_done_in_workspace_inner(&mut self, scoped_tid: Option<String>, confirmed: Option<&std::collections::HashSet<SessionKey>>) {
        let Some(wi) = self.active_workspace_index() else {
            return;
        };

        // Task-scoped: mark THAT task done (and close only its sessions).
        // Otherwise fall back to the workspace's single bound task.
        let ws_id = self.workspaces[wi].id.clone();
        let tid = match scoped_tid {
            Some(t) => t,
            None => {
                let bound: Vec<String> = self
                    .tasks
                    .iter()
                    .filter(|t| t.workspace_id.as_deref() == Some(&ws_id))
                    .filter_map(|t| t.task_id.clone())
                    .collect();
                if bound.len() > 1 {
                    self.set_status_msg(
                        "Several tasks share this workspace — A-D on one of their sessions",
                    );
                    return;
                }
                match bound.into_iter().next() {
                    Some(t) => t,
                    None => {
                        // No task — soft-close every session in the
                        // workspace. Tombstone each so the resolver
                        // can still answer `read_session_output`.
                        // Helper persists the manifest internally.
                        self.tombstone_and_remove(wi, |ts| confirmed.is_none_or(|ids| {
                            ts.session_type != "bash" && ts.session_type != "shell"
                                && ts.continuous_task_id.is_none() && ts.workflow_run_id.is_none()
                                && !is_open_assistant_row(ts)
                                && ids.contains(&session_key(&ts.host_id, ts.session.daemon_session_uid.as_deref().unwrap_or(&ts.uid)))
                        }));
                        self.cursor = Cursor::Workspace(wi);
                        self.clamp_cursor();
                        self.set_status_msg("Cleared sessions");
                        return;
                    }
                }
            }
        };

        let mut fields = HashMap::new();
        fields.insert(
            "status".to_string(),
            serde_json::Value::String("done".to_string()),
        );
        self.backend.update_task(tid.clone(), fields);
        self.planning.mark_task_done_by_id(&tid);
        if let Some(task) = self
            .tasks
            .iter_mut()
            .find(|t| t.task_id.as_deref() == Some(&tid))
        {
            task.api_status = TaskStatus::Done;
        }
        // Drop sessions tagged with this task. Other task-scoped and
        // workspace-level sessions in the same workspace stay running.
        // Tombstone each so post-done `read_session_output` keeps working.
        // Helper persists the manifest before returning.
        // A member's assistant is only unassigned, never closed (O5,
        // doc/org-model.md §4.3); read from its row's stamp so the input
        // thread never waits on a daemon.
        let target = tid.clone();
        self.tombstone_and_remove(wi, |ts| {
            ts.task_id.as_deref() == Some(target.as_str()) && !is_open_assistant_row(ts)
                && confirmed.is_none_or(|ids| {
                    ts.session_type != "bash" && ts.session_type != "shell"
                        && ts.continuous_task_id.is_none() && ts.workflow_run_id.is_none()
                        && ids.contains(&session_key(&ts.host_id, ts.session.daemon_session_uid.as_deref().unwrap_or(&ts.uid)))
                })
        });
        // Spent-workspace cleanup is no longer a per-site call here: the
        // task was just marked Done locally, so `is_past_workspace` hides
        // the row immediately, and the `reconcile_tasks` that drops the Done
        // task runs `reap_spent_workspaces` in the same pass — the sweep
        // soft-closes the workspace before the gap between "task dropped"
        // and "workspace unbound" can ever render.
        self.cursor = Cursor::Workspace(wi);
        self.clamp_cursor();
        self.set_status_msg("Marked done");
    }

    /// P1 (Feature 3), hoisted: soft-close every "spent" workspace so none
    /// lingers after its work finishes. Originally this ran as per-site
    /// `maybe_reap_spent_workspace(wi)` calls at two specific teardown sites
    /// (A-D `mark_active_done`, the manifest `Exited`-diff prune) — every
    /// other way a session could end (daemon-side kills seen only as attach
    /// EOF, exits missed while the TUI was down or the tunnel disconnected,
    /// a task flipping terminal AFTER its sessions were already gone, an
    /// adoption whose deferred attach never bound a session) leaked a stray
    /// sidebar row the operator had to close by hand. Now the cleanup is one
    /// condition-driven sweep at the `reconcile_tasks` tail (~5s cadence),
    /// which is the moment fresh task statuses have just landed — so the
    /// task-liveness gates below are never evaluated against stale data.
    ///
    /// Soft-close means `is_closed = true` (same as `close_active_workspace`
    /// / A-W, which remains the manual override), keeping the workspace
    /// hidden via `is_past_workspace`'s `is_closed` branch even after its
    /// Done task is reconciled away. Deliberately NOT a hard delete: the
    /// tombstones (post-done `read_session_output`) and the git worktree are
    /// preserved — only A-x (`delete_active`) force-removes those.
    /// Idempotent and cheap; persists the manifest only when something
    /// actually flipped.
    /// Workspace ids with a session that is merely UNREACHABLE right now —
    /// queued for deferred remote reattach, in-flight on the attach worker,
    /// or preserved as a raw manifest entry for an offline host. Such a
    /// workspace LOOKS sessionless but isn't spent: closing it would also
    /// clear its sessions from the next manifest save (closed workspaces
    /// restore with sessions dropped), turning a down tunnel into data
    /// loss. Shared by the spent sweep and the kill-time marker close.
    fn attach_pending_ws_ids(&self) -> std::collections::HashSet<String> {
        let mut attach_pending: std::collections::HashSet<String> =
            self.skipped_manifest_entries.keys().cloned().collect();
        attach_pending.extend(
            self.pending_remote_reattach
                .iter()
                .map(|p| p.ws_id().to_string()),
        );
        attach_pending
            .extend(self.attaching.values().map(|p| p.ws_id().to_string()));
        attach_pending
    }

    /// Owner rule (2026-11-05): a workspace whose last Claude/Codex session
    /// is gone closes, unless a bash pane in it is running something. An
    /// Owner A-w close of that agent asks first (`ConfirmAction::
    /// CloseAfterLastAgent`); an agent's kill closes it straight away.
    /// Pre-fix a leftover idle bash pane counted as a session and pinned
    /// the workspace on the sidebar indefinitely.
    pub(crate) fn after_agent_gone(&mut self, wi: usize, trigger: LastAgentClose) {
        let Some(ws) = self.workspaces.get(wi) else { return };
        if !self.last_agent_gone(ws) {
            return;
        }
        match trigger {
            LastAgentClose::Owner => {
                if matches!(self.input_mode, InputMode::Normal) {
                    self.input_mode = InputMode::Confirm {
                        prompt: format!(
                            "Close workspace \"{}\" too? Idle bash panes close with it.",
                            ws.name,
                        ),
                        action: ConfirmAction::CloseAfterLastAgent { ws_id: ws.id.clone() },
                    };
                }
            }
            LastAgentClose::AgentKill => {
                let focused = matches!(self.cursor, Cursor::Workspace(c) | Cursor::Session(c, _) if c == wi);
                if !focused && !self.user_reopened.contains(&ws.id) {
                    let id = ws.id.clone();
                    self.check_and_close_workspace(&id, trigger);
                }
            }
        }
    }

    /// No live agent left and nothing that respawns its own sessions:
    /// every row is a bash pane or an exited agent; not pinned, not a cloud
    /// worker, no workflow or continuous session.
    fn last_agent_gone(&self, ws: &Workspace) -> bool {
        !ws.is_closed && !ws.is_cloud && !ws.pinned
            && ws.sessions.iter().all(|ts| {
                ts.workflow_run_id.is_none()
                    && ts.continuous_task_id.is_none()
                    && (ts.session_type == "bash" || ts.session.exited || ts.preserved_last_exit.is_some())
            })
            && !self.tasks.iter().any(|t| t.workspace_id.as_deref() == Some(ws.id.as_str()) && t.is_continuous)
    }

    /// The one-time startup offer behind `bash_sweep_due`: list workspaces
    /// that once had an agent (a closed agent session or a bound task), have
    /// none live now, and still hold bash panes, and ask Owner once to close
    /// them. Each yes goes through `check_and_close_workspace`, so a busy
    /// pane still keeps its workspace.
    pub(crate) fn maybe_offer_bash_only_sweep(&mut self) {
        if !self.bash_sweep_due.is_some_and(|due| Instant::now() >= due)
            || !matches!(self.input_mode, InputMode::Normal)
            || !self.attach_pending_ws_ids().is_empty()
        {
            return;
        }
        self.bash_sweep_due = None;
        let marker = bash_sweep_marker();
        if let Err(e) = std::fs::write(&marker, b"asked\n") {
            eprintln!("cm-tui: bash-only sweep marker {} not written: {e}", marker.display());
        }
        let ws_ids = self.bash_only_workspaces();
        if ws_ids.is_empty() {
            return;
        }
        self.input_mode = InputMode::Confirm {
            prompt: format!(
                "Close {} workspace{} whose agents are gone and that hold only bash panes? \
                 A pane running something keeps its workspace. (Asked once.)",
                ws_ids.len(),
                if ws_ids.len() == 1 { "" } else { "s" },
            ),
            action: ConfirmAction::CloseBashOnlyWorkspaces { ws_ids },
        };
    }

    pub(crate) fn bash_only_workspaces(&self) -> Vec<String> {
        self.workspaces
            .iter()
            .filter(|ws| {
                self.last_agent_gone(ws)
                    && ws.sessions.iter().any(|ts| ts.session_type == "bash" && !ts.session.exited)
                    && (ws.sessions.iter().any(|ts| ts.session_type != "bash")
                        || ws.tombstones.iter().any(|t| t.session_type != "bash")
                        || self.tasks.iter().any(|t| t.workspace_id.as_deref() == Some(ws.id.as_str())))
            })
            .map(|ws| ws.id.clone())
            .collect()
    }

    /// Ask each remaining pane's daemon whether it is busy (off the input
    /// thread), then close in `drain_last_agent_closes`. Every row goes in
    /// the question, agents too, so a row the viewer thinks exited but the
    /// daemon still runs keeps the workspace open.
    pub(crate) fn check_and_close_workspace(&mut self, ws_id: &str, trigger: LastAgentClose) {
        let Some(ws) = self.workspaces.iter().find(|w| w.id == ws_id) else { return };
        let mut by_host: HashMap<crate::hosts::HostId, Vec<String>> = HashMap::new();
        for ts in &ws.sessions {
            if ts.session.exited {
                continue;
            }
            match ts.session.daemon_session_uid.clone() {
                Some(uid) => by_host.entry(ts.host_id.clone()).or_default().push(uid),
                None => {
                    // A viewer-local pane has no daemon to ask: keep it.
                    let verdict = LastAgentVerdict {
                        ws_id: ws_id.to_string(),
                        trigger,
                        checked: Vec::new(),
                        busy: Err(format!("{} is a viewer-local pane", ts.label)),
                    };
                    let _ = self.last_agent_close_tx.send(verdict);
                    return;
                }
            }
        }
        let tx = self.last_agent_close_tx.clone();
        let pool = std::sync::Arc::clone(&self.host_pool);
        let ws_id = ws_id.to_string();
        let ask = move || -> Result<(Vec<SessionKey>, Vec<(SessionKey, String)>), String> {
            let mut checked = Vec::new();
            let mut busy = Vec::new();
            for (host, uids) in by_host {
                let socket = pool.for_host(&host).ok().and_then(|h| h.socket_path())
                    .ok_or_else(|| format!("host {} is not reachable", host.as_str()))?;
                let shells = crate::client_session::rpc_shell_busy(&socket, &pool.operator_token_for(&host), &uids)
                    .map_err(|e| format!("host {}: {e}", host.as_str()))?;
                for uid in uids {
                    let row = shells.get(&uid);
                    // A uid missing from the answer is not known to be idle.
                    if row.and_then(|r| r["busy"].as_bool()).unwrap_or(true) {
                        let command = row.and_then(|r| r["command"].as_str()).unwrap_or("unknown");
                        busy.push((session_key(&host, &uid), command.to_string()));
                    }
                    checked.push(session_key(&host, &uid));
                }
            }
            Ok((checked, busy))
        };
        let spawned = std::thread::Builder::new().name("cm-last-agent-close".into()).spawn({
            let tx = tx.clone();
            let ws_id = ws_id.clone();
            move || {
                let (checked, busy) = match ask() {
                    Ok((c, b)) => (c, Ok(b)),
                    Err(e) => (Vec::new(), Err(e)),
                };
                let _ = tx.send(LastAgentVerdict { ws_id, trigger, checked, busy });
            }
        });
        if spawned.is_err() {
            let _ = tx.send(LastAgentVerdict { ws_id, trigger, checked: Vec::new(), busy: Err("no thread".into()) });
        }
    }

    /// Apply the answers from `check_and_close_workspace`. The workspace is
    /// re-checked: a new agent, a new pane the daemon was not asked about,
    /// or a busy pane keeps it open; Owner hears why when they asked.
    pub(crate) fn drain_last_agent_closes(&mut self) {
        while let Ok(v) = self.last_agent_close_rx.try_recv() {
            let Some(wi) = self.workspaces.iter().position(|w| w.id == v.ws_id) else { continue };
            let ws = &self.workspaces[wi];
            let name = ws.name.clone();
            let unasked = ws.sessions.iter().any(|ts| {
                !ts.session.exited
                    && ts.session.daemon_session_uid.as_ref().is_some_and(|u| !v.checked.contains(&session_key(&ts.host_id, u)))
            });
            let kept = match (&v.busy, self.last_agent_gone(ws), unasked) {
                (Err(e), ..) => Some(format!("couldn't check its bash panes ({e})")),
                (_, false, _) | (_, _, true) => Some("it has a new session".to_string()),
                (Ok(busy), ..) => busy.first().map(|((host, uid), command)| {
                    let label = ws.sessions.iter().find(|ts| &ts.host_id == host && ts.session.daemon_session_uid.as_deref() == Some(uid.as_str()))
                        .map_or(uid.as_str(), |ts| ts.label.as_str());
                    format!("{label} is running {command}")
                }),
            };
            if let Some(why) = kept {
                eprintln!("cm-tui: kept workspace `{name}` open after its last agent went: {why}");
                if v.trigger == LastAgentClose::Owner {
                    self.set_status_msg(&format!("Kept \"{name}\" open: {why}"));
                }
                continue;
            }
            self.tombstone_and_remove(wi, |_| true);
            let ws = &mut self.workspaces[wi];
            ws.is_closed = true;
            self.user_reopened.remove(&v.ws_id);
            self.save_session_manifest();
            self.clamp_cursor();
            self.needs_redraw = true;
            eprintln!("cm-tui: closed workspace `{name}` — its last agent is gone");
            self.set_status_msg(&format!("Closed \"{name}\": its last agent is gone (A-O reopens)"));
        }
    }

    /// Kill-time close for an adoption-created agent workspace: the
    /// moment its LAST agent-spawned session is removed (killed by its
    /// orchestrator, exited, gone on the daemon), soft-close the marker —
    /// don't wait for the ~5s `reap_spent_workspaces` sweep, and don't
    /// let that sweep's task-liveness gate hold it open. A marker exists
    /// only to hold a daemon session the TUI didn't create; once that
    /// session is gone it renders nothing but an empty header (tombstones
    /// aren't rows) while the subtask itself stays on the planning board
    /// and the tombstone still serves `read_session_output`. Pre-fix a
    /// killed perf-triage subtask session left its `agent: PERF-096 …`
    /// header on the sidebar until the subtask flipped Done.
    ///
    /// Scoped by saved adoption provenance (legacy `agent:` names also
    /// qualify). A-e rename claims the workspace and opts out. Never close
    /// pinned or cloud workspaces, a marker that still has a
    /// live row, never one with an attach still pending (see
    /// `attach_pending_ws_ids`). User-created workspaces — including
    /// deliberately empty local ones — are untouched. Returns true when
    /// it closed the marker.
    pub(super) fn close_agent_marker_if_empty(&mut self, wi: usize) -> bool {
        let pending = self.attach_pending_ws_ids();
        let Some(ws) = self.workspaces.get(wi) else {
            return false;
        };
        if !self.agent_workspace_can_close(ws) || pending.contains(ws.id.as_str())
        {
            return false;
        }
        eprintln!(
            "cm-tui: closing agent marker workspace `{}` — its last agent \
             session is gone",
            ws.name,
        );
        self.workspaces[wi].is_closed = true;
        self.save_session_manifest();
        self.clamp_cursor();
        self.needs_redraw = true;
        true
    }

    fn agent_workspace_can_close(&self, ws: &Workspace) -> bool {
        !ws.is_closed && !ws.is_cloud && !ws.pinned && ws.sessions.is_empty()
            && !self.user_reopened.contains(&ws.id)
            && (self.auto_close_workspaces.contains(&ws.id) || ws.name.starts_with("agent: "))
    }

    pub(super) fn reap_spent_workspaces(&mut self) {
        // Attach-pending exemption — see `attach_pending_ws_ids`. Owned
        // strings so the borrow ends before the mutation loop below.
        let attach_pending = self.attach_pending_ws_ids();

        // Focus exemption: never sweep the workspace the operator has the
        // cursor on. An A-O reopen of a spent workspace parks the cursor
        // there while the operator decides what to do (restore tombstones,
        // A-s a fresh session) — without this the next reconcile tick could
        // re-close it out from under them. Costs at most one lingering row,
        // which is reaped as soon as they navigate away.
        let cursor_wi = match &self.cursor {
            Cursor::Workspace(wi) | Cursor::Session(wi, _) => *wi,
            // Not on any workspace — nothing to exempt from the sweep.
            Cursor::Backtest(_) | Cursor::Section(_) | Cursor::Division(_) | Cursor::Org(_) => usize::MAX,
        };

        let mut changed = false;
        for wi in 0..self.workspaces.len() {
            if wi == cursor_wi {
                continue;
            }
            let ws = &self.workspaces[wi];
            if attach_pending.contains(ws.id.as_str()) || self.user_reopened.contains(&ws.id) {
                continue;
            }
            if self.agent_workspace_can_close(ws) || Self::workspace_is_spent(ws, &self.tasks) {
                self.workspaces[wi].is_closed = true;
                changed = true;
            }
        }
        if changed {
            self.save_session_manifest();
            self.clamp_cursor();
            self.needs_redraw = true;
        }
    }

    /// Pure predicate behind [`Self::reap_spent_workspaces`]: true when `ws`
    /// has finished its work and should be hidden. Split out so the decision
    /// is side-effect-free and unit-testable (the mutation + manifest write
    /// live in the caller). Spent ⟺ non-cloud, not already closed, **no
    /// sessions** (a live OR ghost row keeps it open — ghosts are user-owned,
    /// and a dead session under a live task is the leaked-session condition
    /// the operator wants visible), **evidence it was used** (see below), and
    /// **no still-active task** (neither bound by `workspace_id` nor
    /// referenced by a tombstone's `task_id` — continuous tasks exempt from
    /// both edges, being perpetually `running` by design).
    fn workspace_is_spent(ws: &Workspace, tasks: &[TaskEntry]) -> bool {
        if ws.is_cloud || ws.is_closed || ws.pinned || !ws.sessions.is_empty() {
            return false;
        }
        // "It was used" evidence, which excludes a freshly-created empty
        // slot waiting for its first session (A-n, reconcile
        // auto-provision): a tombstone, OR the workspace is an
        // adoption-minted marker (`resolve_adopt_workspace` names them
        // "agent: <label>"). A marker whose deferred attach never bound a
        // session has neither sessions nor tombstones and used to linger as
        // a stray header forever. The prefix is minted only by adoption;
        // renaming a marker via A-e therefore claims it and restores the
        // tombstone requirement.
        if ws.tombstones.is_empty() && !ws.name.starts_with("agent: ") {
            return false;
        }
        // Task-liveness gate, two edges. A task bound to this workspace via
        // `workspace_id` that isn't Done keeps it open (the pre-hoist rule).
        // So does a non-Done task referenced by any tombstone's `task_id` —
        // this covers markers whose TaskEntry never bound to the synthetic
        // workspace id (e.g. a remote worktree path local recovery can't
        // match): their dead session under a still-running task must stay
        // visible, not be swept as litter. `self.tasks` only retains
        // non-terminal tasks (reconcile drops Done ones), so "absent" reads
        // as terminal here.
        //
        // Continuous tasks are exempt from both edges: a continuous
        // orchestrator is perpetually `running` (the scheduler owns it — it
        // never flips Done), so reading its liveness as "work still in
        // flight" pinned every per-run agent marker it ever spawned open
        // forever, accruing one stray "agent: <label>" row per run (the
        // momentum-detective pile-up). Reaping them loses nothing the
        // operator needs: the orchestrator's own workspace stays visible
        // through its live session rows, and the next run never lands in a
        // reaped marker — `resolve_adopt_workspace` mints a fresh open
        // synthetic per unmatched daemon workspace (and a continuous
        // session reuses the workspace holding its predecessor), so a
        // closed marker is permanently out of the adoption paths.
        if tasks.iter().any(|t| {
            t.workspace_id.as_deref() == Some(&ws.id)
                && !matches!(t.api_status, TaskStatus::Done)
                && !t.is_continuous
        }) {
            return false;
        }
        !ws.tombstones
            .iter()
            .filter_map(|tomb| tomb.task_id.as_deref())
            .any(|tid| {
                tasks.iter().any(|t| {
                    t.task_id.as_deref() == Some(tid)
                        && !matches!(t.api_status, TaskStatus::Done)
                        && !t.is_continuous
                })
            })
    }

    /// Delete whatever the cursor resolves to:
    ///   - Cursor::Session on a task-tagged session → delete just that task
    ///     (close its sessions, remove from backend + local TaskEntry). The
    ///     workspace, worktree, and any other tasks / workspace-level
    ///     sessions survive. (The task header that also did this is gone,
    ///     2026-11-05.)
    ///   - Otherwise → delete the whole workspace: close sessions, remove
    ///     worktree + branch, delete any bound tasks from the API.
    pub(super) fn delete_active(&mut self) {
        let Some(wi) = self.active_workspace_index() else {
            return;
        };

        // Task-scoped delete path.
        if let Some(tid) = self.cursor_task_id() {
            // Tombstone-then-drop the task's sessions so the resolver
            // can still answer for them post-delete. Helper persists.
            let target = tid.clone();
            self.tombstone_and_remove(wi, |ts| {
                ts.task_id.as_deref() == Some(target.as_str())
            });
            self.backend.delete_task(tid.clone());
            self.tasks.retain(|t| t.task_id.as_deref() != Some(tid.as_str()));
            self.cursor = Cursor::Workspace(wi);
            self.clamp_cursor();
            self.set_status_msg("Task deleted");
            self.save_session_manifest();
            // Sub-2a Finding #1: task removal — refresh tree.
            self.push_state_to_daemon();
            return;
        }

        let ws_id = self.workspaces[wi].id.clone();
        // In-place workspaces have NO dedicated worktree or branch — their
        // `worktree_path` IS the main repo. Skipping git teardown for them
        // is the whole point of this guard: `git worktree remove` would
        // target the main checkout, and `git branch -D` would delete the
        // repo's live branch (e.g. `main`).
        let in_place = self.workspaces[wi].is_in_place();
        let worktree_path = self.workspaces[wi].worktree_path.clone();
        let main_repo_path = self.workspaces[wi].main_repo_path.clone();
        let bound_task_ids: Vec<String> = self
            .tasks
            .iter()
            .filter(|t| t.workspace_id.as_deref() == Some(&ws_id))
            .filter_map(|t| t.task_id.clone())
            .collect();

        // Determine the branch to delete from any bound task's wip_branch.
        let wip_branch = self
            .tasks
            .iter()
            .find(|t| t.workspace_id.as_deref() == Some(&ws_id))
            .and_then(|t| t.wip_branch.clone());

        // Worktree removal is the gate to the rest of the destructive
        // cleanup. If `git worktree remove` fails, branches and API
        // tasks should NOT get deleted — better to leave the user
        // with a recoverable state (worktree still on disk, branches
        // intact, API rows intact) than to half-cleanup. The status
        // bar shows the git error so the user knows what's wrong.
        //
        // In-place workspaces skip this entirely: there's no worktree to
        // remove (it's the main repo). The rest of the cleanup (API task
        // deletion, session kills, row removal) still runs unconditionally
        // below — we just never touch git.
        if !in_place {
            if let (Some(ref wt), Some(ref repo)) = (&worktree_path, &main_repo_path) {
                if let Err(e) = worktree::remove_worktree(repo, wt) {
                    self.set_status_msg(&format!(
                        "Workspace delete aborted: git worktree remove failed: {}",
                        e
                    ));
                    return;
                }
            }
        }
        // Branch deletion: skipped for in-place. An in-place task's
        // `wip_branch` is the repo's real current branch (e.g. `main`),
        // not a `cm/<slug>` throwaway — deleting it would be catastrophic.
        if !in_place {
            if let (Some(ref branch), Some(ref repo)) = (&wip_branch, &main_repo_path) {
                let _ = std::process::Command::new("git")
                    .arg("-C")
                    .arg(repo)
                    .args(["branch", "-D", branch])
                    .output();
                if !bound_task_ids.is_empty() {
                    let _ = std::process::Command::new("git")
                        .arg("-C")
                        .arg(repo)
                        .args(["push", "origin", "--delete", branch])
                        .output();
                }
            }
        }

        for tid in &bound_task_ids {
            self.backend.delete_task(tid.clone());
        }
        self.tasks.retain(|t| !bound_task_ids.iter().any(|id| t.task_id.as_deref() == Some(id)));
        // Slice 10c-e-3b-fix2: workspace teardown is the bulkiest
        // operator-driven cleanup path. Issue daemon kill_session
        // for every daemon-attached session in this workspace
        // BEFORE the Workspace (and its Sessions) drop — Drop is
        // detach-only by design.
        let pool = std::sync::Arc::clone(&self.host_pool);
        let removed_sessions: Vec<_> = self.workspaces[wi]
            .sessions
            .iter()
            .map(|ts| (ts.host_id.clone(), ts.uid.clone()))
            .collect();
        for ts in &self.workspaces[wi].sessions {
            Self::kill_daemon_session_for_close(&pool, ts);
        }
        self.workspaces.remove(wi);
        // Cancel reconnect/reattach for every session in the deleted
        // workspace — otherwise a reconnecting entry would stay queued in
        // `pending_remote_reattach` forever (its workspace is gone).
        for (host, uid) in &removed_sessions {
            self.forget_reconnect_state_for_host(host, uid);
        }
        self.cursor = Cursor::Workspace(wi.min(self.workspaces.len().saturating_sub(1)));
        // Sub-2a Finding #1: workspace delete removed all bound
        // tasks from `self.tasks` — refresh tree.
        self.push_state_to_daemon();
        self.set_status_msg("Deleted");
    }

    /// Launch a task-bound session in a new workspace: the A-n "Reports
    /// to" path (app/reports_to.rs). Planning never launches (O7).
    pub(super) fn launch_from_plan(
        &mut self,
        project: &str,
        slug: &str,
        prompt: &str,
        start_branch: Option<&str>,
        _autostart: bool,
        task_id: &str,
        // Sub-2a Finding #2: parent edge from the planning row,
        // used to initialize the local TaskEntry stub before the
        // first `push_task_tree_to_daemon` fires. Without it, the
        // first push publishes the subtask as top-level and the
        // daemon's auth walk can't authorize parent → subtask
        // until the next reconcile patches it.
        parent_task_id: Option<&str>,
        // `true` when the launch form's branch field held the `.`
        // sentinel: run in the main repo in-place (no worktree, no
        // `cm/<slug>` branch).
        in_place: bool,
        // Agent engine picked in the A-n dialog — internal
        // session-type vocabulary ("claude" | "codex"). Defaults to
        // "codex" in the UI; never "bash" (a task-bound launch always
        // delivers the task prompt to an agent).
        engine: &str,
        chosen_host: &cm_daemon::host_id::HostId,
        // The dialog's explicit Model; `None` = the task default, else the
        // engine default.
        model: Option<&str>,
        effort: Option<&str>,
    ) {
        let active_host = chosen_host.clone();
        let repo_url = match self.config.repos.get(project) {
            Some(url) => url.clone(),
            None => {
                self.set_status_msg(&format!("No repo configured for '{}'", project));
                return;
            }
        };

        let session_uid = new_session_uid();
        let workspace_id_pre = new_workspace_id();
        let spec = super::plan_launch::PlanLaunchSpec {
            project: project.into(), slug: slug.into(), prompt: prompt.into(),
            task_id: task_id.into(), parent_task_id: parent_task_id.map(str::to_owned),
            in_place, engine: engine.into(), host: active_host.clone(),
            repo_url: repo_url.clone(), uid: session_uid.clone(),
            workspace_id: workspace_id_pre.clone(), start_branch: start_branch.map(str::to_owned),
            model: model.map(str::to_owned), effort: effort.map(str::to_owned),
        };
        if active_host != cm_daemon::host_id::HostId::local() || engine == "antigravity" || model.is_none() || effort.is_none() {
            // The daemon, including the local daemon, owns task inheritance.
            self.start_remote_plan_launch(spec);
            return;
        }
        let (cols, rows) = self.last_term_size;
        let main_repo = match worktree::find_local_repo(&repo_url) {
            Some(p) => p,
            None => {
                self.set_status_msg("Repo not found locally");
                return;
            }
        };

        // In-place: cwd IS the main checkout — skip worktree + setup (see
        // `create_local_session` for the rationale). Cloning keeps
        // `worktree_path` byte-equal to `main_repo_path`.
        let worktree_path = if in_place {
            main_repo.clone()
        } else {
            match worktree::create_worktree(&main_repo, slug, start_branch) {
                // `_created` flag (created-vs-reused) is unused on this path.
                Ok((p, _created)) => p,
                Err(e) => {
                    self.set_status_msg(&format!("Worktree: {}", e));
                    return;
                }
            }
        };

        if !in_place {
            worktree::setup_worktree(&main_repo, &worktree_path);
        }


        // migrate-tui-local: pre-generate UID + workspace id so the
        // daemon can auto-register the workspace at start_session.
        // Route the spawn through the daemon RPC so the planning-
        // launched agent's session lands in state.sessions, not
        // state.tui_sessions.


        // Transcript-detection baseline is engine-specific: Claude writes
        // ~/.claude/projects/<encoded>/*.jsonl, Codex ~/.codex/sessions/…
        // Taking the wrong one leaves the session without a transcript id.
        let pending = if engine == "codex" {
            Self::list_codex_sessions(&worktree_path)
        } else {
            Self::list_jsonl_files(&worktree_path)
        };

        let new_sess = match self.try_spawn_via_daemon(
            &session_uid,
            &workspace_id_pre,
            &worktree_path,
            engine,
            slug,
            None,
            cols,
            rows,
            Some(task_id),
            None,
            None,
            &active_host,
            // launch_from_plan is a fresh spawn — post-spawn
            // detector will discover the transcript path.
            None,
            true, // fresh plan-launched agent
            false, // global_perms
            model,
            effort,
            None,
        ) {
            Some(Ok(s)) => s,
            Some(Err(e)) => {
                self.set_status_msg(&format!("Launch: {}", e));
                return;
            }
            None => {
                self.set_status_msg(&format!(
                    "Internal: try_spawn_via_daemon returned None for daemon-eligible '{}'",
                    engine,
                ));
                return;
            }
        };

        self.finish_plan_launch(spec, super::plan_launch::PreparedPlanLaunch {
            main_repo: Some(main_repo),
            worktree_path,
            session: new_sess,
            pending: Some(pending),
            remote_branch: None,
            model: None, effort: None,
        });
    }

    pub(super) fn finish_plan_launch(
        &mut self,
        spec: super::plan_launch::PlanLaunchSpec,
        prepared: super::plan_launch::PreparedPlanLaunch,
    ) {
        let super::plan_launch::PreparedPlanLaunch {
            main_repo, worktree_path, session: new_sess, pending, remote_branch, model, effort,
        } = prepared;
        let project = spec.project.as_str();
        let slug = spec.slug.as_str();
        let prompt = spec.prompt.as_str();
        let task_id = spec.task_id.as_str();
        let parent_task_id = spec.parent_task_id.as_deref();
        let in_place = spec.in_place;
        let engine = spec.engine.as_str();
        let active_host = spec.host;
        let repo_url = spec.repo_url;
        let session_uid = spec.uid;
        let workspace_id_pre = spec.workspace_id;
        // For a normal launch the WIP branch is the freshly-created
        // `cm/<slug>`. For in-place there's no new branch — record the main
        // repo's ACTUAL current branch (e.g. `main`), or `None` on detached
        // HEAD. This value is never a `cm/*` name, so `recover_worktree_path`
        // returns `None` for it and reconcile can't mis-map an in-place task
        // onto a `<repo>-<slug>` worktree dir.
        let branch: Option<String> = if in_place {
            if active_host == cm_daemon::host_id::HostId::local() {
                main_repo.as_deref().and_then(worktree::worktree_current_branch)
            } else { remote_branch }
        } else {
            Some(format!("cm/{}", slug))
        };
        let mut ts = make_simple_session_with_uid(
            session_uid,
            slug,
            engine,
            new_sess,
            pending,
        );
        ts.task_id = Some(task_id.to_string());
        ts.host_id = active_host.clone();
        if model.is_some() {
            ts.model = model;
        }
        if effort.is_some() {
            ts.effort = effort;
        }
        if !prompt.trim().is_empty() {
            ts.pending_prompt = Some(PendingWrite::wait_for_quiet(
                prompt.to_string(),
                false,
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(60),
            ));
        }

        let ws = Workspace {
            org: None,
            color: None,
            pinned: false,
            id: workspace_id_pre,
            name: slug.to_string(),
            is_closed: false,
            is_cloud: false,
            repo_url: Some(repo_url.clone()),
            worktree_path: Some(worktree_path),
            main_repo_path: main_repo,
            worker_vm: None,
            worker_zone: None,
            // Same host the subtask session was spawned on.
            host_id: active_host.clone(),
            sessions: vec![ts],
            tombstones: Vec::new(),
        };
        let ws_id = ws.id.clone();
        self.workspaces.push(ws);
        let new_wi = self.workspaces.len() - 1;

        let metadata = self.tasks.iter()
            .find(|t| t.task_id.as_deref() == Some(task_id))
            .and_then(|t| t.metadata.clone());
        self.tasks.retain(|t| t.task_id.as_deref() != Some(task_id));
        self.tasks.push(TaskEntry {
            task_id: Some(task_id.to_string()),
            name: slug.to_string(),
            api_status: TaskStatus::Running,
            repo_url: Some(repo_url.clone()),
            prompt: Some(prompt.to_string()),
            wip_branch: branch.clone(),
            session_id: None,
            blocked_at: None,
            is_cloud: false,
            is_continuous: false,
            workspace_id: Some(ws_id),
            // Pin project synchronously so subtask inheritance
            // works before the next reconcile pass — without
            // this, an agent calling `create_subtask` in the
            // first second sees `project: None` on the parent
            // and writes `project = NULL` to the API, which
            // the planning refresh then filters out.
            project: Some(project.to_string()),
            // Sub-2a Finding #2: pin the parent edge from
            // the launch action so the first
            // `push_task_tree_to_daemon` publishes the
            // correct subtask edge — pre-fix this was
            // `None` and the daemon saw the subtask as
            // top-level until reconcile patched it.
            parent_task_id: parent_task_id.map(str::to_string),
            worktree_mode: if in_place {
                WorktreeMode::InPlace
            } else {
                WorktreeMode::Inherit
            },
            metadata,
        });

        self.cursor = Cursor::Session(new_wi, 0);
        self.view_mode = ViewMode::Sessions;

        let mut fields = std::collections::HashMap::new();
        fields.insert("status".to_string(), serde_json::Value::String("running".to_string()));
        // Only write `wip_branch` when there's a real branch. In-place on a
        // detached HEAD yields `None` — writing a bogus value would confuse
        // reconcile and cleanup.
        if let Some(b) = branch {
            fields.insert("wip_branch".to_string(), serde_json::Value::String(b));
        }
        // Persist `worktree_mode = "in-place"` so the API row matches the
        // local TaskEntry. Without this, reconcile (which copies the API's
        // `worktree_mode` back into the local entry at `reconcile_tasks`)
        // would overwrite the local `InPlace` with whatever the row was
        // created with — and a stale `"branch"` would make
        // `mark_subtask_done` treat the in-place workspace (whose
        // `worktree_path == main_repo_path`) as a removable worktree. Only
        // written for in-place launches: a normal launch leaves the row's
        // mode untouched (it created a real `cm/<slug>` worktree, and the
        // `mark_subtask_done` is_in_place() guard handles any drift anyway).
        if in_place {
            fields.insert(
                "worktree_mode".to_string(),
                serde_json::Value::String(WorktreeMode::InPlace.as_wire().to_string()),
            );
        }
        self.backend.update_plan_task(task_id.to_string(), fields);
        self.save_session_manifest();
        // Sub-2a Finding #1: launch added a TaskEntry —
        // refresh daemon's tree so any agent that spawns
        // off this task immediately authorizes correctly.
        self.push_state_to_daemon();
        self.set_status_msg("Task launched");
    }

    /// Open workspaces the planning picker can target. Skips closed workspaces
    /// and cloud workspaces (those have no worktree to share).
    /// Explicit cross-host launches create a separate checkout and session.
    /// No files, task binding, or running conversation are moved by this action.
    /// The create RPC (it provisions a checkout) and the attach run on a
    /// worker (`background.rs`); `then` runs with the new workspace id once
    /// it is in the sidebar (A-f uses it to launch the workflow there).
    pub(super) fn new_workspace_on_host(
        &mut self,
        source_id: &str,
        host: &cm_daemon::host_id::HostId,
        engine: &str,
        seed_from: Option<&str>,
        then: Option<Box<dyn FnOnce(&mut App, String) + Send>>,
        // Explicit model and effort; `None` = the host's defaults.
        model: Option<&str>,
        effort: Option<&str>,
    ) {
        let Some(source) = self.workspaces.iter().find(|ws| ws.id == source_id) else { return };
        let Some(repo) = source.repo_url.clone() else {
            self.set_status_msg("Workspace has no repository configured"); return;
        };
        let name = format!("{}-{}", source.name, host);
        let section = self.workspace_sections.get(source_id).cloned();
        let uid = new_session_uid();
        let ws_id = new_workspace_id();
        let slug = format!("{}-{}", worktree::slugify(&name), ws_id.trim_start_matches("ws-"));
        let (cols, rows) = self.last_term_size;
        let pool = std::sync::Arc::clone(&self.host_pool);
        let host = host.clone();
        let engine = engine.to_owned();
        let seed_from = seed_from.map(str::to_owned);
        let model = model.map(str::to_owned);
        let effort = effort.map(str::to_owned);
        let started = self.run_in_background(Some(format!("new_workspace:{source_id}:{host}")), move || {
            let fail = |msg: String| -> super::background::Apply { Box::new(move |app: &mut App| app.set_status_msg(&msg)) };
            let Some(socket) = pool.live_socket_path(&host) else {
                return fail(format!("Host `{}` is unavailable", host));
            };
            let token = pool.operator_token_for(&host);
            let result = match crate::client_session::rpc_create_session_with_options(&socket, &token,
                &uid, &ws_id, &engine, if engine == "claude" { "claude-code" } else { &engine },
                &repo, None, &slug, None, cols, rows, false, seed_from.as_deref(), model.as_deref(),
                effort.as_deref()) {
                Ok(result) => result,
                Err(e) => return fail(format!("New workspace: {}", e)),
            };
            let path = PathBuf::from(&result.worktree_path);
            let session = match try_attach_via_daemon_with_deps(&pool, &uid, &ws_id,
                &path, &engine, &engine, cols, rows, None, None, None, &host, None) {
                Ok(session) => session,
                Err(e) => {
                    let _ = crate::client_session::rpc_kill_session(&socket, &token, &uid);
                    return fail(format!("Attach: {}", e));
                }
            };
            Box::new(move |app: &mut App| {
                let mut ts = make_simple_session_with_uid(uid, &engine, &engine, session, None);
                ts.host_id = host.clone();
                ts.seeded_from_snapshot = seed_from;
                ts.model = result.model;
                ts.model_source = result.model_source;
                ts.effort = result.effort;
                ts.effort_source = result.effort_source;
                if engine == "claude" { ts.transcript_id = result.resume_id; }
                let wi = app.workspaces.len();
                app.workspaces.push(Workspace {
                    org: None,
                    id: ws_id.clone(), name, color: None, pinned: false, is_closed: false,
                    is_cloud: false, repo_url: Some(repo), worktree_path: Some(path),
                    main_repo_path: result.main_repo_path.map(PathBuf::from), worker_vm: None,
                    worker_zone: None, host_id: host.clone(), sessions: vec![ts], tombstones: vec![],
                });
                if let Some(section) = section { app.workspace_sections.insert(ws_id.clone(), section); }
                app.cursor = Cursor::Session(wi, 0);
                app.save_session_manifest();
                app.set_status_msg(&format!("Created new workspace on {}", host));
                if let Some(then) = then {
                    then(app, ws_id);
                }
            })
        });
        if started {
            self.set_status_msg("Creating the workspace…");
        }
    }

    pub(super) fn alternate_form_host(&self, workspace_id: &str) -> Option<cm_daemon::host_id::HostId> {
        let chosen = self.session_form_host.as_ref()?;
        let ws = self.workspaces.iter().find(|ws| ws.id == workspace_id)?;
        (chosen != &ws.host_id).then(|| chosen.clone())
    }

    pub(super) fn form_host(&self, workspace_id: &str) -> Option<&cm_daemon::host_id::HostId> {
        self.session_form_host.as_ref().or_else(|| self.workspaces.iter()
            .find(|ws| ws.id == workspace_id).map(|ws| &ws.host_id))
    }

    pub(super) fn form_host_label(&self, workspace_id: &str) -> String {
        let host = self.form_host(workspace_id);
        format!("Host: {}{} (Alt+h)", host.map(|h| h.as_str()).unwrap_or("?"),
            if self.alternate_form_host(workspace_id).is_some() { " · new workspace" } else { "" })
    }

    pub(super) fn default_launch_host(&self) -> cm_daemon::host_id::HostId {
        self.hosts.default_host().expect("validated hosts config").id.clone()
    }

    /// Clear a task's workspace binding. Task status is left alone.
    pub(super) fn unbind_task_from_workspace(&mut self, task_id: &str) {
        if let Some(task) = self
            .tasks
            .iter_mut()
            .find(|t| t.task_id.as_deref() == Some(task_id))
        {
            if task.workspace_id.is_some() {
                task.workspace_id = None;
                self.save_session_manifest();
                self.set_status_msg("Task unbound from workspace");
            }
        }
    }

    /// Planning-view counterpart to `reopen_active_workspace`. Resolves the
    /// task's worktree via either its existing workspace binding, an in-memory
    /// workspace matching by recovered path, or a filesystem scan. Refuses
    /// when the worktree directory is gone. Otherwise PATCHes the task back
    /// to `running`, un-archives (or provisions) the workspace, switches to
    /// the Sessions view, and leaves the cursor on the reopened workspace.
    pub(super) fn reopen_task_from_planning(&mut self, task_id: &str) {
        let entry = self
            .tasks
            .iter()
            .find(|t| t.task_id.as_deref() == Some(task_id));
        let (repo_url, wip_branch, workspace_id, is_cloud, name) = match entry {
            Some(t) => (
                t.repo_url.clone(),
                t.wip_branch.clone(),
                t.workspace_id.clone(),
                t.is_cloud,
                t.name.clone(),
            ),
            None => {
                self.set_status_msg("Task not found locally");
                return;
            }
        };
        if is_cloud {
            self.set_status_msg("Cloud tasks aren't reopenable from past");
            return;
        }

        // Locate an existing workspace: by id, else by recovered worktree_path.
        let recovered_path = wip_branch
            .as_deref()
            .zip(repo_url.as_deref())
            .and_then(|(b, r)| worktree::recover_worktree_path(r, b));
        let mut wi: Option<usize> = workspace_id
            .as_deref()
            .and_then(|id| self.workspaces.iter().position(|w| w.id == id));
        if wi.is_none() {
            if let Some(ref wt) = recovered_path {
                wi = self
                    .workspaces
                    .iter()
                    .position(|w| w.worktree_path.as_deref() == Some(wt.as_path()));
            }
        }

        // Resolve the worktree path we'll validate. Prefer the existing
        // workspace's path (might differ from recovered if branch was renamed),
        // fall back to filesystem recovery.
        let worktree_path = wi
            .and_then(|i| self.workspaces[i].worktree_path.clone())
            .or(recovered_path);
        let worktree_path = match worktree_path {
            Some(p) if p.exists() => p,
            Some(p) => {
                self.set_status_msg(&format!(
                    "Worktree gone: {} — task can't be reopened",
                    p.display()
                ));
                return;
            }
            None => {
                self.set_status_msg("Worktree not found on disk — task can't be reopened");
                return;
            }
        };

        // PATCH task → running and update optimistic in-memory state.
        let mut fields = HashMap::new();
        fields.insert(
            "status".to_string(),
            serde_json::Value::String("running".to_string()),
        );
        self.backend.update_task(task_id.to_string(), fields);
        if let Some(entry) = self
            .tasks
            .iter_mut()
            .find(|t| t.task_id.as_deref() == Some(task_id))
        {
            entry.api_status = TaskStatus::Running;
        }
        self.planning.mark_task_running_by_id(task_id);

        // Provision a workspace if none exists yet — the manifest may have
        // dropped the binding when the task last reconciled as done (the
        // reconcile loop skips non-running/blocked tasks).
        let final_wi = match wi {
            Some(i) => i,
            None => {
                let main_repo = repo_url.as_deref().and_then(worktree::find_local_repo);
                let ws = Workspace {
                    org: None,
                    color: None,
                    pinned: false,
                    id: new_workspace_id(),
                    name,
                    is_closed: false,
                    is_cloud: false,
                    repo_url: repo_url.clone(),
                    worktree_path: Some(worktree_path),
                    main_repo_path: main_repo,
                    worker_vm: None,
                    worker_zone: None,
                    // API task-sync provisions a local worktree.
                    host_id: cm_daemon::host_id::HostId::local(),
                    sessions: vec![],
                    tombstones: Vec::new(),
                };
                let new_ws_id = ws.id.clone();
                self.workspaces.push(ws);
                let idx = self.workspaces.len() - 1;
                if let Some(entry) = self
                    .tasks
                    .iter_mut()
                    .find(|t| t.task_id.as_deref() == Some(task_id))
                {
                    entry.workspace_id = Some(new_ws_id);
                }
                idx
            }
        };

        self.workspaces[final_wi].is_closed = false;
        let respawned = self.resurrect_designer_sessions_for_workspace(final_wi);
        let final_ws_id = self.workspaces[final_wi].id.clone();
        self.cursor = Cursor::Workspace(final_wi);
        self.save_session_manifest();
        // Sub-2b-3 review-5 #2: reopen may have provisioned a
        // new workspace (the `None => { ... }` arm above
        // pushes a fresh Workspace with worktree_path). Push
        // so the daemon knows the path BEFORE the user can
        // A-s an agent into it.
        self.push_state_to_daemon();
        self.view_mode = ViewMode::Sessions;
        self.clamp_cursor();
        let tombstone_count = self.workspaces[final_wi].tombstones.len();
        if tombstone_count > 0 {
            self.input_mode = InputMode::Confirm {
                prompt: format!(
                    "Restore {} closed session{} in this workspace?",
                    tombstone_count,
                    if tombstone_count == 1 { "" } else { "s" },
                ),
                action: ConfirmAction::RestoreTombstones {
                    ws_id: final_ws_id,
                },
            };
        } else if respawned > 0 {
            self.set_status_msg(&format!(
                "Reopened — resurrected {} designer session{}",
                respawned,
                if respawned == 1 { "" } else { "s" },
            ));
        } else {
            self.set_status_msg("Reopened — A-s to add session");
        }
    }
}

#[cfg(test)]
mod backtest_watch_tests {
    use super::*;

    #[test]
    fn direct_ssh_args_shape() {
        let args = backtest_watch_ssh_args(
            "cm-bt-abc123",
            "prediction-market-scalper",
            "us-east4-a",
            false,
        );
        assert_eq!(
            &args[..7],
            &[
                "compute".to_string(),
                "ssh".to_string(),
                "cm-bt-abc123".to_string(),
                "--project=prediction-market-scalper".to_string(),
                "--zone=us-east4-a".to_string(),
                "--".to_string(),
                "-t".to_string(),
            ]
        );
        assert_eq!(args.last().unwrap(), BACKTEST_WATCH_REMOTE_CMD);
        // Direct SSH must NOT tunnel through IAP.
        assert!(!args.iter().any(|a| a == "--tunnel-through-iap"));
    }

    #[test]
    fn iap_inserts_tunnel_flag_before_separator() {
        let args = backtest_watch_ssh_args("vm1", "proj", "zone-b", true);
        let tunnel_pos = args
            .iter()
            .position(|a| a == "--tunnel-through-iap")
            .expect("iap flag present");
        let sep_pos = args.iter().position(|a| a == "--").expect("separator present");
        // The IAP flag is a gcloud flag, so it must precede the `--`
        // that hands the rest to ssh.
        assert!(tunnel_pos < sep_pos);
    }

    #[test]
    fn attach_is_read_only_and_targets_root_backtest_tmux() {
        // Read-only (`-r`) is the core safety guarantee — a watcher must
        // never be able to send keystrokes into a live run. Root's tmux
        // server needs `sudo`. The session name is the literal `backtest`.
        let args = backtest_watch_ssh_args("vm", "p", "z", false);
        let remote = args.last().expect("remote command present");
        assert!(remote.contains("tmux attach -r -t backtest"), "got: {remote}");
        assert!(remote.contains("sudo "), "root tmux needs sudo: {remote}");
        // The wrapper waits for the session (VM-create races tmux-create)
        // and never sends keystrokes.
        assert!(remote.contains("has-session -t backtest"), "waits for session: {remote}");
        assert!(!remote.contains("send-keys"), "must never send keys: {remote}");
    }

    #[test]
    fn vm_zone_project_are_discrete_argv_not_shell_interpolated() {
        // Values with shell metacharacters land as isolated argv
        // elements (no shell parses them), and the remote command is a
        // fixed literal — so a hostile VM name cannot inject.
        let args = backtest_watch_ssh_args("a b; rm -rf /", "p'x", "z\"y", false);
        assert!(args.iter().any(|a| a == "a b; rm -rf /"));
        assert!(args.iter().any(|a| a == "--project=p'x"));
        assert!(args.iter().any(|a| a == "--zone=z\"y"));
        // The remote command is a fixed literal — none of the injected
        // content appears in it.
        let remote = args.last().unwrap();
        assert_eq!(remote, BACKTEST_WATCH_REMOTE_CMD);
        assert!(!remote.contains("rm -rf"));
    }

    #[test]
    fn use_iap_env_toggle() {
        // Test the pure parser directly — no process-global env mutation,
        // so this can't race sibling tests in the same binary's threads.
        // Default (unset) = direct SSH.
        assert!(!iap_flag_enabled(None));
        // Recognized truthy tokens enable IAP, including surrounding
        // whitespace (the env read trims via the same code path).
        for truthy in ["1", "true", "yes", "on", " 1 ", "on\n", "\tyes"] {
            assert!(
                iap_flag_enabled(Some(truthy)),
                "‘{truthy}’ should enable IAP"
            );
        }
        // Anything else = direct SSH.
        for falsy in ["0", "false", "no", "off", "", "  ", "maybe", "TRUE"] {
            assert!(
                !iap_flag_enabled(Some(falsy)),
                "‘{falsy}’ should NOT enable IAP"
            );
        }
    }
}

/// Slice 12e: A-H active-host cycling + new-session inheritance
/// + multi-host sidebar grouping + per-session-host routing for
/// the three `_if_attached` helpers.
#[cfg(test)]
mod slice_12e_tests {
    use super::*;
    use cm_daemon::host_id::HostId;

    /// Build an isolated HOME + write a `hosts.toml` listing the
    /// given (name, default) entries. Returns the App with
    /// hosts loaded from that file.
    fn build_app_with_hosts(
        entries: &[(&str, bool)],
        guard: &std::sync::MutexGuard<'static, ()>,
    ) -> (App, tempfile::TempDir) {
        let _ = guard; // keep guard alive
        let tmp = tempfile::tempdir().expect("tempdir");
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).expect("create .cm");
        let mut toml = String::new();
        for (name, default) in entries {
            toml.push_str("[[host]]\n");
            toml.push_str(&format!("name = \"{}\"\n", name));
            if *name == "local" {
                toml.push_str("transport = \"unix\"\n");
                toml.push_str("socket = \"/tmp/local-test.sock\"\n");
            } else {
                toml.push_str("transport = \"ssh-unix\"\n");
                toml.push_str(&format!("ssh_host = \"{}-host\"\n", name));
                toml.push_str(&format!(
                    "remote_socket = \"/remote/{}.sock\"\n",
                    name,
                ));
            }
            if *default {
                toml.push_str("default = true\n");
            }
            toml.push('\n');
        }
        std::fs::write(cm_dir.join("hosts.toml"), &toml)
            .expect("write hosts.toml");
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", tmp.path());
        }
        let app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        (app, tmp)
    }

    // (Retired with the global active_host: `t_g3e_active_host_cycle` and
    // `cycle_active_host_single_host_shows_hint` exercised `A-H` /
    // `cycle_active_host`, both removed in DESIGN_REMOVE_GLOBAL_HOST.md Phase D.
    // Host is now a per-workspace attribute — see
    // `a_n_form_defaults_host_to_local`.)

    /// An explicitly configured local default remains supported.
    #[test]
    fn a_n_form_defaults_host_to_local() {
        let guard = crate::test_support::home_lock();
        let (mut app, _tmp) = build_app_with_hosts(
            &[("local", true), ("manager", false)],
            &guard,
        );
        // start_new_session bails without a repo; give it one.
        app.config
            .repos
            .insert("r".into(), "https://github.com/a/b".into());
        app.start_new_session();
        match &app.input_mode {
            InputMode::NewSession { host_id, engine, .. } => {
                assert_eq!(*engine, LaunchEngine::Codex);
                assert_eq!(
                    *host_id,
                    HostId::local(),
                    "A-n form defaults the host to local (no global mode)",
                );
            }
            _ => panic!("expected NewSession form open"),
        }
    }

    #[test]
    fn antigravity_new_workspace_render_follows_host_without_changing_a_selected_engine() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::{backend::TestBackend, Terminal};
        let guard = crate::test_support::home_lock();
        let (mut app, _tmp) = build_app_with_hosts(&[("manager", false), ("sessions", true)], &guard);
        app.config.repos.insert("claude-manager".into(), "https://github.com/a/b".into());
        app.antigravity_hosts.insert(HostId::new("sessions"));
        app.start_new_session();
        let key = |code| CrosstermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE));
        let screen = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(88, 26)).unwrap();
            terminal.draw(|f| app.draw(f)).unwrap();
            terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect::<String>()
        };
        if let InputMode::NewSession { active_field, .. } = &mut app.input_mode { *active_field = 6; }
        app.handle_input_event(&key(KeyCode::Right));
        let drawn = screen(&mut app);
        for text in ["New Workspace", "Host: sessions", "[antigravity]", "gemini-4-neon", "xhigh", "[N/A]"] {
            assert!(drawn.contains(text), "missing {text} in {drawn}");
        }
        app.handle_input_event(&key(KeyCode::BackTab));
        app.handle_input_event(&key(KeyCode::Left));
        assert!(screen(&mut app).contains("antigravity unavailable"));
        app.handle_input_event(&key(KeyCode::Tab));
        app.handle_input_event(&key(KeyCode::Left));
        let drawn = screen(&mut app);
        assert!(drawn.contains("[codex]"));
        assert!(!drawn.contains("antigravity"));
    }

    #[test]
    fn cloud_default_and_existing_workspace_host_choices_are_independent() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let guard = crate::test_support::home_lock();
        let (mut app, _tmp) = build_app_with_hosts(&[("local", false), ("manager", true)], &guard);
        app.config.repos.insert("r".into(), "https://github.com/a/b".into());
        app.start_new_session();
        assert!(matches!(&app.input_mode, InputMode::NewSession { host_id, .. } if *host_id == HostId::new("manager")));
        app.workspaces.push(Workspace {
            org: None,
            id:"ws-remote".into(), name:"remote".into(), color:None, pinned:false, is_closed:false, is_cloud:false,
            repo_url:Some("https://github.com/a/b".into()), worktree_path:Some(PathBuf::from("/remote/worktree")),
            main_repo_path:None, worker_vm:None, worker_zone:None, host_id:HostId::new("manager"),
            sessions:vec![], tombstones:vec![],
        });
        app.cursor = Cursor::Workspace(0);
        app.start_new_terminal_session();
        assert_eq!(app.session_form_host, Some(HostId::new("manager")));
        assert!(app.alternate_form_host("ws-remote").is_none());
        if let InputMode::NewTerminalSession { seed_from, resume_from, .. } = &mut app.input_mode {
            *seed_from = Some("snapshot".into()); *resume_from = Some("conversation".into());
        }
        app.handle_input_event(&CrosstermEvent::Key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::ALT)));
        assert_eq!(app.alternate_form_host("ws-remote"), Some(HostId::local()));
        assert!(app.form_host_label("ws-remote").contains("new workspace"));
        assert!(matches!(&app.input_mode, InputMode::NewTerminalSession { seed_from:None, resume_from:None, .. }));
        assert_eq!(app.workspaces[0].host_id, HostId::new("manager"));
    }

    /// Host picker: the offered host list the dispatcher feeds the form is
    /// sourced from the CONFIGURED hosts (`self.hosts.hosts`). Driving the
    /// real `handle_input_event` path, ←/→ on the host field cycles to the
    /// configured `manager` entry.
    #[test]
    fn a_n_form_host_picker_sourced_from_configured_hosts() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |c: KeyCode| {
            CrosstermEvent::Key(KeyEvent::new(c, KeyModifiers::empty()))
        };
        let guard = crate::test_support::home_lock();
        let (mut app, _tmp) = build_app_with_hosts(
            &[("local", true), ("manager", false)],
            &guard,
        );
        app.config
            .repos
            .insert("r".into(), "https://github.com/a/b".into());
        app.start_new_session();
        // Tab from field 0 (repo) to field 5 (host).
        for _ in 0..5 {
            app.handle_input_event(&key(KeyCode::Tab));
        }
        // ←/→ cycles through the configured hosts: local → manager.
        app.handle_input_event(&key(KeyCode::Right));
        match &app.input_mode {
            InputMode::NewSession { host_id, active_field, .. } => {
                assert_eq!(*active_field, 5, "host field should be active");
                assert_eq!(
                    *host_id,
                    HostId::new("manager"),
                    "host picker must cycle through the configured hosts",
                );
            }
            _ => panic!("expected NewSession form open"),
        }
    }

    // (Retired with the global active_host: `t_g3e_new_session_inherits`
    // pinned the `ts.host_id = self.active_host.clone()` injection at the A-n /
    // A-s / A-f call sites. New sessions now inherit host from their WORKSPACE
    // (DESIGN_REMOVE_GLOBAL_HOST.md Phases A–C); see
    // `a_n_submit_routes_by_chosen_host`.)

    /// Hosting does not add rows or reorder sessions in the status view.
    #[test]
    fn sidebar_keeps_sessions_together_across_hosts() {
        let guard = crate::test_support::home_lock();
        let (mut app, _tmp) = build_app_with_hosts(
            &[("local", true), ("manager", false)],
            &guard,
        );
        // Construct two workspaces, each with one session,
        // pinned to different hosts.
        for (i, host_name) in [(0, "local"), (1, "manager")].iter() {
            let mut ts = make_simple_session_with_uid(
                format!("uid-{}", i),
                &format!("label-{}", i),
                "bash",
                crate::session::Session::new(
                    "/bin/true",
                    &[],
                    80,
                    24,
                    None,
                    HashMap::new(),
                    None,
                )
                .expect("spawn"),
                None,
            );
            ts.host_id = HostId::new(*host_name);
            ts.status = SessionStatus::Idle;
            let ws = Workspace {
                org: None,
                color: None,
                pinned: false,
                id: format!("ws-{}", i),
                name: format!("ws-{}", i),
                is_closed: false,
                is_cloud: false,
                repo_url: None,
                worktree_path: None,
                main_repo_path: None,
                worker_vm: None,
                worker_zone: None,
                host_id: cm_daemon::host_id::HostId::local(),
                sessions: vec![ts],
                tombstones: Vec::new(),
            };
            app.workspaces.push(ws);
        }
        let items = app.visual_items_status();
        assert!(matches!(items.as_slice(), [VisualItem::Session(0, 0), VisualItem::Session(1, 0)]));

        // The same compact layout applies with one host.
        // Drop the first guard BEFORE acquiring a second —
        // std::sync::Mutex isn't reentrant and `home_lock()`
        // uses one static mutex.
        drop(_tmp);
        drop(app);
        drop(guard);
        let guard2 = crate::test_support::home_lock();
        let (mut single_app, _tmp2) =
            build_app_with_hosts(&[("local", true)], &guard2);
        single_app.workspaces.push(Workspace {
            org: None,
            color: None,
            pinned: false,
            id: "ws-only".into(),
            name: "ws-only".into(),
            is_closed: false,
            is_cloud: false,
            repo_url: None,
            worktree_path: None,
            main_repo_path: None,
            worker_vm: None,
            worker_zone: None,
            host_id: cm_daemon::host_id::HostId::local(),
            sessions: vec![{
                let mut ts = make_simple_session_with_uid(
                    "uid-only".into(),
                    "label",
                    "bash",
                    crate::session::Session::new(
                        "/bin/true",
                        &[],
                        80,
                        24,
                        None,
                        HashMap::new(),
                        None,
                    )
                    .expect("spawn"),
                    None,
                );
                ts.status = SessionStatus::Idle;
                ts
            }],
            tombstones: Vec::new(),
        });
        let single_items = single_app.visual_items_status();
        assert!(matches!(single_items.as_slice(), [VisualItem::Session(0, 0)]));
    }

    /// Legacy continuous members render in all main sidebar builders alongside
    /// ordinary sessions. The old compatibility toggle does not hide them.
    #[test]
    fn continuous_members_visible_in_all_main_builders() {
        let guard = crate::test_support::home_lock();
        let mk_ws = || {
            let mk = |uid: &str, label: &str, cont: Option<&str>, mgr: Option<&str>| {
                let mut ts = make_simple_session_with_uid(
                    uid.into(),
                    label,
                    "bash",
                    crate::session::Session::new(
                        "/bin/true",
                        &[],
                        80,
                        24,
                        None,
                        HashMap::new(),
                        None,
                    )
                    .expect("spawn"),
                    None,
                );
                ts.status = SessionStatus::Idle;
                ts.continuous_task_id = cont.map(|s| s.to_string());
                ts.managed_by_uid = mgr.map(|s| s.to_string());
                ts
            };
            Workspace {
                org: None,
                color: None,
                pinned: false,
                id: "ws-0".into(),
                name: "ws-0".into(),
                is_closed: false,
                is_cloud: false,
                repo_url: None,
                worktree_path: None,
                main_repo_path: None,
                worker_vm: None,
                worker_zone: None,
                host_id: cm_daemon::host_id::HostId::local(),
                sessions: vec![
                    mk("uid-normal", "normal", None, None), // Session(0,0) — stays
                    mk("uid-orch", "orch", Some("ct-1"), None), // Session(0,1) — orchestrator
                    mk("uid-sub", "sub", None, Some("uid-orch")), // Session(0,2) — its subtask
                ],
                tombstones: Vec::new(),
            }
        };
        let assert_visible = |items: &[VisualItem], builder: &str| {
            assert!(
                !items.iter().any(|i| matches!(i, VisualItem::ContinuousHeader)),
                "{builder}: no ContinuousHeader in the main sidebar; got: {items:?}",
            );
            assert!(
                items.iter().any(|i| matches!(i, VisualItem::Session(0, 1))),
                "{builder}: the orchestrator must be visible; got: {items:?}",
            );
            assert!(
                items.iter().any(|i| matches!(i, VisualItem::Session(0, 2))),
                "{builder}: the worker must be visible; got: {items:?}",
            );
            assert!(
                items.iter().any(|i| matches!(i, VisualItem::Session(0, 0))),
                "{builder}: the normal session MUST survive; got: {items:?}",
            );
        };

        // Single-host: status + task builders, both column states.
        for on in [false, true] {
            let (mut app, _tmp) = build_app_with_hosts(&[("local", true)], &guard);
            app.workspaces.push(mk_ws());
            app.continuous_column_on = on;
            assert_visible(&app.visual_items_status(), "visual_items_status");
            assert_visible(&app.visual_items_task(), "visual_items_task");
        }
        // Multi-host status builder (>1 host routes through the multihost path).
        for on in [false, true] {
            let (mut app, _tmp) = build_app_with_hosts(
                &[("local", true), ("manager", false)],
                &guard,
            );
            app.workspaces.push(mk_ws());
            app.continuous_column_on = on;
            assert_visible(
                &app.visual_items_status(),
                "visual_items_status_multihost",
            );
        }
    }

    // ---------------------------------------------------------
    // Orchestrator-added tests: route the 3 helpers through the
    // session's pinned host.
    // ---------------------------------------------------------

    /// `kill_daemon_session_routes_to_session_host`: a session
    /// pinned to a non-default host fires its kill RPC against
    /// THAT host's socket, not the default host's.
    ///
    /// We can't directly observe the socket dialed by
    /// `rpc_kill_session` without standing up a daemon, so the
    /// test asserts the host_pool routing decision by reading
    /// the path the helper picks. Verified via inspection of
    /// `host_pool.for_host(&ts.host_id)`'s socket_path output
    /// for both the default and non-default host: they MUST
    /// differ.
    #[test]
    fn kill_daemon_session_routes_to_session_host() {
        let guard = crate::test_support::home_lock();
        let (app, _tmp) = build_app_with_hosts(
            &[("local", true), ("manager", false)],
            &guard,
        );
        let local_path = app
            .host_pool
            .get_handle_for_test(&HostId::local())
            .expect("local handle")
            .socket_path();
        let manager_handle = app
            .host_pool
            .get_handle_for_test(&HostId::new("manager"))
            .expect("manager handle");
        // Pre-spawn the SshUnix handle has no path; build_handle
        // didn't trigger SshTunnel::spawn. The PROOF that
        // routing differs by host is: the two handles are
        // distinct ConnectionHandle instances, and the Unix
        // handle returns Some(local_path) while the SshUnix
        // handle returns None (pre-spawn). Together: the
        // 3-helper routing through `pool.for_host(host_id)`
        // produces DIFFERENT outputs for the two hosts.
        assert!(local_path.is_some());
        assert_eq!(
            manager_handle.socket_path(),
            None,
            "SshUnix handle's path is None pre-first-spawn; \
             after spawn it's a per-spawn random path under \
             the tunnel dir — never equal to the local path",
        );

        // Pin via source-text: each of the 3 helpers calls
        // `host_pool.for_host(&ts.host_id)`.
        let src = crate::app::APP_SRC_FOR_SCAN;
        for helper in &[
            "kill_daemon_session_if_attached",
            "push_transcript_path_to_daemon_if_attached",
        ] {
            // Locate the helper's body via its `pub(crate) fn`
            // signature.
            let sig = format!("pub(crate) fn {}(", helper);
            let start = src.find(&sig).unwrap_or_else(|| {
                panic!("must find `{}` signature", sig)
            });
            // Bound the search to the next `pub(crate) fn` or
            // EOF — close enough heuristic for the body.
            let rest = &src[start..];
            let end = rest[1..]
                .find("\n    pub(crate) fn ")
                .map(|i| 1 + i)
                .unwrap_or(rest.len());
            let body = &rest[..end];
            assert!(
                body.contains("host_pool.for_host(&ts.host_id)"),
                "{}'s body must route through \
                 `host_pool.for_host(&ts.host_id)` (12e); \
                 found:\n{}",
                helper,
                body,
            );
        }
    }

    /// `transcript_path_push_routes_to_session_host`: alias for
    /// the second helper covered by the structural assertion
    /// above. Kept as a separate test entry to match the
    /// prompt's enumeration and surface the failure clearly.
    #[test]
    fn transcript_path_push_routes_to_session_host() {
        let src = crate::app::APP_SRC_FOR_SCAN;
        let sig = "pub(crate) fn push_transcript_path_to_daemon_if_attached(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    pub(crate) fn ")
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("host_pool.for_host(&ts.host_id)"),
            "push_transcript_path_to_daemon_if_attached must \
             route via host_pool.for_host(&ts.host_id); body:\n{}",
            body,
        );
        // Pin: the function takes a `host_pool` parameter so
        // multi-host callers can fan out per session.
        assert!(
            body.contains(
                "host_pool: &crate::host_pool::HostPool"
            ),
            "signature must accept `host_pool` parameter",
        );
    }

    /// 12e (F2 fix): watch consumer reconnects to the NEW
    /// random socket path after an SSH tunnel respawn. Pre-12e
    /// the consumer captured a `PathBuf` at App::new time and
    /// would forever retry the stale path. 12e changed the
    /// signature to a `SocketPathProvider` closure that's
    /// re-invoked on each reconnect.
    #[test]
    fn manifest_watch_reconnects_to_new_socket_after_tunnel_respawn() {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let tmp = tempfile::tempdir().expect("tempdir");
        let socket1 = tmp.path().join("path-a.sock");
        let socket2 = tmp.path().join("path-b.sock");

        // Build a path_provider that returns `path-a` for the
        // first N calls, then `path-b` for the rest. Mirrors
        // the production case where an SSH tunnel respawn
        // moves the socket to a new random path.
        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = Arc::clone(&call_count);
        let socket1_clone = socket1.clone();
        let socket2_clone = socket2.clone();
        let provider: crate::host_pool::SocketPathProvider =
            Arc::new(move || {
                let n = call_count_clone.fetch_add(1, Ordering::SeqCst);
                // First 2 calls → path-a (the original).
                // 3rd+ calls → path-b (post-respawn).
                if n < 2 {
                    Some(socket1_clone.clone())
                } else {
                    Some(socket2_clone.clone())
                }
            });

        // No listener bound at either path → consumer's dial
        // fails on both. Wait until the provider has been
        // called at least 3 times (enough to have switched to
        // path-b at least once).
        let (event_tx, _event_rx) =
            std::sync::mpsc::channel::<crate::manifest_watch::ManifestEvent>();

        let provider_for_thread = Arc::clone(&provider);
        let _thread = std::thread::spawn(move || {
            // Run the consumer for ~3s then exit (the channel
            // disconnect will end it).
            let _ = std::thread::Builder::new()
                .name("test-watch".to_string())
                .spawn(move || {
                    crate::manifest_watch::run_consumer_with_provider(
                        &provider_for_thread,
                        &crate::host_pool::local_token_provider(),
                        cm_daemon::host_id::HostId::local(),
                        event_tx,
                    );
                });
        });

        // Wait for the provider to be called enough times to
        // have moved past path-a — proves the consumer
        // re-invokes the provider on each reconnect attempt.
        // The 1s backoff means waiting up to ~5s should
        // exercise 3-4 reconnect attempts.
        let deadline = std::time::Instant::now()
            + std::time::Duration::from_secs(8);
        let mut saw_path_b_query = false;
        while std::time::Instant::now() < deadline {
            if call_count.load(Ordering::SeqCst) >= 3 {
                saw_path_b_query = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            saw_path_b_query,
            "consumer must have called the path_provider at \
             least 3 times within 8s (proof that it re-fetches \
             the path on each reconnect, not just at startup); \
             actual calls: {}",
            call_count.load(Ordering::SeqCst),
        );

        // Also pin (structural) that the swap from path-a to
        // path-b actually flows through to the dial: the
        // provider's return value is what the consumer uses
        // for its connect attempt. We've already proven the
        // provider IS being re-called; the connect side is a
        // direct read of that return value (see
        // `run_consumer_with_provider`'s loop body). Bind
        // path-b on the SUT side as a final sanity check:
        // a real listener appears + we let the consumer's
        // next attempt succeed.
        let _listener_b = UnixListener::bind(&socket2).expect("bind b");
        // Drop the listener immediately — we're not actually
        // exchanging frames here. The point: the consumer
        // dialed it (or would; failure is also OK), without
        // crashing.
        let _ = _listener_b;
    }

    // ---------------------------------------------------------
    // 12e Round 2 reviewer findings: regression tests.
    // ---------------------------------------------------------

    /// 12e-r2 F1: when `active_host` is a non-default host,
    /// the daemon-spawn path MUST dial that host's socket, not
    /// the default host's. Pre-r2 `try_spawn_via_daemon` went
    /// through `default_handle()` while the resulting
    /// `TerminalSession.host_id` was tagged with `active_host`
    /// — every subsequent per-session RPC would then route to
    /// a daemon that had no record of the UID.
    ///
    /// Structural pin: assert `try_spawn_via_daemon`'s body
    /// routes through `host_pool.for_host(host_id)` (the new
    /// parameter), NOT `host_pool.default_handle()`. The
    /// `host_id` parameter must exist in the signature.
    #[test]
    fn spawn_via_daemon_routes_to_host_id_not_default() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        // Locate the function body bounded by the signature
        // line and the closing `}`.
        let sig = "pub fn try_spawn_via_daemon(";
        let start = src.find(sig).expect("must find sig");
        // Bound by the next `pub fn` / `fn ` at indent 4.
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    pub fn ")
            .or_else(|| rest[1..].find("\n    fn "))
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];

        // The function must accept `host_id: &cm_daemon::host_id::HostId`.
        assert!(
            body.contains("host_id: &cm_daemon::host_id::HostId"),
            "try_spawn_via_daemon signature MUST accept a \
             `host_id: &HostId` parameter so callers can pin \
             the spawn to a specific host; body:\n{}",
            body,
        );

        // The dial site must use for_host(host_id), NOT
        // default_handle().
        assert!(
            body.contains("host_pool.for_host(host_id)"),
            "try_spawn_via_daemon MUST route through \
             `host_pool.for_host(host_id)`; body:\n{}",
            body,
        );
        assert!(
            !body.contains("host_pool.default_handle()"),
            "try_spawn_via_daemon MUST NOT call \
             `host_pool.default_handle()` — that ignores the \
             caller's active_host choice (12e-r2 F1); body:\n{}",
            body,
        );

        // The two production callers (create_local_session,
        // spawn_session_on_workspace) must SNAPSHOT the host ONCE
        // at the top of the function and pass that snapshot through
        // to BOTH the spawn call AND the TerminalSession.host_id
        // assignment. Pin structurally — the markers are the
        // comments and the snapshot variable name.
        // create_local_session (A-n) snapshots the CHOSEN host param
        // (the host-picker choice, defaulting to active_host) — NOT
        // self.active_host directly.
        assert!(
            src.contains("passed in as `chosen_host`")
                && src.contains("Snapshot it ONCE here"),
            "create_local_session must snapshot the chosen host param once \
             for a new workspace",
        );
        // spawn_session_on_workspace (A-s) resolves the spawn host from the
        // WORKSPACE (its worktree's host), NOT the global active_host — host is
        // a workspace property; active_host only seeds new workspaces.
        assert!(
            src.contains(
                "Host is a property of the WORKSPACE, not the global active_host",
            ),
            "spawn_session_on_workspace must resolve the spawn host from the \
             workspace, not the global active_host",
        );
        // And the call sites pass &active_host (the snapshot).
        // migrate-tui-local Issue 3: a `transcript_path` arg
        // follows `&active_host,` now, so the needle is the
        // snapshot reference alone (with trailing comma).
        assert!(
            src.contains("&active_host,"),
            "create_local_session must pass &active_host to \
             try_spawn_via_daemon",
        );
    }

    /// 12e-r2 F2 (Option A): one watch consumer per
    /// configured host. A multi-host setup spawns N
    /// manifest.watch + N events.subscribe consumers, all live
    /// from startup, so sessions on any host get streaming
    /// events — independent of which host new sessions target
    /// (host is now a per-workspace attribute, not a global
    /// switch; DESIGN_REMOVE_GLOBAL_HOST.md).
    #[test]
    fn watch_consumers_one_per_configured_host() {
        let guard = crate::test_support::home_lock();
        let (app, _tmp) = build_app_with_hosts(
            &[("local", true), ("manager", false)],
            &guard,
        );
        // 2 hosts → 2 manifest + 2 workflow consumers.
        let manifest_n = app._manifest_watch_threads.len();
        let workflow_n = app._workflow_watch_threads.len();
        assert_eq!(
            manifest_n, 2,
            "multi-host setup MUST spawn one manifest.watch \
             consumer per host (12e-r2 F2 Option A); got {} \
             for {} hosts",
            manifest_n,
            app.hosts.hosts.len(),
        );
        assert_eq!(
            workflow_n, 2,
            "multi-host setup MUST spawn one events.subscribe \
             consumer per host",
        );

        // None of the threads should have died on their own
        // (consumers loop forever; they only exit on channel
        // disconnect or process exit). `is_finished` returns
        // true only if the thread has exited.
        for (i, t) in app._manifest_watch_threads.iter().enumerate() {
            assert!(
                !t.is_finished(),
                "manifest watch consumer #{} should be alive",
                i,
            );
        }
        for (i, t) in app._workflow_watch_threads.iter().enumerate() {
            assert!(
                !t.is_finished(),
                "workflow watch consumer #{} should be alive",
                i,
            );
        }
    }

    /// 12e-r2 F2: single-host setup still gets exactly one
    /// consumer of each type. Pre-r2 it was also one
    /// consumer, so this is a no-overhead regression-pin.
    #[test]
    fn watch_consumers_single_host_count_is_one() {
        let guard = crate::test_support::home_lock();
        let (app, _tmp) = build_app_with_hosts(
            &[("local", true)],
            &guard,
        );
        assert_eq!(app._manifest_watch_threads.len(), 1);
        assert_eq!(app._workflow_watch_threads.len(), 1);
    }

    // ---------------------------------------------------------
    // 12e Round 3 reviewer findings.
    // ---------------------------------------------------------

    /// 12e-r8 F1 (named acceptance): `spawn_managed_session`
    /// MUST derive its target host from the CALLER's
    /// `host_id` (resolved via `resolve_caller_host`). An
    /// agent's spawn rights belong to the agent's context —
    /// same shape as Unix `fork()` inheriting the parent's cwd.
    ///
    /// Historically the guard gated on the (now-removed) global
    /// `active_host`, so an operator viewing a non-local host
    /// could fail-fast a local-rooted agent's `start_session`
    /// even though `spawn on local where caller lives` was the
    /// right answer. With the global host retired
    /// (DESIGN_REMOVE_GLOBAL_HOST.md) the host is derived purely
    /// from the caller's session — this pins that.
    #[test]
    fn mcp_start_session_inherits_caller_host() {
        use cm_daemon::host_id::HostId;

        let src = crate::app::APP_SRC_FOR_SCAN;

        // Structural: resolve_caller_host helper exists +
        // walks self.workspaces.sessions to find the caller.
        let resolver_sig =
            "pub(crate) fn resolve_caller_host(\n        &self,\n        caller_uid: &str,\n    ) -> std::io::Result<cm_daemon::host_id::HostId>";
        assert!(
            src.contains(resolver_sig),
            "resolve_caller_host helper must exist with the \
             expected signature (12e-r8 F1)",
        );

        // Structural: spawn_managed_session uses caller_host,
        // NOT active_host.
        let sig = "pub fn spawn_managed_session(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    pub fn ")
            .or_else(|| rest[1..].find("\n    pub(crate) fn "))
            .or_else(|| rest[1..].find("\n    fn "))
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("let caller_host = self.resolve_caller_host(caller_uid)?"),
            "spawn_managed_session must resolve caller_host \
             via resolve_caller_host (12e-r8 F1); body:\n{}",
            body,
        );
        assert!(
            body.contains("guard_local_host_only(&caller_host, \"MCP `start_session`\")"),
            "guard MUST check caller_host, not active_host",
        );
        assert!(
            body.contains("&caller_host,") &&
            body.contains("host_id: caller_host.clone()"),
            "spawn must pass &caller_host to try_spawn_via_daemon \
             AND tag the new session with caller_host.clone()",
        );
        // Regression pin: the active_host snapshot is gone.
        assert!(
            !body.contains("let active_host = self.active_host.clone();"),
            "spawn_managed_session MUST NOT snapshot \
             self.active_host (12e-r8 F1 — pre-r8 the guard \
             gated on UI state, rejecting local-rooted agent \
             spawns when operator was viewing manager)",
        );

        // Runtime: a local-rooted caller resolves to local and
        // the spawn routes there — derived purely from the
        // caller's own session, no global host in the picture.
        let guard = crate::test_support::home_lock();
        let (mut app, _tmp) = build_app_with_hosts(
            &[("local", true), ("manager", false)],
            &guard,
        );

        // Plant a TUI session with host_id=local as the
        // caller. Use a workspace with a worktree so
        // spawn_managed_session gets past the worktree
        // lookup before we observe the guard outcome.
        let tmpdir = tempfile::tempdir().expect("worktree tempdir");
        let mut caller_ts = make_simple_session_with_uid(
            "caller-local-uid".into(),
            "caller",
            "bash",
            crate::session::Session::new(
                "/bin/true",
                &[],
                80,
                24,
                None,
                HashMap::new(),
                None,
            )
            .expect("dummy session"),
            None,
        );
        caller_ts.host_id = HostId::local();
        app.workspaces.push(Workspace {
            org: None,
            color: None,
            pinned: false,
            id: "ws-local-caller".into(),
            name: "ws-local-caller".into(),
            is_closed: false,
            is_cloud: false,
            repo_url: None,
            worktree_path: Some(tmpdir.path().to_path_buf()),
            main_repo_path: None,
            worker_vm: None,
            worker_zone: None,
            host_id: cm_daemon::host_id::HostId::local(),
            sessions: vec![caller_ts],
            tombstones: Vec::new(),
        });

        // Sanity: resolver picks up the planted caller's
        // host (local), not active_host (manager).
        let resolved = app
            .resolve_caller_host("caller-local-uid")
            .expect("resolver must find planted caller");
        assert_eq!(
            resolved,
            HostId::local(),
            "resolve_caller_host MUST return the caller's \
             pinned host_id, NOT active_host",
        );

        // Symmetric: unknown caller → NotFound error.
        let missing = app.resolve_caller_host("ghost-uid");
        assert!(
            missing.is_err(),
            "resolve_caller_host on a missing uid MUST error",
        );

        // End-to-end: spawn_managed_session WOULD NOT
        // fail-fast on a local-rooted caller despite
        // active_host=manager. Calling the real spawn
        // requires a working PTY + daemon socket — out of
        // scope for a unit test. The structural pins above
        // cover that the function consults caller_host, not
        // active_host.
        drop(guard);
    }


    /// 12e-r4 F1.1 / 12e-r5 F2: `try_spawn_via_daemon` MUST
    /// accept the design-doc-correct wire vocabulary
    /// `"claude-code"` as an alias for internal-legacy
    /// `"claude"`. Round 4 added the alias inline in TWO
    /// match sites; round 5 collapsed it to a single
    /// `normalize_session_type_to_internal` helper called
    /// ONCE at the top of `try_spawn_via_daemon` — so all
    /// downstream consumers (argv match, wire_session_type
    /// mapping, memory_cap_for lookup) consult the same
    /// internal form.
    #[test]
    fn mcp_start_session_with_claude_code_type_routes_to_daemon() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        // The single-helper normalize function must exist
        // and explicitly map "claude-code" → "claude".
        let norm_sig = "fn normalize_session_type_to_internal(";
        let norm_start = src.find(norm_sig).expect(
            "normalize_session_type_to_internal helper must exist",
        );
        let norm_rest = &src[norm_start..];
        let norm_end = norm_rest[1..]
            .find("\n}\n")
            .map(|i| 1 + i + 2)
            .unwrap_or(norm_rest.len());
        let norm_body = &norm_rest[..norm_end];
        assert!(
            norm_body.contains("\"claude-code\" => \"claude\""),
            "normalize_session_type_to_internal must map \
             \"claude-code\" to \"claude\" (12e-r5 F2); \
             body:\n{}",
            norm_body,
        );

        // migrate-tui-local: the daemon-routing body moved
        // from `App::try_spawn_via_daemon` (which is now a
        // thin wrapper) to the free helper
        // `try_spawn_via_daemon_with_deps`. Inspect the free
        // helper's body for the normalize-once / consult-
        // internal-everywhere invariants.
        let sig = "pub(crate) fn try_spawn_via_daemon_with_deps(";
        let start = src.find(sig).expect(
            "try_spawn_via_daemon_with_deps free helper must exist",
        );
        let rest = &src[start..];
        let end = rest[1..]
            .find("\npub ")
            .or_else(|| rest[1..].find("\nfn "))
            .or_else(|| rest[1..].find("\nimpl "))
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];

        // The function MUST call the normalize helper once
        // and capture as `internal_session_type`.
        assert!(
            body.contains(
                "let internal_session_type = normalize_session_type_to_internal(session_type)",
            ),
            "try_spawn_via_daemon_with_deps must call \
             normalize_session_type_to_internal ONCE at the \
             top and capture as `internal_session_type` \
             (12e-r5 F2); body:\n{}",
            body,
        );

        // All three downstream sites — argv match,
        // wire_session_type match, and memory_cap_for lookup
        // — MUST consult `internal_session_type`, NOT the raw
        // `session_type`.
        assert!(
            body.contains("let argv_result = match internal_session_type"),
            "argv match must consult internal_session_type",
        );
        assert!(
            body.contains("let wire_session_type = match internal_session_type"),
            "wire_session_type match must consult internal_session_type",
        );
        assert!(
            body.contains("memory_cap_for(internal_session_type)"),
            "memory_cap_for lookup MUST use internal_session_type \
             — pre-r5 it consulted raw session_type, producing \
             a bogus `CM_SESSION_MEM_SOFT_CLAUDE-CODE` env var \
             lookup that always missed",
        );

        // Regression pin: no raw-`session_type` consumer
        // remains for the cap-lookup.
        assert!(
            !body.contains("memory_cap_for(session_type)"),
            "memory_cap_for MUST NOT use the raw session_type \
             (12e-r5 F2 regression pin)",
        );
    }

    /// 12e-r5 F2: structural pin on the per-engine
    /// `memory_cap_for` env-var lookup using the normalized
    /// (internal) vocabulary. This is the regression-pin for
    /// "claude-code" → `CM_SESSION_MEM_SOFT_CLAUDE` (not
    /// `CM_SESSION_MEM_SOFT_CLAUDE-CODE`). The actual env-var
    /// resolution is covered by existing `config` cap tests;
    /// what this pins is that the call site here uses the
    /// internal form.
    #[test]
    fn mcp_start_session_claude_code_uses_claude_memory_cap_env_vars() {
        let src = crate::app::APP_SRC_FOR_SCAN;
        // migrate-tui-local: inspect the free helper, not the
        // App method (which is now a thin wrapper).
        let sig = "pub(crate) fn try_spawn_via_daemon_with_deps(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\npub ")
            .or_else(|| rest[1..].find("\nfn "))
            .or_else(|| rest[1..].find("\nimpl "))
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("memory_cap_for(internal_session_type)"),
            "cap lookup must use the normalized internal \
             vocabulary so an MCP `start_session(type=\
             \"claude-code\")` resolves the same cap env vars \
             as `type=\"claude\"`",
        );
    }

    /// 12e-r5 F1 + r6 (shared helper): `spawn_managed_session`
    /// MUST refuse to spawn when `active_host != HostId::local()`.
    /// Round 5 inlined the guard; round 6 collapsed it into
    /// the shared `guard_local_host_only` helper so every
    /// spawn site uses the same message format. Test pins the
    /// helper-call shape and the runtime behavior.
    /// 12e-r8 F1 (renamed from r5's `..._for_non_local_active_host`):
    /// `spawn_managed_session` MUST refuse the spawn when
    /// the CALLER's host_id is non-local. The pre-r8 form
    /// gated on `active_host`; round 8 routes through the
    /// caller's pinned host (resolved via
    /// `resolve_caller_host`).
    #[test]
    fn mcp_start_session_fails_fast_for_non_local_caller_host() {
        use cm_daemon::host_id::HostId;

        let src = crate::app::APP_SRC_FOR_SCAN;

        let sig = "pub fn spawn_managed_session(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    pub fn ")
            .or_else(|| rest[1..].find("\n    pub(crate) fn "))
            .or_else(|| rest[1..].find("\n    fn "))
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];

        // Structural pin: guard on caller_host.
        assert!(
            body.contains(
                "guard_local_host_only(&caller_host, \"MCP `start_session`\")",
            ),
            "spawn_managed_session must call \
             guard_local_host_only(&caller_host, ...) — \
             route through the CALLER's host, not active_host \
             (12e-r8 F1); body:\n{}",
            body,
        );

        // Ordering: the resolve + guard MUST precede
        // `try_spawn_via_daemon`.
        let resolve_idx = body
            .find("let caller_host = self.resolve_caller_host(caller_uid)?")
            .expect("resolve_caller_host call not found");
        let guard_idx = body
            .find("guard_local_host_only(&caller_host,")
            .expect("guard call not found");
        let spawn_idx = body
            .find("self.try_spawn_via_daemon(")
            .expect("try_spawn_via_daemon call not found");
        assert!(
            resolve_idx < guard_idx && guard_idx < spawn_idx,
            "resolve_caller_host MUST precede guard MUST \
             precede try_spawn_via_daemon — got resolve={}, \
             guard={}, spawn={}",
            resolve_idx,
            guard_idx,
            spawn_idx,
        );

        // Runtime: plant a CALLER pinned to manager; the
        // spawn MUST fail-fast — the guard keys off the
        // caller's own host_id.
        let guard = crate::test_support::home_lock();
        let (mut app, _tmp) = build_app_with_hosts(
            &[("local", true), ("manager", false)],
            &guard,
        );

        let tmpdir = tempfile::tempdir().expect("worktree tempdir");
        let mut caller_ts = make_simple_session_with_uid(
            "caller-on-manager".into(),
            "caller",
            "bash",
            crate::session::Session::new(
                "/bin/true",
                &[],
                80,
                24,
                None,
                HashMap::new(),
                None,
            )
            .expect("dummy session"),
            None,
        );
        caller_ts.host_id = HostId::new("manager");
        app.workspaces.push(Workspace {
            org: None,
            color: None,
            pinned: false,
            id: "ws-mgr-caller".into(),
            name: "ws-mgr-caller".into(),
            is_closed: false,
            is_cloud: false,
            repo_url: None,
            worktree_path: Some(tmpdir.path().to_path_buf()),
            main_repo_path: None,
            worker_vm: None,
            worker_zone: None,
            host_id: cm_daemon::host_id::HostId::local(),
            sessions: vec![caller_ts],
            tombstones: Vec::new(),
        });
        let result = app.spawn_managed_session(
            app.workspaces.len() - 1,
            "caller-on-manager",
            "claude",
            "test-label",
            None,
            None,
            false,
            None,
            None,
        );
        match result {
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("manager"),
                    "error must name the offending host; got: {}",
                    msg,
                );
                assert!(
                    msg.contains("MCP `start_session`"),
                    "error must name the op; got: {}",
                    msg,
                );
            }
            Ok(uid) => panic!(
                "spawn_managed_session MUST fail when caller's \
                 host_id is non-local; got Ok({})",
                uid,
            ),
        }
        drop(guard);
    }

    /// 12e-r6: the shared `guard_local_host_only` helper
    /// MUST exist with the expected signature + error
    /// content. Every fail-fast spawn site uses it; this
    /// pins the helper itself so a refactor that renames or
    /// inlines it back trips clearly.
    #[test]
    fn guard_local_host_only_helper_exists() {
        let src = crate::app::APP_SRC_FOR_SCAN;
        assert!(
            src.contains(
                "pub(crate) fn guard_local_host_only(\n    host_id: &cm_daemon::host_id::HostId,\n    op_name: &str,\n) -> std::io::Result<()>",
            ),
            "shared `guard_local_host_only` helper must exist \
             with the expected signature (12e-r6)",
        );
        // The body must surface Phase 3 / slice 12g in the
        // error message so operators have a clear pointer
        // when the guard fires.
        let sig = "pub(crate) fn guard_local_host_only(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n}\n")
            .map(|i| 1 + i + 2)
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("daemon/NOTES.md slice 12g")
                || body.contains("Phase 3"),
            "guard helper's error message must point at the \
             follow-up slice; body:\n{}",
            body,
        );
        // Local host MUST pass the guard.
        assert!(
            body.contains(
                "if host_id == &cm_daemon::host_id::HostId::local()",
            ),
            "guard must allow local host (return Ok) and \
             only fail on non-local",
        );
    }

    /// 12e-r6 F1: `create_local_session` (A-n) MUST call the
    /// shared guard BEFORE worktree creation. Pre-r6 a
    /// non-local active_host would proceed through worktree
    /// creation, then fail at the daemon spawn — leaving an
    /// orphan worktree on disk.
    #[test]
    fn create_local_session_fails_fast_before_worktree() {
        let src = crate::app::APP_SRC_FOR_SCAN;
        let sig = "fn create_local_session(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(rest[1..].find("\n    pub fn "))
            .chain(rest[1..].find("\n    pub(crate) fn "))
            .chain(rest[1..].find("\n    pub(super) fn "))
            .chain(rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];

        // Phase 3 (remote-session-execution): the local-only guard was
        // replaced by a remote-host DISPATCH. A non-local active host MUST
        // route to `create_remote_session` BEFORE any local worktree / spawn
        // work — otherwise a remote A-n would build a local worktree (orphan
        // dir) and a local spawn it can't use.
        assert!(
            body.contains("self.create_remote_session("),
            "create_local_session must dispatch a non-local active host to \
             create_remote_session; body:\n{}",
            body,
        );
        let dispatch_idx = body
            .find("if active_host != crate::hosts::HostId::local()")
            .expect("remote-host dispatch not found");
        let worktree_idx = body
            .find("worktree::create_worktree(")
            .expect("worktree::create_worktree call not found");
        assert!(
            dispatch_idx < worktree_idx,
            "remote dispatch (at byte {}) MUST precede \
             worktree::create_worktree (at byte {}) — otherwise a remote-host \
             A-n leaves an orphan local worktree dir",
            dispatch_idx,
            worktree_idx,
        );
        let spawn_idx = body
            .find("self.try_spawn_via_daemon(")
            .expect("try_spawn_via_daemon call not found");
        assert!(
            dispatch_idx < spawn_idx,
            "remote dispatch must precede try_spawn_via_daemon (the local path)",
        );
    }

    /// 12e-r6 F1: `spawn_session_on_workspace` (A-s) MUST
    /// call the shared guard before any spawn work.
    #[test]
    fn spawn_session_on_workspace_fails_fast_for_non_local_host() {
        let src = crate::app::APP_SRC_FOR_SCAN;
        let sig = "fn spawn_session_on_workspace(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(rest[1..].find("\n    pub fn "))
            .chain(rest[1..].find("\n    pub(crate) fn "))
            .chain(rest[1..].find("\n    pub(super) fn "))
            .chain(rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];

        // Phase 3 (remote-session-execution): the local-only guard was
        // replaced by a remote-host DISPATCH on the WORKSPACE's resolved spawn
        // host (host is a workspace property, not the global active_host). A
        // remote-hosted workspace MUST route to `add_remote_session` BEFORE the
        // local spawn path.
        assert!(
            body.contains("self.add_remote_session("),
            "spawn_session_on_workspace must dispatch a remote-hosted workspace \
             to add_remote_session; body:\n{}",
            body,
        );
        let dispatch_idx = body
            .find("if spawn_host != crate::hosts::HostId::local()")
            .expect("remote-host dispatch not found");
        let spawn_idx = body
            .find("self.try_spawn_via_daemon(")
            .expect("try_spawn_via_daemon call not found");
        assert!(
            dispatch_idx < spawn_idx,
            "remote dispatch must precede try_spawn_via_daemon (the local path)",
        );
    }

    /// Phase 4 (remote-session-execution): the 12e-r7 local-only
    /// `guard_local_host_only(&entry.host_id, ...)` SKIP in
    /// `restore_sessions` is replaced by a remote REATTACH branch:
    /// a non-local entry routes to `try_reattach_remote_session`
    /// (which attaches over its host's socket, ungated) and, on
    /// failure, PRESERVES the raw entry in `skipped_manifest_entries`
    /// (the 12e-r7 F1 data-loss protection is retained). The local
    /// path (`spawn_restored_session`) is untouched.
    #[test]
    fn restore_sessions_reattaches_remote_else_preserves() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        let sig = "fn restore_sessions(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(rest[1..].find("\n    pub fn "))
            .chain(rest[1..].find("\n    pub(crate) fn "))
            .chain(rest[1..].find("\n    pub(super) fn "))
            .chain(rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];

        // The local-only SKIP guard is GONE — a non-local entry is no
        // longer fail-fast-skipped; it reattaches.
        assert!(
            !body.contains("guard_local_host_only(&entry.host_id")
                && !body.contains(
                    "guard_local_host_only(\n                        &entry.host_id,",
                ),
            "Phase 4 removes the local-only restore skip guard on \
             entry.host_id (replaced by a remote reattach branch); body:\n{}",
            body,
        );

        // Structural pin: a non-local entry routes to the remote reattach
        // helper.
        assert!(
            body.contains("self.try_reattach_remote_session("),
            "restore_sessions must reattach a non-local entry via \
             try_reattach_remote_session; body:\n{}",
            body,
        );
        let remote_branch_idx = body
            .find("if entry.host_id != cm_daemon::host_id::HostId::local()")
            .expect("remote-entry branch not found");
        let spawn_idx = body
            .find("self.spawn_restored_session(")
            .expect("spawn_restored_session (local path) call not found");
        assert!(
            remote_branch_idx < spawn_idx,
            "the remote reattach branch must precede the local \
             spawn_restored_session path",
        );

        // The reattach-failure path MUST preserve the raw entry in
        // `skipped_manifest_entries` — the 12e-r7 F1 data-loss protection,
        // retained (a remote session that can't be reattached is preserved,
        // never dropped, since remote re-spawn from restore is out of scope).
        assert!(
            body.contains("self.skipped_manifest_entries"),
            "restore_sessions must preserve a non-reattachable remote entry \
             in skipped_manifest_entries (no data-loss regression); body:\n{}",
            body,
        );

        // Phase 4 startup-freeze fix — local-path-unchanged structural pin:
        // the deferral that moves blocking remote dials off the main thread is
        // gated on `self.host_pool.dial_may_block(...)` and lives INSIDE the
        // non-local remote branch (after `remote_branch_idx`, before the local
        // `spawn_restored_session`). So a LOCAL entry — which never enters the
        // remote branch — can never be deferred or queued: the local restore
        // path is byte-for-byte unchanged.
        let defer_idx = body
            .find("self.host_pool.dial_may_block(&entry.host_id)")
            .expect(
                "restore_sessions must gate the off-main-thread deferral on \
                 host_pool.dial_may_block",
            );
        assert!(
            remote_branch_idx < defer_idx && defer_idx < spawn_idx,
            "the dial_may_block deferral must sit inside the non-local remote \
             branch (so local entries never reach it)",
        );
        assert!(
            body.contains("self.pending_remote_reattach.push("),
            "the deferral must queue the entry in pending_remote_reattach for \
             the background-warmed reattach",
        );
    }

    /// 12e-r7 F1 (named acceptance): the round-6 restore
    /// guard caused a data-loss regression — entries with
    /// non-local `host_id` were filtered out at restore
    /// AND `save_session_manifest` only serialized live
    /// `ws.sessions`, so the next save dropped them from
    /// disk forever. Round 7 fixes this by preserving the
    /// raw ManifestEntry in `App.skipped_manifest_entries`
    /// and appending those entries during save.
    ///
    /// End-to-end: write a manifest with a remote-pinned
    /// entry, restore, save, re-load, assert the remote-
    /// pinned entry is still there with all fields intact.
    #[test]
    fn spawn_restored_session_skip_preserves_manifest_entry_across_save_cycle() {
        use cm_daemon::host_id::HostId;
        use cm_daemon::manifest::{
            Manifest, ManifestEntry, ManifestWorkspace,
        };

        let guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).expect("create .cm");

        // Build a manifest containing a workspace with TWO
        // sessions: one local (will restore via fail-fast-OK
        // path → live state), one pinned to `manager` (will
        // be skipped + preserved).
        let mut workspaces = HashMap::new();
        let local_entry = ManifestEntry {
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
            memory_cap_soft_bytes: None,
            memory_cap_hard_bytes: None,
            cgroup_prefix: None,
            uid: "uid-local".into(),
            managed_by_uid: None,
            generation: 0,
            label: "local-sess".into(),
            session_type: "bash".into(),
            transcript_id: None,
            hidden: false,
            idle_timeout_secs: 0,
            burst_threshold: 0,
            workflow_run_id: None,
            workflow_role: None,
            continuous_task_id: None,
            task_id: None,
            notify_on_idle: false,
            global_perms: false,
            seeded_from_snapshot: None,
            last_exit: None,
            host_id: HostId::local(),
        };
        let remote_entry = ManifestEntry {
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
            memory_cap_soft_bytes: None,
            memory_cap_hard_bytes: None,
            cgroup_prefix: None,
            uid: "uid-remote".into(),
            managed_by_uid: Some("agent-X".into()),
            generation: 7,
            label: "manager-sess".into(),
            session_type: "claude".into(),
            transcript_id: Some("sid-deadbeef".into()),
            hidden: true,
            idle_timeout_secs: 90,
            burst_threshold: 3,
            workflow_run_id: Some("wf_abc".into()),
            workflow_role: Some("worker".into()),
            continuous_task_id: None,
            task_id: Some("task_xyz".into()),
            notify_on_idle: true,
            seeded_from_snapshot: Some("snap1".into()),
            last_exit: None,
            host_id: HostId::new("manager"),
            global_perms: false,
        };
        let ws = ManifestWorkspace {
            org: None,
            color: None,
            pinned: false,
            id: "ws-acc".into(),
            name: "ws-acc".into(),
            is_closed: false,
            is_cloud: false,
            worktree_path: None,
            main_repo_path: None,
            repo_url: None,
            worker_vm: None,
            worker_zone: None,
            host_id: cm_daemon::host_id::HostId::local(),
            sessions: vec![local_entry.clone(), remote_entry.clone()],
            tombstones: Vec::new(),
        };
        workspaces.insert(ws.id.clone(), ws);
        let manifest = Manifest {
            unknown_session_preferences: Vec::new(),
            conflicted_session_preferences: Vec::new(),
            messaging_names: Default::default(),
            task_colors: Default::default(),
            folded_tasks: Default::default(),
            folded_divisions: Default::default(),
            folded_org: Default::default(),
            workspaces,
            bindings: HashMap::new(),
            agent_task_edges: HashMap::new(),
            view: Some("status".to_string()),
            hide_continuous: false,
            continuous_column_on: false,
            hide_keybinding_helper: false,
            sections: Vec::new(),
            workspace_sections: HashMap::new(),
            workspace_display_anchors: HashMap::new(),
            member_sections: HashMap::new(),
            member_section_migration_done: false,
            member_section_migration_issues: Vec::new(),
            pending_member_sections: HashMap::new(),
            fallback_only_workspace_sections: Default::default(),
            sidebar_receipts: HashMap::new(),
            auto_close_workspaces: Vec::new(),
        };
        std::fs::write(
            cm_dir.join("tui-sessions.json"),
            serde_json::to_string(&manifest).expect("ser"),
        )
        .expect("write manifest");

        // Also write a hosts.toml so `manager` is a valid
        // host id in the App's pool (otherwise the App might
        // fall back to local-only and the guard wouldn't
        // distinguish the two entries).
        std::fs::write(
            cm_dir.join("hosts.toml"),
            r#"
[[host]]
name = "local"
transport = "unix"
socket = "/tmp/local-test.sock"
default = true

[[host]]
name = "manager"
transport = "ssh-unix"
ssh_host = "manager-host"
remote_socket = "/remote/manager.sock"
"#,
        )
        .expect("write hosts.toml");

        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", tmp.path());
        }

        // App::new doesn't call restore_sessions (it's
        // triggered later by `drain_backend_events` on the
        // first `TasksUpdated` event). For this test we
        // invoke it directly.
        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        app.restore_sessions();

        // Verify the skipped entry was preserved in App state.
        let skipped = app
            .skipped_manifest_entries
            .get("ws-acc")
            .expect("ws-acc entry must have skipped sessions");
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].uid, "uid-remote");
        assert_eq!(skipped[0].host_id, HostId::new("manager"));

        // Now drive a save_session_manifest. The remote entry
        // MUST round-trip back to disk.
        //
        // `save_session_manifest` no-ops until `sessions_restored` is set
        // (the guard that prevents the "lost sessions on restart" clobber).
        // Production reaches restore via `maybe_restore_sessions`, which sets
        // the flag; this test calls `restore_sessions` directly, so set it
        // explicitly here — otherwise the save is skipped and this test would
        // pass spuriously off the still-present original file.
        app.sessions_restored = true;
        app.save_session_manifest();
        app.flush_session_manifest().unwrap();

        // Re-load and verify the remote entry is intact.
        let reloaded_bytes = std::fs::read_to_string(
            cm_dir.join("tui-sessions.json"),
        )
        .expect("read after save");
        let reloaded: Manifest = serde_json::from_str(&reloaded_bytes)
            .expect("parse manifest after save");
        let reloaded_ws = reloaded
            .workspaces
            .get("ws-acc")
            .expect("ws-acc must be in the reloaded manifest");
        let reloaded_remote = reloaded_ws
            .sessions
            .iter()
            .find(|e| e.uid == "uid-remote")
            .expect(
                "remote-pinned entry uid-remote MUST round-trip \
                 through the save — round-6's drop-and-overwrite \
                 was the data-loss regression this test pins",
            );
        // Pin every load-bearing field — full structural
        // equality on the entry that was skipped + saved.
        assert_eq!(reloaded_remote.uid, remote_entry.uid);
        assert_eq!(
            reloaded_remote.managed_by_uid,
            remote_entry.managed_by_uid,
        );
        assert_eq!(reloaded_remote.generation, remote_entry.generation);
        assert_eq!(reloaded_remote.label, remote_entry.label);
        assert_eq!(
            reloaded_remote.session_type,
            remote_entry.session_type,
        );
        assert_eq!(
            reloaded_remote.transcript_id,
            remote_entry.transcript_id,
        );
        assert_eq!(reloaded_remote.hidden, remote_entry.hidden);
        assert_eq!(
            reloaded_remote.idle_timeout_secs,
            remote_entry.idle_timeout_secs,
        );
        assert_eq!(
            reloaded_remote.burst_threshold,
            remote_entry.burst_threshold,
        );
        assert_eq!(
            reloaded_remote.workflow_run_id,
            remote_entry.workflow_run_id,
        );
        assert_eq!(
            reloaded_remote.workflow_role,
            remote_entry.workflow_role,
        );
        assert_eq!(reloaded_remote.task_id, remote_entry.task_id);
        assert_eq!(
            reloaded_remote.notify_on_idle,
            remote_entry.notify_on_idle,
        );
        assert_eq!(
            reloaded_remote.seeded_from_snapshot,
            remote_entry.seeded_from_snapshot,
        );
        assert_eq!(reloaded_remote.host_id, remote_entry.host_id);

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        drop(guard);
    }

    /// Regression: `save_session_manifest` MUST NOT overwrite the on-disk
    /// manifest before `restore_sessions` has hydrated `self.workspaces`.
    ///
    /// This is the "lost sessions / lost workspaces on restart" bug. On
    /// startup `self.workspaces` is empty (or holds only the live agent
    /// sessions adoption surfaced); because the writer does a FULL REPLACE,
    /// any save before restore clobbered the real manifest down to that
    /// partial view. The guard turns such a save into a no-op until
    /// `sessions_restored` is set (by `maybe_restore_sessions`).
    #[test]
    fn save_session_manifest_noops_before_restore_so_manifest_is_not_clobbered() {
        use cm_daemon::manifest::{Manifest, ManifestWorkspace};

        let guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).expect("create .cm");

        // A real, multi-workspace manifest already on disk — the state a
        // restart must preserve.
        let mut workspaces = HashMap::new();
        for id in ["ws-keep-1", "ws-keep-2"] {
            workspaces.insert(
                id.to_string(),
                ManifestWorkspace {
                    org: None,
                    color: None,
                    pinned: false,
                    id: id.to_string(),
                    name: id.to_string(),
                    is_closed: false,
                    is_cloud: false,
                    worktree_path: None,
                    main_repo_path: None,
                    repo_url: None,
                    worker_vm: None,
                    worker_zone: None,
                    host_id: cm_daemon::host_id::HostId::local(),
                    sessions: vec![],
                    tombstones: vec![],
                },
            );
        }
        let on_disk = Manifest {
            unknown_session_preferences: Vec::new(),
            conflicted_session_preferences: Vec::new(),
            messaging_names: Default::default(),
            task_colors: Default::default(),
            folded_tasks: Default::default(),
            folded_divisions: Default::default(),
            folded_org: Default::default(),
            workspaces,
            bindings: HashMap::new(),
            agent_task_edges: HashMap::new(),
            view: Some("task".to_string()),
            hide_continuous: false,
            continuous_column_on: false,
            hide_keybinding_helper: false,
            sections: Vec::new(),
            workspace_sections: HashMap::new(),
            workspace_display_anchors: HashMap::new(),
            member_sections: HashMap::new(),
            member_section_migration_done: false,
            member_section_migration_issues: Vec::new(),
            pending_member_sections: HashMap::new(),
            fallback_only_workspace_sections: Default::default(),
            sidebar_receipts: HashMap::new(),
            auto_close_workspaces: Vec::new(),
        };
        std::fs::write(
            cm_dir.join("tui-sessions.json"),
            serde_json::to_string(&on_disk).expect("ser"),
        )
        .expect("write manifest");

        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", tmp.path());
        }

        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        // App::new must NOT have restored yet — restore is driven from the
        // main loop via `maybe_restore_sessions`.
        assert!(!app.sessions_restored, "fresh App must not be pre-restored");

        // Mimic the clobber trigger: a single fresh workspace lands in live
        // state (as adoption would mint) and a save fires BEFORE restore.
        app.workspaces.push(Workspace {
            org: None,
            color: None,
            pinned: false,
            id: "ws-fresh-adopted".into(),
            name: "agent: phantom".into(),
            is_closed: false,
            is_cloud: false,
            repo_url: None,
            worktree_path: None,
            main_repo_path: None,
            worker_vm: None,
            worker_zone: None,
            host_id: cm_daemon::host_id::HostId::local(),
            sessions: vec![],
            tombstones: vec![],
        });
        app.save_session_manifest();
        app.flush_session_manifest().unwrap();

        // The on-disk manifest MUST be untouched — the two real workspaces
        // survive, the phantom did NOT replace them.
        let reloaded: Manifest = serde_json::from_str(
            &std::fs::read_to_string(cm_dir.join("tui-sessions.json")).expect("read"),
        )
        .expect("parse");
        assert!(
            reloaded.workspaces.contains_key("ws-keep-1")
                && reloaded.workspaces.contains_key("ws-keep-2"),
            "pre-restore save clobbered the manifest: {:?}",
            reloaded.workspaces.keys().collect::<Vec<_>>(),
        );
        assert!(
            !reloaded.workspaces.contains_key("ws-fresh-adopted"),
            "pre-restore save must be a no-op, not a partial write",
        );

        // After the flag flips (what `maybe_restore_sessions` does), saves
        // resume and persist live state.
        app.sessions_restored = true;
        app.save_session_manifest();
        app.flush_session_manifest().unwrap();
        let reloaded2: Manifest = serde_json::from_str(
            &std::fs::read_to_string(cm_dir.join("tui-sessions.json")).expect("read2"),
        )
        .expect("parse2");
        assert!(
            reloaded2.workspaces.contains_key("ws-fresh-adopted"),
            "post-restore save must persist live workspaces",
        );

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        drop(guard);
    }

    /// 12e-r7 F2: `launch_from_plan` (A-n "Reports to", creating
    /// a new workspace + worktree) MUST call the shared
    /// guard BEFORE worktree creation. Same orphan-disk
    /// rationale as round-6 F1 for `create_local_session`.
    #[test]
    fn planning_remote_launch_does_not_touch_local_files_when_offline() {
        let guard = crate::test_support::home_lock();
        let (mut app, tmp) = build_app_with_hosts(&[("local", false), ("manager", true)], &guard);
        app.config.repos.insert("example".into(), "https://github.com/example/example.git".into());
        app.launch_from_plan("example", "fresh-task", "prompt", None, false, "task-1", None,
            false, "codex", &HostId::new("manager"), None,
            None,);
        assert!(app.workspaces.is_empty());
        assert!(!tmp.path().join(".cm/worktrees").exists());
        app.start_new_session();
        assert!(matches!(&app.input_mode, InputMode::NewSession { host_id, .. } if *host_id == HostId::new("manager")));
    }

    /// 12e-r4 F1.2: `spawn_managed_session` MUST take the
    /// transcript-baseline snapshot (`pending_jsonl_files`)
    /// BEFORE the call to `try_spawn_via_daemon`. Pre-r4 the
    /// snapshot ran AFTER the spawn — the new agent's
    /// transcript JSONL (created within ms of spawn) was
    /// already in the baseline, so the detector treated it
    /// as preexisting and never bound transcript_id;
    /// `resolve_authorized_session` would then return
    /// `pending` forever.
    #[test]
    fn mcp_start_session_takes_transcript_baseline_before_spawn() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        let sig = "pub fn spawn_managed_session(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    pub fn ")
            .or_else(|| rest[1..].find("\n    pub(crate) fn "))
            .or_else(|| rest[1..].find("\n    fn "))
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];

        // Find the offsets of the baseline snapshot (where
        // the engine-keyed Self::list_*_files call lives) and
        // the daemon-spawn call site. Snapshot MUST precede
        // spawn.
        let baseline_marker = "Self::list_jsonl_files(&worktree_path)";
        let spawn_marker = "self.try_spawn_via_daemon(";
        let baseline_idx = body
            .find(baseline_marker)
            .expect("baseline snapshot site not found");
        let spawn_idx = body
            .find(spawn_marker)
            .expect("try_spawn_via_daemon call site not found");
        assert!(
            baseline_idx < spawn_idx,
            "spawn_managed_session: `pending_jsonl_files` \
             snapshot (at byte {}) MUST precede the \
             `try_spawn_via_daemon` call (at byte {}). \
             Pre-r4 the order was reversed and the new \
             agent's transcript file was captured as \
             preexisting (12e-r4 F1.2).",
            baseline_idx,
            spawn_idx,
        );

        // Also pin the comment naming the bug so a future
        // refactor that reverts the order trips this test
        // with a clear failure reason.
        assert!(
            body.contains(
                "12e-r4 F1.2: snapshot transcript baseline BEFORE",
            ),
            "spawn_managed_session must carry the round-4 \
             F1.2 narrative comment",
        );
    }

    /// 12e-r8 F2 (named acceptance): `push_tui_sessions_to_host`
    /// MUST filter the session snapshot to only entries
    /// where `ts.host_id == target_host_id`. Pre-r8 every
    /// daemon received every session — a "state lie" that
    /// confuses lookup-by-uid, auth walks, and the eventual
    /// merged list_sessions view.
    ///
    /// Structural pin: the filter is present in the helper's
    /// body. Runtime verification would require standing up
    /// daemons + intercepting wire frames, which is overkill;
    /// the filter expression is small and direct.
    #[test]
    fn push_tui_sessions_to_daemon_buckets_by_host_id() {
        // Post-push-worker refactor: per-host bucketing happens
        // in `push_tui_sessions_to_daemon` when building the
        // owned snapshot, not in a `push_tui_sessions_to_host`
        // helper (the helper was removed). Pin the bucketing
        // pattern so a session pinned to host X is only
        // delivered to host X's daemon, never to the others
        // (12e-r8 F2 invariant preserved post-async).
        let src = crate::app::APP_SRC_FOR_SCAN;
        let sig = "pub(super) fn tui_sessions_to_push(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(rest[1..].find("\n    pub fn "))
            .chain(rest[1..].find("\n    pub(crate) fn "))
            .chain(rest[1..].find("\n    pub(super) fn "))
            .chain(rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("for host in &self.hosts.hosts"),
            "the session snapshot must include every configured host, including empty buckets",
        );
        assert!(
            body.contains("per_host.get_mut(&ts.host_id)"),
            "push_tui_sessions_to_daemon MUST route each session \
             into its pinned host's bucket (12e-r8 F2 — preserved \
             post-async); body:\n{}",
            body,
        );
        // The other two pushers (task_tree, workflow_defs) carry
        // host-agnostic payloads — pin that they don't sprout a
        // per-host filter accidentally.
        for sig in &[
            "pub(crate) fn push_workflow_definitions_to_daemon(",
            "pub(crate) fn push_task_tree_to_daemon(",
        ] {
            let start = src.find(sig).expect("must find sig");
            let rest = &src[start..];
            let end = rest[1..]
                .find("\n    fn ")
                .into_iter()
                .chain(rest[1..].find("\n    pub fn "))
                .chain(rest[1..].find("\n    pub(crate) fn "))
                .chain(rest[1..].find("\n    pub(super) fn "))
                .chain(rest[1..].find("\n#[cfg(test)]"))
                .min()
                .map(|i| 1 + i)
                .unwrap_or(rest.len());
            let body = &rest[..end];
            assert!(
                !body.contains("ts.host_id"),
                "{} payload is host-agnostic — MUST NOT filter \
                 by per-session host_id; body:\n{}",
                sig,
                body,
            );
        }
    }

    /// 12e-r3 F2 preserved post-async: each `_to_daemon` method
    /// MUST enumerate every host in `hosts.toml` when building
    /// its payload (task tree / workflow defs collect a
    /// `Vec<HostId>`; tui sessions calls the separately checked bucket helper),
    /// and MUST hand off to `self.push_worker`. The per-host
    /// fanout itself lives in `push_worker.rs`; this test pins
    /// the main-thread half (everyone-enumerated + worker-routed).
    #[test]
    fn push_state_fanouts_to_all_hosts() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        for (sig, host_iter_marker, worker_marker) in &[
            (
                "pub(crate) fn push_tui_sessions_to_daemon(",
                "self.tui_sessions_to_push()",
                "self.push_worker.push_tui_sessions",
            ),
            (
                "pub(crate) fn push_workflow_definitions_to_daemon(",
                "self.hosts.hosts.iter()",
                "self.push_worker.push_workflow_defs",
            ),
            (
                "pub(crate) fn push_task_tree_to_daemon(",
                "self.hosts.hosts.iter()",
                "self.push_worker.push_task_tree",
            ),
        ] {
            let start = src.find(sig).expect("must find sig");
            let rest = &src[start..];
            let end = rest[1..]
                .find("\n    fn ")
                .into_iter()
                .chain(rest[1..].find("\n    pub fn "))
                .chain(rest[1..].find("\n    pub(crate) fn "))
                .chain(rest[1..].find("\n    pub(super) fn "))
                .chain(rest[1..].find("\n#[cfg(test)]"))
                .min()
                .map(|i| 1 + i)
                .unwrap_or(rest.len());
            let body = &rest[..end];
            assert!(
                body.contains(host_iter_marker),
                "{} body MUST enumerate `{}` to include every \
                 host; body:\n{}",
                sig,
                host_iter_marker,
                body,
            );
            assert!(
                body.contains(worker_marker),
                "{} body MUST hand off to `{}` (async push \
                 worker — keeps the main thread off network RTT); \
                 body:\n{}",
                sig,
                worker_marker,
                body,
            );
        }

        // The push helpers in app.rs MUST NOT do their own
        // direct RPC dialing — that's the whole point of the
        // worker. No `rpc_*`, no `for_host(`, no
        // `default_handle()` call sites in the push path of
        // app.rs.
        // Scan ALL production code (per-file test-stripped): the rpc_*
        // wrappers live on the push_worker thread, so no app production
        // code anywhere may dial them (or default_handle) directly.
        let push_section = crate::app::app_prod_src();
        let push_section = push_section.as_str();
        assert!(
            !push_section.contains("self.host_pool.default_handle()"),
            "push helpers MUST NOT call \
             self.host_pool.default_handle() — fanout lives in \
             the push worker (12e-r3 F2 preserved)",
        );
        assert!(
            !push_section.contains("rpc_task_update_tree(")
                && !push_section
                    .contains("rpc_tui_update_sessions_snapshot(")
                && !push_section
                    .contains("rpc_workflow_update_definitions("),
            "push helpers in app.rs MUST NOT call rpc_* directly \
             — those run on the push_worker thread",
        );
    }

    /// 12e-r3 F3: when `HostPool::from_config` fails, the
    /// App's `hosts` field MUST also fall back to the
    /// synthesized local default. Pre-r3 only the pool fell
    /// back; `hosts` retained the multi-host config, so a
    /// workspace pinned to a host not in the pool would have
    /// every `host_pool.for_host(...)` fail with `NotFound`.
    /// Keeping `hosts` and `host_pool` in lockstep is the
    /// invariant this pins.
    ///
    /// To deliberately fail `from_config`, write a hosts.toml
    /// that flips on the dir-resolution failure: unset
    /// XDG_RUNTIME_DIR AND set HOME to an empty path so
    /// `tunnel_dir_under_home` errors. But that breaks too
    /// much App-init machinery. Instead, drive the fix's
    /// presence structurally + drive a runtime check that the
    /// FALLBACK path (already in place even pre-r3) results
    /// in a consistent App when triggered by a malformed
    /// hosts.toml.
    ///
    /// Runtime approach: write a hosts.toml that REFERENCES
    /// `transport = "tcp-tls"` — the loader rejects TLS in
    /// validate() before pool construction, so we get a
    /// HostsConfig::load Err. The existing App::new path
    /// already falls back to synthesized local default in
    /// that case (see line ~2810). After fallback, `hosts`
    /// has the single synthesized local entry and the pool
    /// agrees. This test pins that consistency.
    ///
    /// The r3 F3 fix is for the SEPARATE failure mode where
    /// HostsConfig::load succeeds but HostPool::from_config
    /// errors. Pin that case structurally — the source must
    /// re-bind `hosts` in the `Err(...)` branch.
    #[test]
    fn pool_construction_failure_falls_back_to_local_only_hosts() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        // Structural pin: the from_config error branch must
        // re-bind `hosts` AND build a fresh pool from the
        // local default. The marker is the 12e-r3 F3
        // comment plus the tuple-rebind pattern.
        assert!(
            src.contains(
                "12e-r3 F3: when pool construction fails",
            ),
            "App::new must carry the 12e-r3 F3 fallback \
             comment",
        );
        assert!(
            src.contains("(local, pool)"),
            "App::new's from_config Err branch must produce \
             (HostsConfig, HostPool) as a tuple — both \
             rebound to the synthesized local default so \
             `hosts` and `host_pool` stay consistent",
        );
        // Make sure the rebinding actually returns BOTH from
        // the match.
        let from_config_start = src
            .find("HostPool::from_config(&hosts)")
            .expect("must find from_config call site");
        let from_config_section = &src[from_config_start
            ..from_config_start
                + 2000
                    .min(src.len() - from_config_start)];
        assert!(
            from_config_section.contains("Ok(pool) => (hosts, pool)"),
            "Ok branch must yield (hosts, pool) tuple"
        );
        assert!(
            from_config_section.contains("(local, pool)"),
            "Err branch must yield (local, pool) — local being \
             the synthesized HostsConfig",
        );

        // Runtime sanity: a load with a TLS-transport host
        // makes HostsConfig::load fail, App::new falls back
        // → hosts.hosts.len() == 1 AND active_host == local.
        let guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).expect("create .cm");
        std::fs::write(
            cm_dir.join("hosts.toml"),
            r#"
[[host]]
name = "local"
transport = "unix"
socket = "/tmp/local-test.sock"
default = true

[[host]]
name = "future"
transport = "tcp-tls"
addr = "1.2.3.4:443"
tls_fingerprint = "deadbeef"
"#,
        )
        .expect("write hosts.toml");
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", tmp.path());
        }
        let app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
        assert_eq!(
            app.hosts.hosts.len(),
            1,
            "TLS-transport host triggers HostsConfig::load \
             Err → App falls back to synthesized local default",
        );
        // The pool must contain the local host (consistency
        // check that `hosts` and `host_pool` agree).
        assert!(
            app.host_pool.for_host(&cm_daemon::host_id::HostId::local()).is_ok(),
            "host_pool MUST contain the local host that \
             active_host points to",
        );
    }
}

/// migrate-tui-local acceptance tests. Source-text pins for the
/// named criteria in `doc/migrate-tui-local-spawn-decision.md`:
/// every TuiLocal call site in production code is gone; spawn
/// sites that previously called `spawn_agent_session` (the
/// local-PTY path) now call `try_spawn_via_daemon`
/// (or `try_spawn_via_daemon_with_deps` for the controller /
/// free-function callers).
#[cfg(test)]
mod migrate_tui_local_tests {
    /// T_migrate_no_tuilocal_sites_remain: no non-test code in
    /// `tui/src/app.rs` references `SpawnTarget::TuiLocal`. Test
    /// fixtures may still use the variant; the enum value stays in
    /// place for future cloud-worker use. (The former
    /// `tui/src/workflow/controller.rs` half of this pin was dropped
    /// when that file was deleted — the TUI owns no workflow logic.)
    #[test]
    fn t_migrate_no_tuilocal_sites_remain() {
        // Production-only per-file scan: the concatenated corpus cannot be
        // depth-stripped reliably (test string literals unbalance the brace
        // count and swallow every later file), so the stripper runs per
        // source file via crate::app::app_prod_src().
        let app_prod = crate::app::app_prod_src();

        // The doc-comment + decision-doc references to
        // `SpawnTarget::TuiLocal` ARE allowed (we keep them
        // as historical context). The pin is on actual call
        // sites — lines that pass the variant to a function.
        let bad_pattern = "crate::mcp_config::SpawnTarget::TuiLocal,";
        assert!(
            !app_prod.contains(bad_pattern),
            "tui/src/app.rs production code MUST NOT pass \
             `crate::mcp_config::SpawnTarget::TuiLocal,` to \
             any build_args call site — migrate-tui-local \
             routes every spawn through SpawnTarget::Daemon.",
        );
    }

    /// T_migrate_a_n_session_is_daemon_owned: the A-n /
    /// `create_local_session` flow routes the spawn through
    /// `try_spawn_via_daemon` (which produces a daemon-owned
    /// session registered in `state.sessions`). Pin the
    /// structural shape — the call exists and is reached on
    /// the happy path.
    #[test]
    fn t_migrate_a_n_session_is_daemon_owned() {
        let src = crate::app::APP_SRC_FOR_SCAN;
        let sig = "fn create_local_session(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(rest[1..].find("\n    pub fn "))
            .chain(rest[1..].find("\n    pub(crate) fn "))
            .chain(rest[1..].find("\n    pub(super) fn "))
            .chain(rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("self.try_spawn_via_daemon("),
            "create_local_session MUST call \
             self.try_spawn_via_daemon to spawn the A-n \
             session daemon-side; body:\n{}",
            body,
        );
        // And the local-PTY fallback (spawn_agent_session) is
        // either gone or only the "unreachable" branch.
        assert!(
            !body.contains("self.spawn_agent_session("),
            "create_local_session MUST NOT call \
             self.spawn_agent_session — migrate-tui-local \
             removed the local-PTY fallback for the A-n \
             daemon-eligible 'claude' path; body:\n{}",
            body,
        );
    }

    /// T_migrate_manifest_restore_produces_daemon_owned:
    /// `spawn_restored_session` (the manifest-restore path)
    /// routes claude/codex restores through the daemon RPC.
    #[test]
    fn t_migrate_manifest_restore_produces_daemon_owned() {
        let src = crate::app::APP_SRC_FOR_SCAN;
        let sig = "fn spawn_restored_session(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(rest[1..].find("\n    pub fn "))
            .chain(rest[1..].find("\n    pub(crate) fn "))
            .chain(rest[1..].find("\n    pub(super) fn "))
            .chain(rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("super::lifecycle::try_spawn_via_daemon_with_deps("),
            "spawn_restored_session MUST route claude/codex \
             through try_spawn_via_daemon_with_deps so restored \
             sessions are daemon-owned; body:\n{}",
            body,
        );
    }

    /// T_migrate_spawn_resumed_session_passes_resume_arg:
    /// `spawn_resumed_session` (A-l cloud-pull resume) calls
    /// `try_spawn_via_daemon` with the session_id passed as
    /// the `resume_session_id` argument. The daemon then
    /// spawns `claude --resume <id>` so the daemon-registered
    /// session's transcript_id matches the resumed id at
    /// registration time.


    /// T_migrate_bash_session_is_daemon_owned: A-s spawning a
    /// `bash` session also routes through the daemon (the
    /// daemon-side `is_valid_session_type` already accepts
    /// "bash"; daemon's `mcp_config::build_args` maps
    /// "bash" → ("/bin/bash", [])). `spawn_session_on_workspace`
    /// passes session_type unchanged to try_spawn_via_daemon,
    /// so bash is daemon-eligible too.
    #[test]
    fn t_migrate_bash_session_is_daemon_owned() {
        let src = crate::app::APP_SRC_FOR_SCAN;
        // try_spawn_via_daemon_with_deps explicitly handles
        // "bash" in its argv match — that's where bash gets
        // its daemon eligibility.
        let sig = "pub(crate) fn try_spawn_via_daemon_with_deps(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\npub ")
            .or_else(|| rest[1..].find("\nfn "))
            .or_else(|| rest[1..].find("\nimpl "))
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];
        assert!(
            body.contains("\"bash\" => Ok((\"/bin/bash\".to_string(), Vec::new())),"),
            "try_spawn_via_daemon_with_deps must accept \
             session_type=\"bash\" and produce \
             (\"/bin/bash\", []) argv so A-s bash sessions \
             route through the daemon; body:\n{}",
            body,
        );

        // And `spawn_session_on_workspace` passes
        // session_type verbatim — i.e. it routes ALL types
        // through try_spawn_via_daemon (no special-case for
        // bash).
        let sig2 = "fn spawn_session_on_workspace(";
        let start2 = src.find(sig2).expect("must find sig2");
        let rest2 = &src[start2..];
        let end2 = rest2[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(rest2[1..].find("\n    pub fn "))
            .chain(rest2[1..].find("\n    pub(crate) fn "))
            .chain(rest2[1..].find("\n    pub(super) fn "))
            .chain(rest2[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(rest2.len());
        let body2 = &rest2[..end2];
        assert!(
            body2.contains("self.try_spawn_via_daemon("),
            "spawn_session_on_workspace MUST call \
             self.try_spawn_via_daemon for every session_type \
             (claude / codex / bash); body:\n{}",
            body2,
        );
    }

    /// T_migrate_cross_route_refusal_unreachable_or_removed:
    /// the daemon's "TUI-owned, can't be proxied" Conflict
    /// refusal in `return_auth_error_if_denied_with_state` is
    /// gone. The associated "post-Phase-1 cross-route work"
    /// doc-comment is also removed.
    #[test]
    fn t_migrate_cross_route_refusal_unreachable_or_removed() {
        let methods_src = include_str!("../../../daemon/src/control/methods.rs");
        assert!(
            !methods_src.contains("is TUI-owned; the daemon does not"),
            "daemon's cross-route refusal Conflict error MUST \
             be removed post-migrate-tui-local — every \
             session is now daemon-owned so the branch is \
             unreachable",
        );
        assert!(
            !methods_src.contains("post-Phase-1 cross-route"),
            "daemon's `post-Phase-1 cross-route` doc-comment \
             MUST be removed post-migrate-tui-local",
        );
    }

    // ============================================================
    // Reviewer-surfaced regressions
    //
    // These pins close the three correctness gaps the reviewer
    // flagged after the initial migration landed:
    //   1. manifest restore conflicting with surviving daemon
    //      sessions — restore now attaches to live UIDs.
    //   2. workflow env block dropped in the shared spawn helper
    //      — `CM_WORKFLOW_RUN_ID` + `CM_ROLE` now land in the
    //      spawned MCP server's env.
    //   3. `transcript_path` hardcoded to None for resume/restore
    //      — the helper accepts and forwards a caller-supplied
    //      path so `resolve_authorized_session` resolves
    //      immediately for already-known transcripts.
    // ============================================================

    /// `spawn_restored_session` must consult the live-daemon-UID
    /// set: when the entry's UID is already in the daemon's
    /// registry, route through the attach helper (no
    /// `start_session`); otherwise fall through to the daemon-
    /// spawn path. Pre-fix the restore unconditionally called
    /// `start_session` and the daemon's collision guard dropped
    /// the survivor.
    #[test]
    fn t_migrate_manifest_restore_attaches_to_live_daemon_session() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        // The function signature MUST accept the live UID set.
        let sig = "fn spawn_restored_session(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let body_open = rest.find('{').expect("body open brace");
        let after_sig = &rest[..body_open];
        assert!(
            after_sig.contains("live_daemon_uids: &std::collections::HashSet<String>")
                || after_sig.contains("live_daemon_uids: &HashSet<String>"),
            "spawn_restored_session must accept the live-daemon-UID \
             set so it can dispatch attach-vs-spawn (Issue 1); \
             signature header:\n{}",
            after_sig,
        );

        // Bound the body and verify both branches exist.
        let end = rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(rest[1..].find("\n    pub fn "))
            .chain(rest[1..].find("\n    pub(crate) fn "))
            .chain(rest[1..].find("\n    pub(super) fn "))
            .chain(rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];

        // Attach branch: `live_daemon_uids.contains(...)` gate
        // followed by a call to the attach helper.
        let gate_idx = body
            .find("live_daemon_uids.contains(")
            .expect("missing live_daemon_uids.contains() guard");
        let attach_idx = body
            .find("try_attach_via_daemon_with_deps(")
            .expect("missing try_attach_via_daemon_with_deps() call");
        let spawn_idx = body
            .find("super::lifecycle::try_spawn_via_daemon_with_deps(")
            .expect("missing super::lifecycle::try_spawn_via_daemon_with_deps() fallback");
        assert!(
            gate_idx < attach_idx,
            "the live-UID gate MUST precede the attach call (Issue 1); \
             gate at {}, attach at {}, body:\n{}",
            gate_idx,
            attach_idx,
            body,
        );
        assert!(
            attach_idx < spawn_idx,
            "the attach branch MUST appear before the spawn fallback so \
             the attach path wins when the UID is live (Issue 1); attach at \
             {}, spawn at {}, body:\n{}",
            attach_idx,
            spawn_idx,
            body,
        );

        // restore_sessions probes the daemon ONCE up front via
        // `rpc_list_session_uids` and threads the set through.
        let restore_src_idx = src.find("fn restore_sessions(").expect("restore_sessions exists");
        let restore_rest = &src[restore_src_idx..];
        let restore_end = restore_rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(restore_rest[1..].find("\n    pub fn "))
            .chain(restore_rest[1..].find("\n    pub(crate) fn "))
            .chain(restore_rest[1..].find("\n    pub(super) fn "))
            .chain(restore_rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(restore_rest.len());
        let restore_body = &restore_rest[..restore_end];
        assert!(
            restore_body.contains("rpc_list_session_uids("),
            "restore_sessions MUST probe the daemon via \
             rpc_list_session_uids before the spawn loop \
             (Issue 1); restore_sessions body excerpt:\n{}",
            &restore_body[..restore_body.len().min(2000)],
        );
        assert!(
            restore_body.contains("let live_daemon_uids:"),
            "restore_sessions MUST bind the probe result as \
             `live_daemon_uids` (Issue 1); restore_sessions body \
             excerpt:\n{}",
            &restore_body[..restore_body.len().min(2000)],
        );

        // And `attach_existing` exists on ClientSession with the
        // expected shape.
        let cs_src = include_str!("../client_session.rs");
        assert!(
            cs_src.contains("pub fn attach_existing("),
            "ClientSession::attach_existing must exist so the \
             restore path can skip start_session (Issue 1)",
        );
        // And the daemon-list probe helper exists on the wire.
        assert!(
            cs_src.contains("pub fn rpc_list_session_uids("),
            "rpc_list_session_uids must exist so restore can \
             probe the daemon (Issue 1)",
        );
    }

    /// The shared `try_spawn_via_daemon_with_deps` helper must
    /// wire `workflow_run_id` / `workflow_role` into the
    /// `mcp_config::build_args` workflow argument so the spawned
    /// MCP server receives `CM_WORKFLOW_RUN_ID` + `CM_ROLE` in its
    /// env. Pre-fix the helper passed `None` to build_args and
    /// `workflow_transition` / `workflow_done` from a respawned
    /// workflow participant fell through unknown.
    #[test]
    fn t_migrate_workflow_respawn_passes_workflow_env() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        // Locate the helper body.
        let sig = "pub(crate) fn try_spawn_via_daemon_with_deps(";
        let start = src.find(sig).expect("must find sig");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\npub ")
            .or_else(|| rest[1..].find("\nfn "))
            .or_else(|| rest[1..].find("\nimpl "))
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];

        // The helper MUST construct a WorkflowMeta from the
        // (workflow_run_id, workflow_role) tuple and pass it to
        // build_args.
        assert!(
            body.contains("crate::mcp_config::WorkflowMeta { run_id, role }"),
            "try_spawn_via_daemon_with_deps MUST construct a \
             WorkflowMeta from the workflow_run_id/workflow_role \
             pair (Issue 2); body excerpt:\n{}",
            &body[..body.len().min(2000)],
        );
        // And the build_args calls MUST forward `workflow_meta`
        // (NOT `None`) so build_env puts CM_WORKFLOW_RUN_ID +
        // CM_ROLE into the MCP server's env.
        let claude_call_idx = body
            .find("Engine::ClaudeCode,")
            .expect("missing Engine::ClaudeCode arm");
        let codex_call_idx = body
            .find("Engine::Codex,")
            .expect("missing Engine::Codex arm");
        // After each engine line, check that `workflow_meta.clone()` (NOT `None`) appears.
        let claude_slice = &body[claude_call_idx..claude_call_idx + 300];
        let codex_slice = &body[codex_call_idx..codex_call_idx + 300];
        assert!(
            claude_slice.contains("workflow_meta.clone()"),
            "Engine::ClaudeCode build_args call MUST pass \
             `workflow_meta.clone()` to build_args (Issue 2); \
             pre-fix it passed `None` and CM_WORKFLOW_RUN_ID was \
             dropped from the env; slice:\n{}",
            claude_slice,
        );
        assert!(
            codex_slice.contains("workflow_meta.clone()"),
            "Engine::Codex build_args call MUST pass \
             `workflow_meta.clone()` to build_args (Issue 2); \
             slice:\n{}",
            codex_slice,
        );

        // build_env (in mcp_config) sets CM_WORKFLOW_RUN_ID +
        // CM_ROLE when WorkflowMeta is Some. Pin that contract
        // hasn't drifted.
        let mcp_src = include_str!("../mcp_config.rs");
        assert!(
            mcp_src.contains("CM_WORKFLOW_RUN_ID"),
            "mcp_config::build_env must set CM_WORKFLOW_RUN_ID \
             so the spawned MCP server reads it from env",
        );
        assert!(
            mcp_src.contains("CM_ROLE"),
            "mcp_config::build_env must set CM_ROLE so the \
             spawned MCP server reads it from env",
        );
    }

    /// `spawn_resumed_session` (A-l cloud-pull resume) and
    /// `spawn_restored_session` (manifest restore for known
    /// transcript_ids) MUST thread the pre-known transcript path
    /// to the daemon (not `None`), so the daemon's
    /// `resolve_authorized_session` resolves immediately and MCP
    /// `read_session_output` can read the restored transcript.


    /// migrate-tui-local Issue A: the live-daemon-UID probe MUST
    /// filter out rows backed only by `state.tui_sessions`. Pre-
    /// fix the probe took the unfiltered `list_sessions` array
    /// (which mixes daemon-owned + TUI-pushed snapshot rows), so
    /// a stale snapshot row from a previous TUI process tricked
    /// `spawn_restored_session` into the attach branch; the
    /// attach RPC then failed (no live PTY behind the snapshot)
    /// and the manifest entry was silently dropped.
    ///
    /// Pinned via two complementary checks:
    ///   1. `rpc_list_session_uids` passes
    ///      `{ "daemon_owned_only": true }` so the daemon-side
    ///      filter fires.
    ///   2. The daemon's `list_sessions` handler honors
    ///      `daemon_owned_only` and short-circuits before the
    ///      TUI-snapshot loop when set.
    #[test]
    fn t_migrate_restore_probe_excludes_tui_session_rows() {
        // 1. TUI-side: rpc_list_session_uids passes the filter
        // flag.
        let cs_src = include_str!("../client_session.rs");
        let helper_idx = cs_src
            .find("pub fn rpc_list_session_uids(")
            .expect("rpc_list_session_uids must exist");
        let helper_rest = &cs_src[helper_idx..];
        let helper_end = helper_rest[1..]
            .find("\npub ")
            .or_else(|| helper_rest[1..].find("\nfn "))
            .map(|i| 1 + i)
            .unwrap_or(helper_rest.len());
        let helper_body = &helper_rest[..helper_end];
        assert!(
            helper_body.contains("\"daemon_owned_only\": true"),
            "rpc_list_session_uids MUST pass \
             `{{ \"daemon_owned_only\": true }}` to list_sessions \
             (Issue A) so stale tui_sessions snapshot rows from a \
             prior TUI process don't show up as attachable. \
             body:\n{}",
            helper_body,
        );

        // 2. Daemon-side: list_sessions handler honors the flag.
        let methods_src = include_str!("../../../daemon/src/control/methods.rs");
        // The flag MUST exist on the params struct.
        assert!(
            methods_src.contains("daemon_owned_only: bool"),
            "daemon's ListSessionsParams MUST carry a \
             `daemon_owned_only: bool` field (Issue A)",
        );
        // And the handler MUST short-circuit before the
        // state.tui_sessions loop when the flag is set.
        let handler_idx = methods_src
            .find("pub fn list_sessions(")
            .expect("daemon list_sessions handler must exist");
        let handler_rest = &methods_src[handler_idx..];
        let handler_end = handler_rest[1..]
            .find("\npub fn ")
            .or_else(|| handler_rest[1..].find("\nfn "))
            .map(|i| 1 + i)
            .unwrap_or(handler_rest.len());
        let handler_body = &handler_rest[..handler_end];
        // Find the short-circuit gate AND the tui_sessions loop.
        let gate_idx = handler_body
            .find("if p.daemon_owned_only")
            .expect("missing `if p.daemon_owned_only` gate");
        let tui_loop_idx = handler_body
            .find("for (uid, snap) in state.tui_sessions.iter()")
            .expect("missing tui_sessions loop");
        assert!(
            gate_idx < tui_loop_idx,
            "the `daemon_owned_only` short-circuit MUST precede \
             the state.tui_sessions loop (Issue A); gate at {}, \
             loop at {}",
            gate_idx,
            tui_loop_idx,
        );
        // And the short-circuit MUST early-return.
        let gate_slice = &handler_body[gate_idx..tui_loop_idx];
        assert!(
            gate_slice.contains("return Ok(Value::Array(sessions))"),
            "the daemon_owned_only branch MUST early-return the \
             daemon-owned rows before falling into the \
             state.tui_sessions loop; gate-to-loop slice:\n{}",
            gate_slice,
        );
    }

    /// migrate-tui-local Issue B: `spawn_resumed_session`
    /// always materializes a local replacement workspace from a
    /// locally-pulled worktree. The daemon spawn + TerminalSession
    /// host tag MUST be pinned to `HostId::local()` — NOT
    /// `self.active_host`. Otherwise a concurrent A-H cycle
    /// between pull-start and PullComplete sends the local
    /// filesystem path to a remote daemon and mistags the new
    /// workspace.


    /// migrate-tui-local Issue C: every daemon-routed spawn site
    /// that builds local-only paths (worktree from local
    /// filesystem, `~/.cm/mcp/...` config) MUST gate on
    /// `guard_local_host_only` BEFORE the
    /// `try_spawn_via_daemon` / `try_spawn_via_daemon_with_deps`
    /// call. Pre-fix four sites slipped through the migration
    /// and silently sent local paths to remote daemons when the
    /// user cycled `A-H` away from `local`.
    ///
    /// Pin: in each function's body, `guard_local_host_only(`
    /// must appear AND precede the daemon-spawn call.
    #[test]
    fn t_migrate_local_only_paths_guard_active_host() {
        let app_src = crate::app::APP_SRC_FOR_SCAN;

        // (source, function name, spawn-call needle, src for
        // error messages).
        let sites: &[(&str, &str, &str)] = &[
            // app.rs: restore_tombstones_for_workspace.
            ("fn restore_tombstones_for_workspace(", "restore_tombstones_for_workspace", "self.try_spawn_via_daemon("),
            // app.rs: resurrect_designer_sessions_for_workspace.
            ("fn resurrect_designer_sessions_for_workspace(", "resurrect_designer_sessions_for_workspace", "self.try_spawn_via_daemon("),
            // app.rs: attach_active.
            ("fn attach_active(&mut self)", "attach_active", "self.try_spawn_via_daemon("),
        ];
        for (sig, name, spawn_needle) in sites {
            let start = app_src.find(sig).unwrap_or_else(|| {
                panic!("{}: function signature {:?} not found", name, sig)
            });
            let rest = &app_src[start..];
            let end = rest[1..]
                .find("\n    fn ")
                .into_iter()
                .chain(rest[1..].find("\n    pub fn "))
                .chain(rest[1..].find("\n    pub(crate) fn "))
                .chain(rest[1..].find("\n    pub(super) fn "))
                .chain(rest[1..].find("\n#[cfg(test)]"))
                .min()
                .map(|i| 1 + i)
                .unwrap_or(rest.len());
            let body = &rest[..end];
            let guard_idx = body.find("guard_local_host_only(").unwrap_or_else(|| {
                panic!(
                    "{} MUST call guard_local_host_only(...) (Issue C); \
                     body excerpt:\n{}",
                    name,
                    &body[..body.len().min(1500)],
                )
            });
            let spawn_idx = body.find(spawn_needle).unwrap_or_else(|| {
                panic!(
                    "{} expected to contain {:?}; body excerpt:\n{}",
                    name,
                    spawn_needle,
                    &body[..body.len().min(1500)],
                )
            });
            assert!(
                guard_idx < spawn_idx,
                "{}: guard_local_host_only at byte {} MUST precede \
                 the daemon-spawn call at byte {} (Issue C); body \
                 excerpt:\n{}",
                name,
                guard_idx,
                spawn_idx,
                &body[..body.len().min(1500)],
            );
        }

        // Phase 4 §E: controller's spawn_workflow_session is deleted — the
        // daemon spawns workflow participants now (see daemon start_workflow).
    }

    /// migrate-tui-local Issue F: the live-daemon-UID set
    /// returned by `rpc_list_session_uids` is a snapshot. The
    /// daemon's session can exit between the probe and the
    /// `session.attach` call. Pre-fix the attach branch used
    /// `result.ok()?` on the attach result, so an attach Err
    /// would `return None` and silently drop the manifest entry
    /// from `ws.sessions` — a subsequent save then lost it
    /// permanently.
    ///
    /// Required shape: in `spawn_restored_session`, the
    /// attach-Err case must fall through to the spawn helper
    /// with the same args (the daemon raced into a "no live
    /// session for this UID" state, so respawn is the right
    /// next step). And that Err case must be STRUCTURALLY
    /// DISTINCT from the "UID not in live set" arm — the test
    /// pin counts both arms separately so a future refactor
    /// that collapses them into the bare `result.ok()?` form
    /// trips this test.
    /// Grant-not-honored-after-restart fix (the 2026-08-21 planning-
    /// session incident). Four structural pins on the TUI side:
    ///
    /// 1. `spawn_restored_session` — the one-slot respawn both the
    ///    startup restore and the `A-R` revive/forced-restart ride —
    ///    passes the manifest entry's grant (`entry.global_perms`) to
    ///    BOTH `self.try_spawn_via_daemon(` arms, so a respawn at the
    ///    same uid re-registers the session WITH its grant. Pre-fix the
    ///    spawn had no grant parameter at all: the daemon registered
    ///    the new incarnation ungranted while the TUI row kept `true`.
    /// 2. `spawn_managed_session` passes the (escalation-checked) agent
    ///    grant AT SPAWN — no post-spawn `rpc_set_global_perms` window.
    /// 3. The A-e `SaveSessionSettings` arm pushes the form's grant to
    ///    the daemon on EVERY save (`perms_push`), never gating the
    ///    RPC on the TUI's own cached `ts.global_perms` — that gate is
    ///    what made the operator's re-grant a silent no-op once the two
    ///    views had drifted.
    /// 4. `set_session_global_perms` treats a not-live host socket as
    ///    an error, never as a local-only "success".
    #[test]
    fn global_perms_grant_rides_respawn_and_every_settings_save() {
        let src = crate::app::APP_SRC_FOR_SCAN;
        let fn_body = |sig: &str| -> &str {
            let start = src.find(sig).unwrap_or_else(|| panic!("must find {sig}"));
            let rest = &src[start..];
            let end = rest[1..]
                .find("\n    fn ")
                .into_iter()
                .chain(rest[1..].find("\n    pub fn "))
                .chain(rest[1..].find("\n    pub(crate) fn "))
                .chain(rest[1..].find("\n    pub(super) fn "))
                .chain(rest[1..].find("\n#[cfg(test)]"))
                .min()
                .map(|i| 1 + i)
                .unwrap_or(rest.len());
            &rest[..end]
        };

        // (1) restore / revive respawn carries the persisted grant.
        // 4da3156d moved restore to the shared helper so model selection
        // and the persisted manifest entry travel with both spawn arms.
        let restore = fn_body("fn spawn_restored_session(");
        assert_eq!(
            restore.matches("super::lifecycle::try_spawn_via_daemon_with_deps(").count(),
            2,
            "spawn_restored_session has two spawn arms (attach-raced + not-live)",
        );
        assert_eq!(
            restore.matches("entry.global_perms, // global_perms").count(),
            2,
            "BOTH spawn arms of spawn_restored_session must pass \
             `entry.global_perms` as the spawn's global_perms argument — a \
             respawn-at-same-uid must re-register the session WITH the \
             operator's grant; body:\n{restore}",
        );
        // The A-R path rides spawn_restored_session (so it inherits the
        // pin above) — keep it that way.
        let revive = fn_body("fn respawn_local_session(");
        assert!(
            revive.contains("self.spawn_restored_session(&entry, ws, (cols, rows), &live_uids)"),
            "respawn_local_session must respawn through spawn_restored_session; body:\n{revive}",
        );

        // (2) agent-requested grant rides the spawn, not a second RPC.
        let managed = fn_body("fn spawn_managed_session(");
        let spawn_idx = managed
            .find("self.try_spawn_via_daemon(")
            .expect("spawn_managed_session spawns via try_spawn_via_daemon");
        let call_end = managed[spawn_idx..]
            .find(") {")
            .map(|i| spawn_idx + i)
            .unwrap_or(managed.len());
        let call_args = &managed[spawn_idx..call_end];
        assert!(
            call_args.contains("global_perms,"),
            "spawn_managed_session must pass `global_perms` INTO the spawn; args:\n{call_args}",
        );
        assert!(
            !managed.contains("rpc_set_global_perms("),
            "spawn_managed_session must not need a post-spawn grant RPC any more",
        );

        // (3) the A-e save pushes unconditionally.
        // The MATCH ARM destructures (`ws_index,`); the constructor site
        // earlier in input.rs uses `ws_index:` — pick the arm.
        let arm_start = src
            .match_indices("SubmitAction::SaveSessionSettings {")
            .map(|(i, _)| i)
            .find(|&i| {
                src[i..].trim_start_matches("SubmitAction::SaveSessionSettings {")
                    .trim_start()
                    .starts_with("ws_index,")
            })
            .expect("SaveSessionSettings match arm");
        let arm_end = src[arm_start..]
            .find("SubmitAction::SaveWorkspaceSettings {")
            .map(|i| arm_start + i)
            .expect("SaveWorkspaceSettings arm follows");
        let arm = &src[arm_start..arm_end];
        assert!(
            arm.contains("perms_push = Some((ts.host_id.clone(), ts.uid.clone(), global_perms, local_changed))"),
            "the settings save must ALWAYS queue the daemon push (perms_push), \
             not only when ts.global_perms differs; arm:\n{arm}",
        );
        assert!(
            !arm.contains("perms_change"),
            "the pre-fix diff-gated `perms_change` path must be gone; arm:\n{arm}",
        );
        assert!(
            arm.contains("self.set_session_global_perms(&host, &uid, value, local_changed)"),
            "the settings save must call set_session_global_perms; arm:\n{arm}",
        );

        // (4) no silent local-only success when the host isn't live.
        let setter = fn_body("fn set_session_global_perms(");
        assert!(
            !setter.contains("if let Some(socket) = pool.live_socket_path("),
            "set_session_global_perms must not silently skip the daemon when the \
             socket isn't live; body:\n{setter}",
        );
        assert!(
            setter.contains("pool\n                .live_socket_path(&host)\n                .ok_or_else("),
            "a not-live host socket must be an error; body:\n{setter}",
        );
        assert!(setter.contains("rpc_set_global_perms("), "setter pushes to the daemon");
        // And the local row changes only after the daemon accepted (a failed
        // RPC must not leave the TUI's view diverged from the daemon's).
        let finish = fn_body("fn finish_global_perms(");
        let accepted_idx = finish.find("Ok(ack) => ack").expect("finish matches the push result");
        let local_idx = finish
            .find(".global_perms = value;")
            .expect("finish updates the local row");
        assert!(accepted_idx < local_idx, "the local row update follows an accepted push");
        assert!(
            !setter.contains(".global_perms = value;"),
            "the setter itself never touches the row before the daemon answers",
        );
    }

    #[test]
    fn t_migrate_attach_failure_falls_back_to_spawn() {
        let src = crate::app::APP_SRC_FOR_SCAN;
        let sig = "fn spawn_restored_session(";
        let start = src.find(sig).expect("must find spawn_restored_session");
        let rest = &src[start..];
        let end = rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(rest[1..].find("\n    pub fn "))
            .chain(rest[1..].find("\n    pub(crate) fn "))
            .chain(rest[1..].find("\n    pub(super) fn "))
            .chain(rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(rest.len());
        let body = &rest[..end];

        // The attach result must be bound (not stored directly
        // as the function-level `result` via the previous
        // `if/else`-yielded shape — that shape can't fall
        // through to spawn on attach Err).
        let attach_call_idx = body
            .find("Some(try_attach_via_daemon_with_deps(")
            .expect(
                "spawn_restored_session MUST wrap the attach \
                 call in `Some(try_attach_via_daemon_with_deps(\
                 ...))` so the attach Err can be matched and \
                 fallen-through (Issue F)",
            );
        let match_idx = body
            .find("match attach_result {")
            .expect(
                "spawn_restored_session MUST dispatch attach \
                 outcome via `match attach_result {` so the Err \
                 arm can fall back to spawn (Issue F)",
            );
        assert!(
            attach_call_idx < match_idx,
            "the attach call MUST precede the match on its \
             result (Issue F); attach at {}, match at {}",
            attach_call_idx,
            match_idx,
        );

        // The attach-failure arm (`Some(Err(...))`) MUST call
        // `super::lifecycle::try_spawn_via_daemon_with_deps(` — not just propagate
        // Err. The "UID not in live set" arm (`None`) also
        // calls the same helper, but in a separate match arm.
        // Count: spawn helper called TWICE inside the match —
        // once per non-Ok arm.
        let match_end = body[match_idx..]
            .find("\n        } else {")
            .map(|i| match_idx + i)
            .unwrap_or(body.len());
        let match_slice = &body[match_idx..match_end];
        let spawn_calls = match_slice.matches("super::lifecycle::try_spawn_via_daemon_with_deps(").count();
        assert_eq!(
            spawn_calls, 2,
            "spawn_restored_session's attach-result match MUST \
             call `super::lifecycle::try_spawn_via_daemon_with_deps(` in TWO separate \
             arms — `Some(Err(...))` (attach raced) and `None` \
             (UID not in live set). Pre-fix the Err arm used \
             `result.ok()?` and dropped the manifest entry. \
             got count: {}\n\nmatch slice:\n{}",
            spawn_calls,
            match_slice,
        );

        // Both non-Ok arms must be structurally present.
        assert!(
            match_slice.contains("Some(Err(attach_err)) =>")
                || match_slice.contains("Some(Err(e)) =>"),
            "spawn_restored_session MUST have an explicit \
             `Some(Err(...))` arm that falls back to spawn \
             (Issue F); match slice:\n{}",
            match_slice,
        );
        assert!(
            match_slice.contains("None =>"),
            "spawn_restored_session MUST keep the explicit \
             `None =>` arm so the 'UID not in live set' path \
             stays structurally distinct from the attach-Err \
             arm (Issue F); match slice:\n{}",
            match_slice,
        );

        // The attach-Err arm logs the race — a future
        // refactor that silently swallows the Err would trip
        // this pin. Doc-comment pin: 'fall back' or
        // 'fall-through' phrasing on the rationale.
        assert!(
            match_slice.contains("falling back to start_session")
                || match_slice.contains("fallback to spawn")
                || match_slice.contains("retrying as spawn"),
            "the attach-Err arm MUST log the race so an \
             operator can see the recovery happened (Issue F); \
             match slice:\n{}",
            match_slice,
        );
    }


    /// migrate-tui-local Issue H: A-s spawns bash sessions
    /// daemon-owned, so the restore paths MUST also route bash
    /// through the daemon. Pre-fix the restore paths gated the
    /// daemon branch on `"claude" | "codex"` and fell back to
    /// `Session::new("/bin/bash", ...)` for bash — producing a
    /// local TUI-owned session and, when the daemon survived
    /// the restart, a UID collision against the still-live
    /// daemon bash session.
    ///
    /// Pinned at both restore sites: the match arm INCLUDES
    /// `"bash"` alongside `"claude" | "codex"`, and there is NO
    /// `Session::new("/bin/bash"` inside either restore function
    /// for the daemon-eligible branch (the cloud-VM bash SSH
    /// case at the top of `spawn_restored_session` is a
    /// distinct branch that stays — `gcloud compute ssh ... -t
    /// '... tmux ...'`).
    #[test]
    fn t_migrate_bash_restore_routes_through_daemon() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        // 1. spawn_restored_session: the daemon-routed `else if`
        // includes "bash".
        let spawn_idx = src
            .find("fn spawn_restored_session(")
            .expect("spawn_restored_session must exist");
        let spawn_rest = &src[spawn_idx..];
        let spawn_end = spawn_rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(spawn_rest[1..].find("\n    pub fn "))
            .chain(spawn_rest[1..].find("\n    pub(crate) fn "))
            .chain(spawn_rest[1..].find("\n    pub(super) fn "))
            .chain(spawn_rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(spawn_rest.len());
        let spawn_body = &spawn_rest[..spawn_end];
        assert!(
            spawn_body.contains(
                "matches!(entry.session_type.as_str(), \"claude\" | \"codex\" | \"bash\")",
            ),
            "spawn_restored_session's daemon-routed arm MUST \
             include `\"bash\"` alongside `\"claude\" | \
             \"codex\"` (Issue H); body excerpt:\n{}",
            &spawn_body[..spawn_body.len().min(2000)],
        );

        // 2. restore_tombstones_for_workspace: the match arm
        // includes "bash".
        let tomb_idx = src
            .find("fn restore_tombstones_for_workspace(")
            .expect("restore_tombstones_for_workspace must exist");
        let tomb_rest = &src[tomb_idx..];
        let tomb_end = tomb_rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(tomb_rest[1..].find("\n    pub fn "))
            .chain(tomb_rest[1..].find("\n    pub(crate) fn "))
            .chain(tomb_rest[1..].find("\n    pub(super) fn "))
            .chain(tomb_rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(tomb_rest.len());
        let tomb_body = &tomb_rest[..tomb_end];
        assert!(
            tomb_body.contains("\"claude\" | \"codex\" | \"bash\""),
            "restore_tombstones_for_workspace's match arm MUST \
             include `\"bash\"` alongside `\"claude\" | \
             \"codex\"` (Issue H); body excerpt:\n{}",
            &tomb_body[..tomb_body.len().min(2000)],
        );

        // 3. Neither restore function spawns local bash for the
        // daemon-eligible branch. The cloud-VM SSH branch at
        // the top of spawn_restored_session uses
        // `Session::new("gcloud", ...)` (not "/bin/bash"), so
        // searching for `Session::new("/bin/bash"` catches only
        // the regression form. The lingering `_ =>
        // Session::new("/bin/bash", ...)` defensive fallback in
        // restore_tombstones_for_workspace is reachable ONLY
        // for unknown session_types (claude/codex/bash all
        // route through the daemon arm above); leave it as
        // defense-in-depth but pin that bash itself doesn't
        // reach it.
        //
        // Use a co-location check: every `Session::new(\"/bin/bash\"`
        // in a restore function must be the `_ =>` defensive
        // catch-all (not the bash arm). We assert via an
        // arm-ordering pin — `"bash"` matches the daemon arm
        // BEFORE any `_ =>` falls through.
        let bash_arm_idx = tomb_body
            .find("\"claude\" | \"codex\" | \"bash\"")
            .expect("daemon arm must mention bash");
        let catchall_idx = tomb_body.find("_ => Session::new(");
        if let Some(co) = catchall_idx {
            assert!(
                bash_arm_idx < co,
                "the bash daemon arm MUST precede the `_ => \
                 Session::new(...)` catch-all so bash routes \
                 through the daemon (Issue H); bash arm at {}, \
                 catch-all at {}",
                bash_arm_idx,
                co,
            );
        }

        // spawn_restored_session: post-Issue-H the only
        // bash-via-Session::new path inside the function is the
        // explicit cloud-VM SSH branch (which uses "gcloud",
        // not "/bin/bash"). Confirm that no `Session::new("/bin/bash"`
        // is reached for entries whose session_type would match
        // the daemon arm — the surviving `else { ... }` falls
        // through to Session::new("/bin/bash", ...) but is only
        // reachable for unknown types since claude/codex/bash
        // all match the daemon arm above. Pin the arm-ordering.
        let bash_arm_in_spawn = spawn_body
            .find("matches!(entry.session_type.as_str(), \"claude\" | \"codex\" | \"bash\")")
            .expect("daemon arm in spawn_restored_session");
        if let Some(local_bash_idx) = spawn_body.find("Session::new(\"/bin/bash\"") {
            assert!(
                bash_arm_in_spawn < local_bash_idx,
                "the bash daemon arm MUST precede any local \
                 /bin/bash fallback in spawn_restored_session \
                 (Issue H); daemon arm at {}, local-bash at {}",
                bash_arm_in_spawn,
                local_bash_idx,
            );
        }
    }

    /// migrate-tui-local Issue I: UI A-f launches MUST thread
    /// the cursor's task scope through to `App::launch_workflow`
    /// so the daemon records `DaemonSession.task_id` for fresh
    /// participants. Pre-fix the handler hardcoded `None`, so
    /// an A-f on a task row (then a task header, now the
    /// workspace row of a tasked workspace, or a tasked focused
    /// session) silently lost the task scope and reproduced the
    /// Issue G failure for the UI path.
    ///
    /// Pinned at four points:
    ///   1. `InputMode::WorkflowLaunchConfirm` carries a
    ///      `cursor_task_id` field.
    ///   2. `InputMode::WorkflowPicker` carries a
    ///      `cursor_task_id` field.
    ///   3. `open_workflow_launch` captures
    ///      `cursor_task_id` from the workspace row's task.
    ///   4. The `SubmitAction::LaunchWorkflow` handler at the
    ///      App level passes the captured value to
    ///      `self.launch_workflow(...)` — NOT a hardcoded
    ///      `None`.
    #[test]
    fn t_migrate_workflow_ui_launch_threads_cursor_task_id() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        // 1. & 2. InputMode variants carry the field.
        assert!(
            src.contains(
                "    /// Picking which workflow to launch when more than one is defined.\n    WorkflowPicker {",
            ),
            "WorkflowPicker variant doc-comment marker must exist",
        );
        // Both variants should be followed by a `cursor_task_id`
        // field declaration. Search both variant bodies.
        let picker_idx = src
            .find("    /// Picking which workflow to launch when more than one is defined.\n    WorkflowPicker {")
            .expect("WorkflowPicker variant must exist");
        let picker_end = src[picker_idx..]
            .find("    },\n")
            .map(|i| picker_idx + i + 6)
            .unwrap_or(src.len());
        let picker_body = &src[picker_idx..picker_end];
        assert!(
            picker_body.contains("cursor_task_id: Option<String>"),
            "InputMode::WorkflowPicker MUST carry \
             `cursor_task_id: Option<String>` (Issue I); \
             variant body:\n{}",
            picker_body,
        );

        let confirm_idx = src
            .find("    /// Confirming launch of a workflow on a workspace.\n    WorkflowLaunchConfirm {")
            .expect("WorkflowLaunchConfirm variant must exist");
        let confirm_end = src[confirm_idx..]
            .find("    },\n")
            .map(|i| confirm_idx + i + 6)
            .unwrap_or(src.len());
        let confirm_body = &src[confirm_idx..confirm_end];
        assert!(
            confirm_body.contains("cursor_task_id: Option<String>"),
            "InputMode::WorkflowLaunchConfirm MUST carry \
             `cursor_task_id: Option<String>` (Issue I); \
             variant body:\n{}",
            confirm_body,
        );

        // 3. open_workflow_launch captures cursor_task_id from
        // the workspace row's task.
        let open_idx = src
            .find("fn open_workflow_launch(&mut self)")
            .expect("open_workflow_launch must exist");
        let open_rest = &src[open_idx..];
        let open_end = open_rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(open_rest[1..].find("\n    pub fn "))
            .chain(open_rest[1..].find("\n    pub(crate) fn "))
            .chain(open_rest[1..].find("\n    pub(super) fn "))
            .chain(open_rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(open_rest.len());
        let open_body = &open_rest[..open_end];
        // Every cursor arm must yield a (wi, focused_si,
        // cursor_task_id) triple.
        assert!(
            open_body.contains("let (wi, focused_si, cursor_task_id)"),
            "open_workflow_launch MUST bind a three-arm \
             `(wi, focused_si, cursor_task_id)` tuple from the \
             cursor (Issue I); body excerpt:\n{}",
            &open_body[..open_body.len().min(2000)],
        );
        // The workspace row yields Some(task_id) for its task's
        // scope.
        assert!(
            open_body.contains("Cursor::Workspace(wi) => match self.workspace_task(wi)")
                && open_body.contains("(wi, si, Some(task_id))"),
            "the Cursor::Workspace arm of open_workflow_launch MUST \
             yield `Some(task_id)` so the daemon records the \
             task scope (Issue I); body excerpt:\n{}",
            &open_body[..open_body.len().min(2000)],
        );

        // 4. SubmitAction::LaunchWorkflow handler forwards
        // cursor_task_id (not None).
        //
        // Find the App-level handler block for
        // SubmitAction::LaunchWorkflow.
        let handler_idx = src
            .find("SubmitAction::LaunchWorkflow {\n                ws_id,")
            .expect("LaunchWorkflow handler must exist");
        let handler_rest = &src[handler_idx..];
        let handler_end = handler_rest
            .find("\n            SubmitAction::MarkActiveDone")
            .map(|i| i)
            .unwrap_or(handler_rest.len().min(2000));
        let handler_body = &handler_rest[..handler_end];
        assert!(
            handler_body.contains("cursor_task_id,"),
            "the SubmitAction::LaunchWorkflow destructure MUST \
             pull out `cursor_task_id` (Issue I); handler \
             body:\n{}",
            handler_body,
        );
        // Phase 4 §E: the handler routes to the daemon
        // (`launch_workflow_via_daemon`) and MUST still forward
        // `cursor_task_id` (NOT a hardcoded None).
        assert!(
            handler_body.contains(
                "self.launch_workflow_via_daemon(\n                    &ws_id,\n                    &workflow_name,\n                    &slots,\n                    goal,\n                    cursor_task_id,",
            ),
            "the SubmitAction::LaunchWorkflow handler MUST \
             forward the launch `slots` (Phase 3) AND \
             `cursor_task_id` (NOT a hardcoded `None`) \
             to self.launch_workflow_via_daemon (Phase 4); handler \
             body:\n{}",
            handler_body,
        );
        // Regression pin: the pre-fix `None` hardcode is gone.
        // Assemble the needle dynamically so the test file's
        // include_str!(...) read doesn't self-match the literal.
        let pre_fix_needle = format!(
            "{}({}, &workflow_name, goal, None)",
            "self.launch_workflow_via_daemon", "ws_index",
        );
        assert!(
            !src.contains(&pre_fix_needle),
            "the pre-fix hardcoded-None call MUST be removed (Issue I / Phase 4)",
        );

        // SubmitAction::EnterWorkflowLaunchConfirm + LaunchWorkflow
        // variants carry the cursor_task_id field on the wire.
        assert!(
            src.contains("EnterWorkflowLaunchConfirm {\n        ws_id: String,\n        focused_si: Option<usize>,\n        workflow_name: String,\n        /// migrate-tui-local Issue I"),
            "SubmitAction::EnterWorkflowLaunchConfirm MUST \
             carry a `cursor_task_id` field (Issue I)",
        );
        assert!(
            src.contains("LaunchWorkflow {\n        ws_id: String,\n        workflow_name: String,\n        slots: Vec<WorkflowSlotChoice>,\n        goal: Option<String>,\n        /// migrate-tui-local Issue I"),
            "SubmitAction::LaunchWorkflow MUST carry a \
             `cursor_task_id` field (Issue I)",
        );
    }

    /// migrate-tui-local Issue J: the attach branch of
    /// `spawn_restored_session` MUST NOT prime
    /// `pending_jsonl_files` for the restored session. The
    /// daemon's transcript binding survived the TUI restart, so
    /// the Codex rebind detector at `app.rs::6203` would
    /// otherwise treat an unrelated rollout JSONL created
    /// elsewhere on the system as a rebind candidate and
    /// overwrite the legitimate transcript_id.
    ///
    /// Pinned by four properties:
    ///   1. A `RestoreOutcome` enum exists with `Attached` and
    ///      `Spawned` variants.
    ///   2. `spawn_restored_session` returns
    ///      `Option<(TerminalSession, RestoreOutcome)>` so the
    ///      caller can observe the outcome.
    ///   3. The attach-success arm sets
    ///      `outcome = RestoreOutcome::Attached` BEFORE
    ///      yielding the Session.
    ///   4. The `pending` computation is gated on the outcome:
    ///      Attached → `None` (no priming); Spawned → the
    ///      pre-fix Codex baseline / empty-Vec logic applies.
    #[test]
    fn t_migrate_attach_branch_skips_codex_jsonl_rebind() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        // 1. RestoreOutcome enum exists with both variants.
        let enum_idx = src
            .find("pub(crate) enum RestoreOutcome {")
            .expect(
                "RestoreOutcome enum MUST exist with pub(crate) \
                 visibility (Issue J)",
            );
        let enum_rest = &src[enum_idx..];
        let enum_end = enum_rest
            .find('}')
            .map(|i| i + 1)
            .unwrap_or(enum_rest.len());
        let enum_body = &enum_rest[..enum_end];
        assert!(
            enum_body.contains("Attached,"),
            "RestoreOutcome MUST declare `Attached` variant \
             (Issue J); body:\n{}",
            enum_body,
        );
        assert!(
            enum_body.contains("Spawned,"),
            "RestoreOutcome MUST declare `Spawned` variant \
             (Issue J); body:\n{}",
            enum_body,
        );

        // 2. spawn_restored_session signature returns the
        // tuple.
        let fn_idx = src
            .find("fn spawn_restored_session(")
            .expect("spawn_restored_session must exist");
        let fn_rest = &src[fn_idx..];
        let body_open = fn_rest.find('{').expect("body open brace");
        let header = &fn_rest[..body_open];
        assert!(
            header.contains("-> Option<(TerminalSession, RestoreOutcome)>"),
            "spawn_restored_session MUST return \
             `Option<(TerminalSession, RestoreOutcome)>` so the \
             caller observes the attach-vs-spawn outcome (Issue \
             J); signature header:\n{}",
            header,
        );

        // 3. The attach-success arm sets outcome = Attached.
        let body_end = fn_rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(fn_rest[1..].find("\n    pub fn "))
            .chain(fn_rest[1..].find("\n    pub(crate) fn "))
            .chain(fn_rest[1..].find("\n    pub(super) fn "))
            .chain(fn_rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(fn_rest.len());
        let body = &fn_rest[..body_end];
        assert!(
            body.contains("outcome = RestoreOutcome::Attached;"),
            "the attach-success arm of spawn_restored_session \
             MUST set `outcome = RestoreOutcome::Attached;` \
             (Issue J); body excerpt:\n{}",
            &body[..body.len().min(2500)],
        );
        // Ordering: the outcome flip must precede the Codex
        // primer evaluation. Find the attach-success block and
        // the primer match.
        let attach_set_idx = body
            .find("outcome = RestoreOutcome::Attached;")
            .expect("outcome flip presence already asserted");
        let primer_idx = body
            .find("let pending = match outcome {")
            .expect(
                "the `pending` computation MUST be a `match \
                 outcome` block so the attach arm can return \
                 None (Issue J)",
            );
        assert!(
            attach_set_idx < primer_idx,
            "the attach-success outcome flip MUST execute \
             BEFORE the `pending` computation reads it (Issue \
             J); attach-set at {}, primer at {}",
            attach_set_idx,
            primer_idx,
        );

        // 4. The Attached arm yields None, the Spawned arm
        // keeps the pre-fix logic.
        let primer_rest = &body[primer_idx..];
        let primer_end = primer_rest
            .find("};\n")
            .map(|i| i + 3)
            .unwrap_or(primer_rest.len());
        let primer_block = &primer_rest[..primer_end];
        assert!(
            primer_block.contains("RestoreOutcome::Attached => None,"),
            "the `pending` match's Attached arm MUST yield \
             `None` so no JSONL rebind priming happens on the \
             attach path (Issue J); primer block:\n{}",
            primer_block,
        );
        assert!(
            primer_block.contains("RestoreOutcome::Spawned =>"),
            "the `pending` match MUST keep the Spawned arm so \
             fresh start_session restores still prime the \
             rebind window (Issue J); primer block:\n{}",
            primer_block,
        );
        // The Spawned arm preserves the pre-fix behaviors:
        // codex_resume_baseline for transcript_id-Some, and
        // Some(Vec::new()) for claude|codex without a
        // transcript yet.
        assert!(
            primer_block.contains("codex_resume_baseline"),
            "the Spawned arm MUST preserve the \
             `codex_resume_baseline` priming for fresh codex \
             resumes (Issue J); primer block:\n{}",
            primer_block,
        );
        assert!(
            primer_block.contains("Some(Vec::new())"),
            "the Spawned arm MUST preserve the empty-Vec \
             priming for fresh claude/codex spawns (Issue J); \
             primer block:\n{}",
            primer_block,
        );

        // Caller-side: restore_sessions destructures the tuple.
        let restore_idx = src
            .find("fn restore_sessions(")
            .expect("restore_sessions must exist");
        let restore_rest = &src[restore_idx..];
        let restore_end = restore_rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(restore_rest[1..].find("\n    pub fn "))
            .chain(restore_rest[1..].find("\n    pub(crate) fn "))
            .chain(restore_rest[1..].find("\n    pub(super) fn "))
            .chain(restore_rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(restore_rest.len());
        let restore_body = &restore_rest[..restore_end];
        assert!(
            restore_body
                .contains("if let Some((ts, _outcome)) = self.spawn_restored_session("),
            "restore_sessions MUST destructure the \
             `(TerminalSession, RestoreOutcome)` tuple returned \
             by spawn_restored_session (Issue J); restore_sessions \
             body excerpt:\n{}",
            &restore_body[..restore_body.len().min(2000)],
        );
    }

    /// migrate-tui-local Issue K: the tombstone-restore daemon-
    /// spawn call MUST pass the tombstone's user-visible label
    /// (`&tomb.label`) as the daemon label arg — NOT
    /// `session_type`. The daemon stores its own copy from
    /// `start_session`'s `label` field and surfaces it via MCP
    /// `list_sessions`. Pre-fix the same `session_type` value
    /// went into both the type slot AND the label slot, so
    /// restored tombstones showed up daemon-side labelled
    /// `claude` / `codex` / `bash` instead of `reviewer` /
    /// `planner` / etc.
    #[test]
    fn t_migrate_tombstone_restore_uses_label_not_session_type() {
        let src = crate::app::APP_SRC_FOR_SCAN;

        // Bound the tombstone-restore function body.
        let fn_idx = src
            .find("fn restore_tombstones_for_workspace(")
            .expect("restore_tombstones_for_workspace must exist");
        let fn_rest = &src[fn_idx..];
        let fn_end = fn_rest[1..]
            .find("\n    fn ")
            .into_iter()
            .chain(fn_rest[1..].find("\n    pub fn "))
            .chain(fn_rest[1..].find("\n    pub(crate) fn "))
            .chain(fn_rest[1..].find("\n    pub(super) fn "))
            .chain(fn_rest[1..].find("\n#[cfg(test)]"))
            .min()
            .map(|i| 1 + i)
            .unwrap_or(fn_rest.len());
        let body = &fn_rest[..fn_end];

        // Locate the daemon-spawn call inside the function and
        // inspect its argv list.
        let call_idx = body
            .find("self.try_spawn_via_daemon(")
            .expect(
                "restore_tombstones_for_workspace MUST call \
                 self.try_spawn_via_daemon (post-migrate-tui-local)",
            );
        let call_end = body[call_idx..]
            .find(") {")
            .map(|i| call_idx + i)
            .unwrap_or(body.len());
        let call_args = &body[call_idx..call_end];

        // The label arg MUST be `&tomb.label` — the tombstone's
        // user-visible label, not the session_type discriminator.
        assert!(
            call_args.contains("&tomb.label,"),
            "the tombstone-restore daemon spawn MUST pass \
             `&tomb.label` as the label arg so the daemon's \
             stored title matches the user-visible label (Issue \
             K); call args:\n{}",
            call_args,
        );

        // Regression: the pre-fix shape passed `session_type` in
        // both consecutive slots (type AND label). The label
        // arg must NOT appear immediately after the type arg as
        // a duplicated `session_type,` line.
        //
        // Slice just past the type arg (the first `session_type,`
        // line) and check the next non-whitespace token is NOT
        // another `session_type,`.
        let type_slot_idx = call_args
            .find("session_type,\n")
            .expect("call must pass session_type as the type arg");
        let post_type = &call_args[type_slot_idx + "session_type,\n".len()..];
        // The next non-whitespace token must be the label arg
        // — currently `&tomb.label,`. A regression that puts
        // `session_type,` back in would fail this pin.
        let trimmed = post_type.trim_start();
        assert!(
            !trimmed.starts_with("session_type,"),
            "regression pin: the label slot in the tombstone-\
             restore daemon spawn MUST NOT be `session_type,` \
             (Issue K — that was the pre-fix bug that made \
             restored sessions show up as `claude`/`codex`/\
             `bash` daemon-side); call args:\n{}",
            call_args,
        );
        assert!(
            trimmed.starts_with("&tomb.label,"),
            "the label slot MUST be `&tomb.label,` immediately \
             after the type slot (Issue K); post-type slice \
             head:\n{}",
            &trimmed[..trimmed.len().min(200)],
        );
    }
}

#[cfg(test)]
pub(crate) mod revive_session_tests {
    //! A-R (`revive_active_session`) behavior pins: the guards that keep
    //! revive scoped to genuinely-dead, non-workflow sessions, and the
    //! remote branch's fail-closed handling when the host daemon can't be
    //! reached. The daemon-side respawn mechanics are pinned in
    //! `cm-daemon`'s `revive_*` tests; the local spawn path reuses
    //! `spawn_restored_session`, pinned by the startup-restore suite.
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn review_rotation_confirmation_preserves_focused_host() {
        use crate::app::sections::layout_tests::{bare_ws, test_app};
        let mut app = test_app();
        let a = cm_daemon::host_id::HostId::new("missing-a");
        let b = cm_daemon::host_id::HostId::new("missing-b");
        let make = |host| {
            let session = crate::session::Session::new("/bin/true", &[], 80, 24, None, HashMap::new(), None).unwrap();
            let mut ts = make_simple_session_with_uid("same".into(), "test", "claude", session, None);
            ts.host_id = host;
            ts
        };
        let mut ws = bare_ws("ws");
        ws.sessions.push(make(a));
        ws.sessions.push(make(b.clone()));
        app.workspaces = vec![ws];
        app.cursor = Cursor::Session(0, 1);
        app.rotate_active_session();
        let (uid, host) = match &app.input_mode {
            InputMode::Confirm { action: ConfirmAction::RotateTranscript { uid, host }, .. } => (uid.clone(), host.clone()),
            _ => panic!("rotation confirmation was not shown"),
        };
        app.rotate_session(&host, &uid);
        let status = status_text(&app);
        println!("focused host={b}; status={status}");
        assert!(status.contains("missing-b"), "rotation must address the host that was confirmed");
    }

    pub(crate) fn dummy_ts(uid: &str, exited: bool, host: cm_daemon::host_id::HostId) -> TerminalSession {
        let mut session = crate::session::Session::new(
            "/bin/true",
            &[],
            80,
            24,
            None,
            HashMap::new(),
            None,
        )
        .expect("dummy session");
        session.exited = exited;
        TerminalSession {
            org: None,
            model: None,
            model_source: None,
            starting_model: None,
            capacity_downgrade_owner_locked: false,
            effort: None,
            effort_source: None,
            color: None,
            uid: uid.into(),
            label: "claude".into(),
            session_type: "claude".into(),
            session,
            status: SessionStatus::Idle,
            idle_since: None,
            last_write_at: None,
            transcript_id: Some("11111111-2222-3333-4444-555555555555".into()),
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
            host_id: host,
        }
    }

    fn app_with_session(ts: TerminalSession) -> App {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        app.workspaces.push(Workspace {
            org: None,
            color: None,
            pinned: false,
            id: "ws-revive".into(),
            name: "revive".into(),
            is_closed: false,
            is_cloud: false,
            repo_url: None,
            worktree_path: Some(std::env::temp_dir()),
            main_repo_path: None,
            worker_vm: None,
            worker_zone: None,
            host_id: cm_daemon::host_id::HostId::local(),
            sessions: vec![ts],
            tombstones: Vec::new(),
        });
        app.cursor = Cursor::Session(0, 0);
        // Manifest saves no-op (no disk writes) — in-memory asserts only.
        app.sessions_restored = false;
        app
    }

    fn status_text(app: &App) -> String {
        app.status_msg
            .as_ref()
            .map(|(m, _)| m.clone())
            .unwrap_or_default()
    }

    /// Apply A-R / A-O worker results, as the main loop does each tick.
    fn settle_restarts(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !app.restarts.is_empty() || !app.restores.is_empty() {
            assert!(Instant::now() < deadline, "restart worker never finished");
            std::thread::sleep(Duration::from_millis(10));
            app.drain_restarts();
        }
    }

    /// A host that accepts connections and never answers: Owner's link on
    /// 2026-10-16, where every RPC ran out its full budget.
    fn silent_host() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("silent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for conn in listener.incoming() {
                held.push(conn);
            }
        });
        (dir, socket)
    }

    fn app_on_silent_host(ts_uid: &str) -> (App, tempfile::TempDir) {
        let slow = cm_daemon::host_id::HostId::new("slow");
        let (dir, socket) = silent_host();
        let mut app = app_with_session(dummy_ts(ts_uid, true, slow.clone()));
        app.workspaces[0].host_id = slow.clone();
        app.host_pool = std::sync::Arc::new(
            crate::host_pool::HostPool::from_config(&hosts_with(&slow, socket)).expect("pool"),
        );
        (app, dir)
    }

    /// 2026-10-16: A-R over a slow link froze keyboard input to every pane
    /// while its RPCs ran out their budgets on the input thread. It now
    /// returns at once; the outcome lands on a later tick.
    #[test]
    fn a_r_on_a_silent_host_returns_at_once_and_reports_the_failure_later() {
        let (mut app, _dir) = app_on_silent_host("ts-aaaaaaaaaaaaaa0b-0");
        let started = Instant::now();
        app.revive_active_session();
        assert!(started.elapsed() < Duration::from_millis(500), "A-R blocked input for {:?}", started.elapsed());
        assert!(status_text(&app).starts_with("Checking claude"), "{}", status_text(&app));
        app.revive_active_session();
        assert!(status_text(&app).contains("already in progress"), "{}", status_text(&app));
        settle_restarts(&mut app);
        assert!(status_text(&app).starts_with("Recovery needs attention: Background preflight failed; session was not stopped:"), "{}", status_text(&app));
        assert!(app.workspaces[0].sessions[0].session.exited);
        assert!(app.pending_remote_reattach.is_empty());
    }

    /// How the scripted host answers `kill_session`.
    #[derive(Clone, Copy)]
    enum KillReply {
        /// The kill lands but the reply never arrives (Owner's slow link).
        Lost,
        /// A second A-R: the first one's kill already landed.
        AlreadyExited,
    }

    /// A host that kills, lists nothing, and answers `session.revive` with
    /// `revive_ok`. Returns how many revives it served.
    fn scripted_host(
        kill: KillReply,
        revive_ok: bool,
    ) -> (tempfile::TempDir, std::path::PathBuf, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use cm_daemon::control::protocol::{ErrorBody, ErrorCode, Response};
        use cm_daemon::control::wire;
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("scripted.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let revives = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let served = std::sync::Arc::clone(&revives);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut stream) = conn else { return };
                let Ok(Some(req)) = wire::read_request(&mut stream) else { continue };
                let error = |message: &str| Response {
                    id: req.id.clone(),
                    ok: false,
                    result: None,
                    error: Some(ErrorBody { code: ErrorCode::NotFound, message: message.into() }),
                };
                let ok = |result| Response { id: req.id.clone(), ok: true, result: Some(result), error: None };
                let resp = match (req.method.as_str(), kill) {
                    ("kill_session", KillReply::Lost) => continue,
                    ("kill_session", KillReply::AlreadyExited) => error("session already exited"),
                    ("list_sessions", _) => ok(serde_json::json!([])),
                    ("session.revive", _) => {
                        served.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if revive_ok { ok(serde_json::json!({})) } else { error("no transcript") }
                    }
                    _ => error("unexpected method"),
                };
                let _ = wire::write_response(&mut stream, &resp);
            }
        });
        (dir, socket, revives)
    }

    fn live_app_on(socket: std::path::PathBuf, uid: &str) -> App {
        let host = cm_daemon::host_id::HostId::new("scripted");
        let mut app = app_with_session(dummy_ts(uid, false, host.clone()));
        // 8db86a7d moved Claude restarts to preflight/confirm. Codex still
        // exercises the kill/list/revive path and its lost-reply handling.
        app.workspaces[0].sessions[0].session_type = "codex".into();
        app.workspaces[0].host_id = host.clone();
        app.workspaces[0].sessions[0].session.daemon_session_uid = Some(uid.into());
        app.host_pool = std::sync::Arc::new(
            crate::host_pool::HostPool::from_config(&hosts_with(&host, socket)).expect("pool"),
        );
        app
    }

    /// 2026-10-18, Swarm-Coord: A-R's kill landed but its reply was lost, so
    /// the restart gave up with the session dead behind a live-looking row,
    /// and every later A-R failed on "already exited". Both now revive.
    #[test]
    fn a_r_revives_when_the_kill_reply_is_lost_or_the_session_already_exited() {
        for (kill, uid) in [
            (KillReply::Lost, "ts-aaaaaaaaaaaaaa13-0"),
            (KillReply::AlreadyExited, "ts-aaaaaaaaaaaaaa14-0"),
        ] {
            let (_dir, socket, revives) = scripted_host(kill, true);
            let mut app = live_app_on(socket, uid);
            app.revive_active_session();
            assert!(status_text(&app).starts_with("Restarting"), "{}", status_text(&app));
            settle_restarts(&mut app);
            assert!(status_text(&app).contains("restarted"), "{}", status_text(&app));
            assert_eq!(revives.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert!(!app.workspaces[0].sessions[0].session.exited);
        }
    }

    /// Antigravity restarts use the asynchronous daemon preflight path.
    #[test]
    fn antigravity_restart_uses_daemon_worker() {
        let uid = "ts-aaaaaaaaaaaaaa17-0";
        let mut ts = dummy_ts(uid, false, cm_daemon::host_id::HostId::local());
        ts.session_type = "antigravity".into();
        ts.session.daemon_session_uid = Some(uid.into());
        let mut app = app_with_session(ts);
        app.revive_active_session();
        assert!(!app.workspaces[0].sessions[0].session.exited);
        assert!(app.restart_in_flight(&cm_daemon::host_id::HostId::local(), uid));
        assert!(app.restart_suppressed_exit_uids.contains(&session_key(&cm_daemon::host_id::HostId::local(), uid)));
    }

    #[test]
    fn antigravity_startup_restore_never_falls_back_to_a_shell() {
        let uid = "ts-aaaaaaaaaaaaaa18-0";
        let mut ts = dummy_ts(uid, true, cm_daemon::host_id::HostId::local());
        ts.session_type = "antigravity".into();
        let app = app_with_session(ts);
        let entry = app.workspaces[0].sessions[0].to_manifest_entry();
        // Dead restore must refuse even though the generic shell fallback
        // could successfully launch /bin/bash in this worktree.
        assert!(app
            .spawn_restored_session(&entry, &app.workspaces[0], (80, 24), &Default::default())
            .is_none());
        // A stale live-UID snapshot must also refuse on attach failure;
        // it may never fall through to spawn or a shell.
        let live = std::collections::HashSet::from([uid.to_string()]);
        assert!(app
            .spawn_restored_session(&entry, &app.workspaces[0], (80, 24), &live)
            .is_none());
    }

    #[test]
    fn antigravity_live_startup_restore_only_attaches() {
        use cm_daemon::control::{
            protocol::{ErrorCode, Response},
            wire,
        };
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let uid = "ts-aaaaaaaaaaaaaa19-0";
        let server = std::thread::spawn(move || {
            // The current attach path must not request start_session. A
            // direct attach is enough to serve a live daemon-owned agy PTY.
            let (mut stream, _) = listener.accept().unwrap();
            let req = wire::read_request(&mut stream).unwrap().unwrap();
            assert_eq!(req.method, "attach.direct");
            wire::write_response(&mut stream,&Response::ok(req.id,serde_json::json!({"session_uid":uid,"replay":"screen","stream_id":1,"offset":0}))).unwrap();
            // resize is asynchronous and engine-neutral; accept its RPC too.
            listener.set_nonblocking(true).unwrap();
            for _ in 0..30 {
                if let Ok((mut s, _)) = listener.accept() {
                    if let Ok(Some(req)) = wire::read_request(&mut s) {
                        assert_ne!(req.method, "start_session");
                        let response = Response::err(req.id, ErrorCode::NotFound, "test fixture");
                        let _ = wire::write_response(&mut s, &response);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let mut ts = dummy_ts(uid, false, cm_daemon::host_id::HostId::local());
        ts.session_type = "antigravity".into();
        let mut app = app_with_session(ts);
        app.host_pool = std::sync::Arc::new(
            crate::host_pool::HostPool::from_config(&crate::hosts::HostsConfig {
                hosts: vec![crate::hosts::HostConfig {
                    id: cm_daemon::host_id::HostId::local(),
                    transport: crate::hosts::HostTransport::Unix { socket },
                    default: true,
                    operator_token: None,
                    operator_token_file: None,
                }],
            })
            .unwrap(),
        );
        let entry = app.workspaces[0].sessions[0].to_manifest_entry();
        let live = std::collections::HashSet::from([uid.to_string()]);
        let restored = app
            .spawn_restored_session(&entry, &app.workspaces[0], (80, 24), &live)
            .unwrap();
        assert!(matches!(restored.1, super::super::RestoreOutcome::Attached));
        assert_eq!(restored.0.session_type, "antigravity");
        assert_eq!(restored.0.session.daemon_session_uid.as_deref(), Some(uid));
        assert!(restored.0.pending_jsonl_files.is_none());
        drop(restored);
        server.join().unwrap();
    }

    /// A restart that gives up after its exit was suppressed shows the row
    /// as exited, so the next A-R revives instead of killing a dead uid.
    #[test]
    fn a_failed_restart_whose_exit_was_suppressed_leaves_the_row_exited() {
        let uid = "ts-aaaaaaaaaaaaaa15-0";
        let (_dir, socket, revives) = scripted_host(KillReply::AlreadyExited, false);
        let mut app = live_app_on(socket, uid);
        app.revive_active_session();
        // The Exited diff consumed the marker while the worker ran.
        assert!(app.restart_suppressed_exit_uids.remove(&session_key(&cm_daemon::host_id::HostId::new("scripted"), uid)));
        settle_restarts(&mut app);
        assert!(status_text(&app).starts_with("Revive failed"), "{}", status_text(&app));
        assert_eq!(revives.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(app.workspaces[0].sessions[0].session.exited);
        assert!(app.restart_suppressed_exit_uids.is_empty());
    }

    /// A-w on a remote session: the row closes at once; the kill RPC runs
    /// on a worker.
    #[test]
    fn closing_a_remote_session_on_a_silent_host_returns_at_once() {
        let (mut app, _dir) = app_on_silent_host("ts-aaaaaaaaaaaaaa0d-0");
        app.workspaces[0].sessions[0].session.exited = false;
        app.workspaces[0].sessions[0].session.daemon_session_uid = Some("ts-aaaaaaaaaaaaaa0d-0".into());
        let started = Instant::now();
        app.close_active_session();
        assert!(started.elapsed() < Duration::from_millis(500), "A-w blocked input for {:?}", started.elapsed());
        assert!(app.workspaces[0].sessions.is_empty());
        assert_eq!(app.workspaces[0].tombstones.len(), 1);
    }

    /// Remote A-s: the add RPC and the attach run on a worker.
    #[test]
    fn adding_a_session_on_a_silent_host_returns_at_once() {
        let (mut app, _dir) = app_on_silent_host("ts-aaaaaaaaaaaaaa0e-0");
        let host = app.workspaces[0].host_id.clone();
        let started = Instant::now();
        app.add_remote_session(&host, 0, "codex", None, None, None, None, None);
        assert!(started.elapsed() < Duration::from_millis(500), "A-s blocked input for {:?}", started.elapsed());
        assert!(status_text(&app).starts_with("Starting codex on `slow`"), "{}", status_text(&app));
        let deadline = Instant::now() + Duration::from_secs(20);
        while !app.remote_adds.is_empty() {
            assert!(Instant::now() < deadline, "add worker never finished");
            std::thread::sleep(Duration::from_millis(10));
            app.drain_restarts();
        }
        assert!(status_text(&app).starts_with("Remote add_session failed"), "{}", status_text(&app));
        assert_eq!(app.workspaces[0].sessions.len(), 1, "no row for a failed add");
    }

    fn assert_prompt(started: Instant, what: &str) {
        assert!(started.elapsed() < Duration::from_millis(500), "{what} blocked input for {:?}", started.elapsed());
    }

    /// A-f's `start_workflow` has a 150 s budget; on a silent host it used
    /// to hold input for all of it.
    #[test]
    fn a_f_on_a_silent_host_returns_at_once() {
        let (mut app, _dir) = app_on_silent_host("ts-aaaaaaaaaaaaaa0f-0");
        app.workspaces[0].sessions[0].session.exited = false;
        let id = app.workspaces[0].id.clone();
        let started = Instant::now();
        app.launch_workflow_via_daemon(&id, "feedback", &[], None, None);
        assert_prompt(started, "A-f");
        assert!(status_text(&app).starts_with("Launching feedback"), "{}", status_text(&app));
        app.launch_workflow_via_daemon(&id, "feedback", &[], None, None);
        assert!(status_text(&app).contains("Already in progress"), "{}", status_text(&app));
    }

    /// A-e's global-perms save: the row changes only after the daemon
    /// answers, and a failure says so.
    #[test]
    fn global_perms_save_on_a_silent_host_returns_at_once_and_leaves_the_row_unchanged() {
        let (mut app, _dir) = app_on_silent_host("ts-aaaaaaaaaaaaaa10-0");
        app.workspaces[0].sessions[0].session.exited = false;
        let started = Instant::now();
        let host = app.workspaces[0].sessions[0].host_id.clone();
        app.set_session_global_perms(&host, "ts-aaaaaaaaaaaaaa10-0", true, true);
        assert_prompt(started, "global-perms save");
        assert!(status_text(&app).contains("applying global permissions"), "{}", status_text(&app));
        assert!(!app.workspaces[0].sessions[0].global_perms, "not granted before the daemon answers");
        app.settle_background();
        assert!(status_text(&app).contains("global-perms change failed"), "{}", status_text(&app));
        assert!(!app.workspaces[0].sessions[0].global_perms, "a failed push leaves the row as it was");
    }

    /// A-s → Resume on a remote workspace lists its transcripts over the
    /// link; a failure returns to the form with what was typed.
    #[test]
    fn transcript_picker_on_a_silent_host_returns_at_once_and_restores_the_form() {
        let (mut app, _dir) = app_on_silent_host("ts-aaaaaaaaaaaaaa11-0");
        let id = app.workspaces[0].id.clone();
        let started = Instant::now();
        app.open_transcript_picker(TranscriptPickTarget::NewTerminalSession {
            workspace_id: id.clone(),
            session_type: "claude".into(),
            task_id: None,
            existing_seed_from: None,
            existing_resume_from: None,
        });
        assert_prompt(started, "the transcript picker");
        assert!(status_text(&app).starts_with("Loading transcripts"), "{}", status_text(&app));
        app.settle_background();
        assert!(status_text(&app).starts_with("Transcript catalog"), "{}", status_text(&app));
        assert!(
            matches!(&app.input_mode, InputMode::NewTerminalSession { workspace_id, .. } if *workspace_id == id),
            "back on the A-s form",
        );
    }

    /// A cross-host new workspace provisions a checkout before replying.
    #[test]
    fn new_workspace_on_a_silent_host_returns_at_once() {
        let (mut app, _dir) = app_on_silent_host("ts-aaaaaaaaaaaaaa12-0");
        app.workspaces[0].repo_url = Some("https://example.invalid/repo".into());
        let id = app.workspaces[0].id.clone();
        let host = app.workspaces[0].host_id.clone();
        let started = Instant::now();
        app.new_workspace_on_host(&id, &host, "bash", None, None, None, None);
        assert_prompt(started, "new workspace on host");
        assert!(status_text(&app).starts_with("Creating the workspace"), "{}", status_text(&app));
        assert_eq!(app.workspaces.len(), 1, "nothing added until the host answers");
    }

    /// The same for A-O on a remote workspace: its revives run serially,
    /// one RPC budget each.
    #[test]
    fn a_o_on_a_silent_host_returns_at_once_and_keeps_the_tombstones_listed() {
        let (mut app, _dir) = app_on_silent_host("ts-aaaaaaaaaaaaaa0c-0");
        let ws = &mut app.workspaces[0];
        ws.sessions.clear();
        ws.tombstones = vec![SessionTombstone {
            entry: None,
            uid: "ts-dead-2".into(),
            managed_by_uid: None,
            label: "worker".into(),
            session_type: "codex".into(),
            task_id: None,
            last_transcript_id: Some("tid".into()),
            worktree_path: Some(std::env::temp_dir()),
            generation: 0,
            exited_at: 1.0,
        }];
        let id = app.workspaces[0].id.clone();
        let started = Instant::now();
        app.restore_tombstones_for_workspace(&id);
        assert!(started.elapsed() < Duration::from_millis(500), "A-O blocked input for {:?}", started.elapsed());
        assert!(status_text(&app).starts_with("Restoring 1 session on `slow`"), "{}", status_text(&app));
        assert_eq!(app.workspaces[0].tombstones.len(), 1, "listed while the revive is in flight");
        settle_restarts(&mut app);
        let status = status_text(&app);
        assert!(status.starts_with("Restored 0/1 session on `slow`"), "{status}");
        assert_eq!(app.workspaces[0].tombstones.len(), 1);
    }

    /// A-R on a LIVE session is a forced restart: kill the daemon child,
    /// then revive. The kill step needs a daemon binding to target — a
    /// live session without one (this fixture; e.g. a cloud SSH view) is
    /// refused with a hint and the slot is untouched.
    #[test]
    fn revive_live_session_without_daemon_binding_is_refused() {
        let ts = dummy_ts("ts-aaaaaaaaaaaaaa01-0", false, cm_daemon::host_id::HostId::local());
        let mut app = app_with_session(ts);
        app.revive_active_session();
        assert!(
            status_text(&app).contains("daemon-owned"),
            "live non-daemon session refused with a hint, got: {}",
            status_text(&app),
        );
        assert_eq!(app.workspaces[0].sessions[0].uid, "ts-aaaaaaaaaaaaaa01-0");
        assert!(!app.workspaces[0].sessions[0].session.exited);
    }

    /// Workflow participants are workflow-engine-owned; revive refuses
    /// them and points at A-U (resume the run) instead.
    #[test]
    fn revive_refuses_workflow_participant() {
        let mut ts =
            dummy_ts("ts-aaaaaaaaaaaaaa02-0", true, cm_daemon::host_id::HostId::local());
        ts.workflow_run_id = Some("wf-1".into());
        let mut app = app_with_session(ts);
        app.revive_active_session();
        assert!(
            status_text(&app).contains("Workflow participant"),
            "workflow participant refused, got: {}",
            status_text(&app),
        );
        assert!(
            app.workspaces[0].sessions[0].session.exited,
            "slot left as-is",
        );
    }

    /// Continuous sessions are scheduler-owned; revive refuses them (an
    /// on-demand revive could double-spawn against supervision).
    #[test]
    fn revive_refuses_continuous_session() {
        let mut ts =
            dummy_ts("ts-aaaaaaaaaaaaaa04-0", true, cm_daemon::host_id::HostId::local());
        ts.continuous_task_id = Some("ct-1".into());
        let mut app = app_with_session(ts);
        app.revive_active_session();
        assert!(
            status_text(&app).contains("Continuous session"),
            "continuous session refused, got: {}",
            status_text(&app),
        );
        assert!(
            app.workspaces[0].sessions[0].session.exited,
            "slot left as-is",
        );
    }

    fn hosts_with(remote: &cm_daemon::host_id::HostId, socket: std::path::PathBuf) -> crate::hosts::HostsConfig {
        crate::hosts::HostsConfig {
            hosts: vec![
                crate::hosts::HostConfig {
                    id: cm_daemon::host_id::HostId::local(),
                    transport: crate::hosts::HostTransport::Unix {
                        socket: std::env::temp_dir().join("cm-restore-test-nonexistent-local.sock"),
                    },
                    default: true,
                    operator_token: None,
                    operator_token_file: None,
                },
                crate::hosts::HostConfig {
                    id: remote.clone(),
                    transport: crate::hosts::HostTransport::Unix { socket },
                    default: false,
                    operator_token: None,
                    operator_token_file: None,
                },
            ],
        }
    }

    /// 2026-10-12: A-O on a cloud workspace failed with "not yet supported"
    /// and the emptied workspace was auto-closed seconds later. Remote
    /// restore now revives each tombstone at its own uid on the owning
    /// daemon, queues the reattach, reopens its done task, and the
    /// reopened workspace survives the sweeps.
    #[test]
    fn remote_restore_revives_tombstones_on_their_host_and_the_workspace_stays_open() {
        let _home = crate::test_support::home_lock();
        let (socket, worktree, daemon, stop, handle) =
            crate::client_session::tests::start_test_daemon("ws-cloud");
        let sessions = cm_daemon::host_id::HostId::new("sessions");
        let mut app = app_with_session(dummy_ts("ts-aaaaaaaaaaaaaa09-0", true, sessions.clone()));
        app.host_pool = std::sync::Arc::new(
            crate::host_pool::HostPool::from_config(&hosts_with(&sessions, socket.clone())).expect("pool"),
        );
        let uid = crate::client_session::tests::test_uid();
        let ws = &mut app.workspaces[0];
        ws.id = "ws-cloud".into();
        ws.name = "Native-Rollout-Perf".into();
        ws.host_id = sessions.clone();
        ws.worktree_path = Some(worktree.clone());
        ws.sessions.clear();
        ws.is_closed = true;
        ws.tombstones = vec![SessionTombstone {
            entry: None,
            uid: uid.clone(),
            managed_by_uid: None,
            label: "Native-Rollout-Perf".into(),
            session_type: "bash".into(),
            task_id: Some("fb838659".into()),
            last_transcript_id: None,
            worktree_path: Some(worktree.clone()),
            generation: 0,
            exited_at: 1.0,
        }];
        app.auto_close_workspaces.insert("ws-cloud".into());

        assert!(app.reopen_workspace_by_id("ws-cloud"));
        assert!(!app.auto_close_workspaces.contains("ws-cloud"), "a reopen claims the workspace");
        app.restore_tombstones_for_workspace("ws-cloud");
        settle_restarts(&mut app);

        let status = status_text(&app);
        assert!(status.starts_with("Restored 1/1 session on `sessions`"), "{status}");
        assert!(app.workspaces[0].tombstones.is_empty());
        assert_eq!(app.pending_remote_reattach.len(), 1, "the row binds through deferred reattach");
        assert_eq!(app.pending_remote_reattach[0].ws_id(), "ws-cloud");
        {
            let d = daemon.lock().unwrap();
            let revived = d.sessions.get(&uid).expect("revived at the SAME uid on its host");
            assert_eq!(revived.task_id.as_deref(), Some("fb838659"));
        }

        // Neither sweep closes it: not with the reattach pending, and not
        // after it (the reopen is Owner's claim) — even off the cursor.
        app.cursor = Cursor::Section("elsewhere".into());
        app.reap_spent_workspaces();
        assert!(!app.workspaces[0].is_closed);
        app.pending_remote_reattach.clear();
        app.reap_spent_workspaces();
        assert!(!app.close_agent_marker_if_empty(0));
        assert!(!app.workspaces[0].is_closed, "a reopened workspace is never auto-closed");

        let _ = crate::client_session::rpc_kill_session(&socket, "op-test", &uid);
        crate::client_session::tests::stop_test_daemon(&socket, stop, handle);
    }

    /// A failed remote revive keeps the tombstone listed and says why.
    #[test]
    fn remote_restore_failure_keeps_tombstones_and_reports_them() {
        let ghost = cm_daemon::host_id::HostId::new("ghost");
        let mut app = app_with_session(dummy_ts("ts-aaaaaaaaaaaaaa0a-0", true, ghost.clone()));
        app.host_pool = std::sync::Arc::new(
            crate::host_pool::HostPool::from_config(&hosts_with(
                &ghost,
                std::env::temp_dir().join("cm-restore-test-nonexistent-ghost.sock"),
            ))
            .expect("pool"),
        );
        let ws = &mut app.workspaces[0];
        ws.host_id = ghost.clone();
        ws.sessions.clear();
        ws.tombstones = vec![SessionTombstone {
            entry: None,
            uid: "ts-dead-1".into(),
            managed_by_uid: None,
            label: "worker".into(),
            session_type: "codex".into(),
            task_id: None,
            last_transcript_id: Some("tid".into()),
            worktree_path: None,
            generation: 0,
            exited_at: 1.0,
        }];
        let id = app.workspaces[0].id.clone();
        app.restore_tombstones_for_workspace(&id);
        settle_restarts(&mut app);
        let status = status_text(&app);
        assert!(status.starts_with("Restored 0/1 session on `ghost`"), "{status}");
        assert!(status.contains("failed (still listed, A-O retries): worker:"), "{status}");
        assert_eq!(app.workspaces[0].tombstones.len(), 1);
        assert!(app.pending_remote_reattach.is_empty());
        let entry = remote_revive_entry(&app.workspaces[0].tombstones[0], &ghost);
        assert_eq!((entry.uid.as_str(), entry.transcript_id.as_deref()), ("ts-dead-1", Some("tid")));
        assert!(entry.last_exit.is_none());
    }

    /// Remote branch, fail-closed: when the `session.revive` RPC can't
    /// reach the host daemon, the slot stays dead and nothing is queued
    /// for reattach — no half-revived state.
    #[test]
    fn revive_remote_rpc_failure_leaves_slot_dead() {
        let ghost = cm_daemon::host_id::HostId::new("ghost");
        let ts = dummy_ts("ts-aaaaaaaaaaaaaa03-0", true, ghost.clone());
        let mut app = app_with_session(ts);
        // A unix host whose socket doesn't exist: `for_host` resolves a
        // path, the RPC dial fails immediately (no ssh, no timeout).
        let hosts = crate::hosts::HostsConfig {
            hosts: vec![
                crate::hosts::HostConfig {
                    id: cm_daemon::host_id::HostId::local(),
                    transport: crate::hosts::HostTransport::Unix {
                        socket: std::env::temp_dir()
                            .join("cm-revive-test-nonexistent-local.sock"),
                    },
                    default: true,
                    operator_token: None,
                    operator_token_file: None,
                },
                crate::hosts::HostConfig {
                    id: ghost,
                    transport: crate::hosts::HostTransport::Unix {
                        socket: std::env::temp_dir()
                            .join("cm-revive-test-nonexistent-ghost.sock"),
                    },
                    default: false,
                    operator_token: None,
                    operator_token_file: None,
                },
            ],
        };
        app.host_pool = std::sync::Arc::new(
            crate::host_pool::HostPool::from_config(&hosts).expect("pool"),
        );
        app.revive_active_session();
        settle_restarts(&mut app);
        assert!(
            status_text(&app).starts_with("Recovery needs attention: Background preflight failed; session was not stopped:"),
            "RPC failure surfaced, got: {}",
            status_text(&app),
        );
        let ts = &app.workspaces[0].sessions[0];
        assert!(ts.session.exited, "slot stays dead on RPC failure");
        assert!(
            app.pending_remote_reattach.is_empty(),
            "nothing queued for reattach on RPC failure",
        );
        assert!(
            !app.reconnecting_sessions.contains(&session_key(&ts.host_id, &ts.uid)),
            "not marked reconnecting on RPC failure",
        );
    }
}

#[cfg(test)]
mod spent_workspace_tests {
    //! Pins for the hoisted spent-workspace cleanup: `workspace_is_spent`
    //! (the pure decision) and `reap_spent_workspaces` (the sweep at the
    //! `reconcile_tasks` tail that replaced the per-site
    //! `maybe_reap_spent_workspace` calls). The load-bearing regressions:
    //! an adoption-minted marker whose deferred attach never bound a
    //! session ("agent: …", zero sessions, zero tombstones) must be
    //! reaped, while a fresh user slot, a leaked-session row, a
    //! still-active task, and an attach-pending remote workspace must
    //! all survive the sweep.
    use super::*;
    use std::collections::HashMap;

    fn ws(name: &str) -> Workspace {
        Workspace {
            org: None,
            color: None,
            pinned: false,
            id: format!("ws-{}", name.replace(' ', "-")),
            name: name.to_string(),
            is_closed: false,
            is_cloud: false,
            repo_url: None,
            worktree_path: None,
            main_repo_path: None,
            worker_vm: None,
            worker_zone: None,
            host_id: cm_daemon::host_id::HostId::local(),
            sessions: vec![],
            tombstones: vec![],
        }
    }

    fn tomb(task_id: Option<&str>) -> SessionTombstone {
        SessionTombstone {
            entry: None,
            uid: "ts-dead-0".into(),
            managed_by_uid: Some("ts-orch-0".into()),
            label: "worker".into(),
            session_type: "claude".into(),
            task_id: task_id.map(str::to_string),
            last_transcript_id: None,
            worktree_path: None,
            generation: 0,
            exited_at: 1.0,
        }
    }

    fn task(task_id: &str, ws_id: Option<&str>, status: TaskStatus) -> TaskEntry {
        TaskEntry {
            task_id: Some(task_id.to_string()),
            name: task_id.to_string(),
            api_status: status,
            repo_url: None,
            prompt: None,
            wip_branch: None,
            session_id: None,
            blocked_at: None,
            is_cloud: false,
            is_continuous: false,
            workspace_id: ws_id.map(str::to_string),
            project: None,
            parent_task_id: None,
            worktree_mode: WorktreeMode::Inherit,
            metadata: None,
        }
    }

    /// The pre-hoist core case: a used (tombstoned), unbound workspace
    /// with nothing running is spent.
    #[test]
    fn tombstoned_unbound_workspace_is_spent() {
        let mut w = ws("done-work");
        w.tombstones.push(tomb(Some("t-done")));
        assert!(App::workspace_is_spent(&w, &[]));
    }

    /// Screenshot regression (OPT-4295 / OPT-4305): an adoption-minted
    /// marker whose deferred attach never bound a session has NEITHER
    /// sessions NOR tombstones — the "agent: " name (minted only by
    /// `resolve_adopt_workspace`) is the used-evidence that lets the
    /// sweep reap it instead of it lingering as a stray header.
    #[test]
    fn never_bound_agent_marker_is_spent() {
        let w = ws("agent: OPT-4295 Raleigh News &amp; Observer");
        assert!(w.sessions.is_empty() && w.tombstones.is_empty());
        assert!(App::workspace_is_spent(&w, &[]));
    }

    /// A fresh empty slot (A-n, reconcile auto-provision) has no
    /// used-evidence — never reaped while it waits for its first session.
    #[test]
    fn fresh_user_slot_is_not_spent() {
        assert!(!App::workspace_is_spent(&ws("my-new-workspace"), &[]));
    }

    /// Renaming a marker via A-e claims it: without the "agent: " prefix
    /// the tombstone requirement is back in force.
    #[test]
    fn renamed_marker_regains_tombstone_requirement() {
        assert!(!App::workspace_is_spent(&ws("keep this one"), &[]));
    }

    /// A bound task that isn't Done keeps the workspace open — the
    /// stray-but-live condition the operator wants visible.
    #[test]
    fn bound_active_task_keeps_workspace_open() {
        let mut w = ws("agent: BUG-999 fix");
        w.tombstones.push(tomb(Some("t-999")));
        for status in [TaskStatus::Running, TaskStatus::Blocked] {
            let tasks = vec![task("t-999", Some(&w.id), status)];
            assert!(!App::workspace_is_spent(&w, &tasks));
        }
        let tasks = vec![task("t-999", Some(&w.id), TaskStatus::Done)];
        assert!(App::workspace_is_spent(&w, &tasks));
    }

    /// New gate added with the hoist: a still-active task referenced only
    /// by a tombstone's `task_id` (its TaskEntry never bound to the
    /// synthetic workspace id — e.g. a remote worktree path local
    /// recovery can't match) also keeps the workspace open. A dead
    /// session under a running task is a leaked session, not litter.
    #[test]
    fn tombstone_task_still_active_keeps_workspace_open() {
        let mut w = ws("agent: SCRAPER-042 fix");
        w.tombstones.push(tomb(Some("t-042")));
        let tasks = vec![task("t-042", None, TaskStatus::Running)];
        assert!(!App::workspace_is_spent(&w, &tasks));
        // Task gone from the retained set (reconcile drops terminal
        // tasks) → reads as terminal → spent.
        assert!(App::workspace_is_spent(&w, &[]));
    }

    /// Continuous-orchestrator regression (the momentum-detective pile-up):
    /// a continuous task is perpetually `running` — the scheduler owns it
    /// and it never flips Done — so it must NOT hold its per-run agent
    /// markers open, via either liveness edge. The identical shape under a
    /// oneshot running task keeps the pre-existing behavior (stays open).
    #[test]
    fn continuous_task_does_not_block_reap() {
        let mut w = ws("agent: detective-e669112d");
        w.tombstones.push(tomb(Some("t-cont")));
        // Tombstone-referenced edge.
        let mut cont = task("t-cont", None, TaskStatus::Running);
        cont.is_continuous = true;
        assert!(App::workspace_is_spent(&w, &[cont.clone()]));
        // workspace_id-bound edge.
        cont.workspace_id = Some(w.id.clone());
        assert!(App::workspace_is_spent(&w, &[cont]));
        // Oneshot control: same shape, non-continuous → kept open.
        let oneshot = task("t-cont", None, TaskStatus::Running);
        assert!(!App::workspace_is_spent(&w, &[oneshot]));
    }

    /// Cloud and already-closed workspaces are never the sweep's business.
    #[test]
    fn cloud_and_closed_workspaces_never_spent() {
        let mut cloud = ws("agent: cloudy");
        cloud.is_cloud = true;
        assert!(!App::workspace_is_spent(&cloud, &[]));
        let mut closed = ws("agent: shut");
        closed.is_closed = true;
        assert!(!App::workspace_is_spent(&closed, &[]));
    }

    /// Any session row — live or ghost — keeps the workspace open;
    /// ghosts are user-owned (A-w) and a live row may be a leak the
    /// operator is watching.
    #[test]
    fn session_row_keeps_workspace_open() {
        let session = crate::session::Session::new(
            "/bin/true",
            &[],
            80,
            24,
            None,
            HashMap::new(),
            None,
        )
        .expect("test PTY");
        let ts = crate::app::model::make_simple_session_with_uid(
            "ts-ghost-0".into(),
            "ghost",
            "claude",
            session,
            None,
        );
        let mut w = ws("agent: leaked");
        w.sessions.push(ts);
        assert!(!App::workspace_is_spent(&w, &[]));
    }

    /// Sweep-level: spent workspaces flip `is_closed`, while workspaces
    /// with an attach still pending/in-flight (deferred remote reattach,
    /// attach-worker dispatch, offline-host preserved entries) are
    /// exempt — their sessions are unreachable, not gone.
    #[test]
    fn sweep_closes_spent_but_spares_attach_pending() {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        // Manifest saves no-op (sessions_restored=false) — in-memory
        // asserts only, same convention as revive_session_tests.
        app.workspaces.push(ws("agent: reap-me"));
        app.workspaces.push(ws("agent: offline-host"));
        app.workspaces.push(ws("agent: reattach-queued"));
        app.workspaces.push(ws("fresh-user-slot"));

        let offline_id = app.workspaces[1].id.clone();
        app.skipped_manifest_entries
            .insert(offline_id, Vec::new());
        let queued_id = app.workspaces[2].id.clone();
        let entry: cm_daemon::manifest::ManifestEntry =
            serde_json::from_value(serde_json::json!({
                "label": "w",
                "session_type": "claude",
                "transcript_id": null,
            }))
            .expect("minimal manifest entry");
        app.pending_remote_reattach
            .push(crate::app::remote::PendingRemoteReattach::new(
                queued_id, entry,
            ));
        // Park the cursor on the fresh slot so the focus exemption
        // (pinned separately below) doesn't shield workspaces[0].
        app.cursor = Cursor::Workspace(3);

        app.reap_spent_workspaces();

        assert!(
            app.workspaces[0].is_closed,
            "spent marker must be soft-closed by the sweep",
        );
        assert!(
            !app.workspaces[1].is_closed,
            "offline-host preserved workspace must survive the sweep",
        );
        assert!(
            !app.workspaces[2].is_closed,
            "reattach-queued workspace must survive the sweep",
        );
        assert!(
            !app.workspaces[3].is_closed,
            "fresh user slot must survive the sweep",
        );
    }

    /// Focus exemption: the workspace under the cursor is never swept —
    /// an A-O reopen parks the cursor on the reopened workspace, and the
    /// next reconcile tick must not close it out from under the operator.
    #[test]
    fn sweep_spares_workspace_under_cursor() {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        app.workspaces.push(ws("agent: focused-marker"));
        app.workspaces.push(ws("agent: background-marker"));
        app.cursor = Cursor::Workspace(0);

        app.reap_spent_workspaces();
        assert!(
            !app.workspaces[0].is_closed,
            "cursor-focused workspace must survive the sweep",
        );
        assert!(
            app.workspaces[1].is_closed,
            "non-focused spent marker still reaped",
        );
    }

    #[test]
    fn auto_close_sweep_spares_pin_focus_and_pending_attach() {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(), api_token: String::new(), gcp_project: String::new(),
            gcp_zone: String::new(), repos: HashMap::new(),
        });
        app.workspaces.clear();
        for name in ["finished-child", "pinned-child", "focused-child", "pending-child"] {
            let w = ws(name);
            app.auto_close_workspaces.insert(w.id.clone());
            app.tasks.push(task(name, Some(&w.id), TaskStatus::Running));
            app.workspaces.push(w);
        }
        app.workspaces[1].pinned = true;
        app.cursor = Cursor::Workspace(2);
        app.skipped_manifest_entries.insert(app.workspaces[3].id.clone(), vec![]);
        app.reap_spent_workspaces();
        assert!(app.workspaces[0].is_closed, "open task does not retain an empty worker wrapper");
        assert!(!app.workspaces[1].is_closed);
        assert!(!app.close_agent_marker_if_empty(1), "pin protects the exit path too");
        assert!(!app.workspaces[2].is_closed);
        assert!(!app.workspaces[3].is_closed);
        assert_eq!(app.tasks.len(), 4);
    }
}

/// A row the daemon stamped as a member's (durable) assistant and that was
/// not closed: finishing its task leaves it running (O5). Workers of a
/// continuous member and member-less rows return false.
pub(crate) fn is_open_assistant_row(ts: &TerminalSession) -> bool {
    ts.org.as_ref().is_some_and(|o| {
        o.get("acting_as").and_then(|v| v.as_str()) == Some("assistant")
            && o.get("member_id").and_then(|v| v.as_str()).is_some_and(|m| !m.is_empty())
            && !o.contains_key("assistant_closed_at")
    })
}
