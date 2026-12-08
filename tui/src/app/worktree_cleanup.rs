//! Explicit task completion + cloud-side cleanup; all RPCs run off the UI thread.
use super::*;
use cm_daemon::host_id::HostId;
use serde_json::{json, Value};
use std::sync::{mpsc, Arc};

pub(super) struct Menu {
    pub workspace_id: String,
    pub task_id: Option<String>,
    pub mark_done: bool,
    title: String,
    owner: HostId,
    pool: Option<Arc<crate::host_pool::HostPool>>,
    validation_tx: mpsc::Sender<Result<HashSet<String>, String>>,
    validation_rx: mpsc::Receiver<Result<HashSet<String>, String>>,
    validating: bool,
    validated: Option<HashSet<String>>,
    validation_error: Option<String>,
    reap: bool,
    include_unfinished: bool,
    submitted: bool,
    closed: bool,
    scroll: usize,
    scroll_page: std::cell::Cell<usize>,
    scroll_max: std::cell::Cell<usize>,
    updates: mpsc::Receiver<(HostId, Result<Value, String>)>,
    commands: HashMap<HostId, mpsc::Sender<(Vec<String>, Vec<String>)>>,
    jobs: HashMap<HostId, Value>,
    errors: HashMap<HostId, String>,
    /// When Reap was submitted; the dialog is gone by then and the job is
    /// tracked in the background (`App::cleanup_jobs`).
    submitted_at: Option<Instant>,
}

/// A submitted cleanup that no host has accepted for this long is reported
/// as failed (the host threads keep retrying until the job is dropped).
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(120);

fn rpc(pool: &crate::host_pool::HostPool, host: &HostId, params: Value) -> Result<Value, String> {
    let handle = pool.for_host(host).map_err(|e| e.to_string())?;
    let socket = handle.socket_path().ok_or("Host transport unavailable")?;
    crate::client_session::rpc_worktree_cleanup(&socket, &pool.operator_token_for(host), params)
        .map_err(|e| e.to_string())
}

impl Menu {
    pub fn new(
        pool: Arc<crate::host_pool::HostPool>,
        hosts: Vec<HostId>,
        owner: HostId,
        workspace_id: String,
        task_id: Option<String>,
        path: Option<PathBuf>,
        title: String,
        mark_done: bool,
    ) -> Self {
        let (tx, updates) = mpsc::channel();
        let (validation_tx, validation_rx) = mpsc::channel();
        let mut commands = HashMap::new();
        for host in hosts {
            let (command_tx, command_rx) = mpsc::channel();
            commands.insert(host.clone(), command_tx);
            if cfg!(test) {
                continue;
            }
            let tx = tx.clone();
            let pool = Arc::clone(&pool);
            let task = task_id.clone();
            let root = if host == owner { path.clone() } else { None };
            let workspace = if host == owner { Some(workspace_id.clone()) } else { None };
            std::thread::spawn(move || {
                let id = uuid::Uuid::new_v4().to_string();
                let mut params =
                    json!({"action":"preview", "id":id, "task_id":task, "worktree_path":root, "workspace_id":workspace.clone(), "mark_done":mark_done, "confirmation_version":2});
                loop {
                    let response = rpc(&pool, &host, params.clone());
                    // Preview and apply are idempotent. Keep retrying the same
                    // request until acknowledged, including a lost response.
                    if response.is_ok() {
                        params = json!({"action":"status", "id":id});
                    }
                    if tx.send((host.clone(), response)).is_err() {
                        break;
                    }
                    match command_rx.recv_timeout(Duration::from_secs(1)) {
                        Ok((approved, protected)) => params = json!({"action":"apply", "id":id, "workspace_id":workspace.clone(), "confirmation_version":2, "approved_unfinished_sessions":approved, "protected_session_ids":protected}),
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            });
        }
        Self {
            workspace_id,
            task_id,
            mark_done,
            title,
            owner,
            pool: Some(pool),
            validation_tx,
            validation_rx,
            validating: false,
            validated: None,
            validation_error: None,
            reap: false,
            include_unfinished: false,
            submitted: false,
            closed: false,
            scroll: 0,
            scroll_page: std::cell::Cell::new(1),
            scroll_max: std::cell::Cell::new(0),
            updates,
            commands,
            jobs: HashMap::new(),
            errors: HashMap::new(),
            submitted_at: None,
        }
    }

    pub fn poll(&mut self) -> bool {
        let updates: Vec<_> = self.updates.try_iter().collect();
        let mut changed = !updates.is_empty();
        for (host, result) in updates {
            match result {
                Ok(job) => {
                    self.errors.remove(&host);
                    self.jobs.insert(host, job);
                }
                Err(error) => {
                    self.errors.insert(host, error);
                }
            }
        }
        if let Ok(result) = self.validation_rx.try_recv() {
            self.validating = false;
            match result {
                Ok(ids) => self.validated = Some(ids),
                Err(error) => {
                    self.validation_error = Some(error);
                    self.validated = Some(HashSet::new());
                }
            }
            changed = true;
        }
        changed
    }

    pub(super) fn validation_complete(&self) -> bool {
        self.validated.is_some()
    }

    fn ready(&self) -> bool {
        self.errors.is_empty()
            && !self.commands.is_empty()
            && self.commands.len() == self.jobs.len()
            && self.jobs.values().all(|job| job["phase"] == "preview" && job["confirmation_protocol"] == 2 && job["unfinished_sessions"].is_array() && job["closing_sessions"].is_array())
    }

    fn approved_sessions(&self, host: &HostId) -> Vec<String> {
        if !self.include_unfinished { return Vec::new(); }
        self.jobs.get(host).and_then(|j| j["unfinished_sessions"].as_array())
            .into_iter().flatten().filter_map(|s| s["session_uid"].as_str().map(str::to_owned)).collect()
    }

    fn protected_local_sessions(&self) -> Vec<String> {
        let Some(job) = self.jobs.get(&self.owner) else { return Vec::new(); };
        let Some(validated) = &self.validated else { return Vec::new(); };
        job["closing_sessions"].as_array().into_iter().flatten()
            .chain(job["unfinished_sessions"].as_array().into_iter().flatten())
            .filter(|row| row["workspace_id"].as_str() == Some(self.workspace_id.as_str()))
            .filter_map(|row| row["session_uid"].as_str())
            .filter(|uid| !validated.contains(*uid))
            .map(str::to_owned).collect()
    }

    /// IDs actually named by this host's confirmation for the local workspace.
    fn confirmed_local_sessions(&self, host: &HostId, sessions: &[TerminalSession]) -> HashSet<SessionKey> {
        let Some(job) = self.jobs.get(host) else { return HashSet::new(); };
        let Some(validated) = &self.validated else { return HashSet::new(); };
        let roots = self.completion_task_ids();
        let closing = job["closing_sessions"].as_array().into_iter().flatten();
        let unfinished = job["unfinished_sessions"].as_array().into_iter().flatten()
            .filter(|_| self.include_unfinished);
        closing.chain(unfinished).filter(|row| row["workspace_id"].as_str() == Some(self.workspace_id.as_str()))
            .filter(|row| !self.mark_done || row["task_id"].as_str().is_some_and(|id| roots.iter().any(|r| r == id)))
            .filter(|row| row["kind"] != "shell" && row["type"] != "bash" && row["type"] != "shell")
            .filter(|row| row["session_uid"].as_str().is_some_and(|uid| validated.contains(uid)))
            .filter(|row| sessions.iter().any(|ts| {
                &ts.host_id == host
                    && row["session_uid"].as_str() == Some(ts.session.daemon_session_uid.as_deref().unwrap_or(&ts.uid))
                    && row["task_id"].as_str() == ts.task_id.as_deref()
            }))
            .filter_map(|row| row["session_uid"].as_str().map(|uid| session_key(host, uid))).collect()
    }

    fn completion_task_ids(&self) -> Vec<String> {
        if let Some(id) = &self.task_id {
            return vec![id.clone()];
        }
        let mut ids: Vec<String> = self
            .jobs
            .values()
            .filter_map(|job| job["root_task_ids"].as_array())
            .flatten()
            .filter_map(|id| id.as_str().map(str::to_owned))
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    fn validate_before_submit(&mut self) -> Result<(), String> {
        let id = self.jobs.get(&self.owner).and_then(|j| j["id"].as_str())
            .ok_or("Host preview has no receipt; reopen the dialog")?.to_owned();
        let pool = self.pool.clone().ok_or("Cleanup host unavailable")?;
        let host = self.owner.clone();
        let workspace = self.workspace_id.clone();
        let approved = self.approved_sessions(&host);
        let tx = self.validation_tx.clone();
        self.validating = true;
        let started = std::thread::Builder::new().name("cm-cleanup-validate".into()).spawn(move || {
            let response = rpc(&pool, &host, json!({"action":"validate", "id":id, "workspace_id":workspace,
                "confirmation_version":2, "approved_unfinished_sessions":approved}))
                .and_then(|value| {
                    let rows = value["allowed_session_ids"].as_array().ok_or("Invalid validation response")?;
                    rows.iter().map(|v| v.as_str().map(str::to_owned).ok_or("Invalid session ID".to_string())).collect()
                });
            let _ = tx.send(response);
        });
        if let Err(error) = started {
            self.validating = false;
            return Err(format!("Could not check task state: {error}"));
        }
        Ok(())
    }

    pub fn key(&mut self, key: crossterm::event::KeyEvent) -> InputOutcome {
        if key.modifiers == KeyModifiers::ALT && matches!(key.code, KeyCode::Char('u' | 'd')) {
            let step = (self.scroll_page.get() / 2).max(1);
            self.scroll = if key.code == KeyCode::Char('u') { self.scroll.saturating_sub(step) } else { self.scroll.saturating_add(step).min(self.scroll_max.get()) };
            return InputOutcome::Consumed;
        }
        match key.code {
            KeyCode::Esc => return InputOutcome::Cancel,
            KeyCode::Tab | KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if !self.submitted && !self.validating =>
            {
                self.reap = !self.reap
            }
            KeyCode::Char('j') | KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::Char('i') if !self.submitted && !self.validating && self.ready() => self.include_unfinished = !self.include_unfinished,
            KeyCode::Enter if !self.submitted && !self.validating => {
                if self.jobs.values().any(|job| job["phase"] == "preview" && job["confirmation_protocol"] != 2) {
                    return InputOutcome::Status("Upgrade the host cleanup helper and reopen this dialog.".into());
                }
                if !self.ready() {
                    return InputOutcome::Status(
                        "Wait for the host to resolve task ownership and the cleanup preview."
                            .into(),
                    );
                }
                if self.mark_done && self.task_id.is_none() && self.completion_task_ids().len() > 1
                {
                    return InputOutcome::Status("Several tasks own this workspace — A-D on one of their sessions to mark one done.".into());
                }
                return match self.validate_before_submit() {
                    Ok(()) => InputOutcome::Status("Checking current task and session state…".into()),
                    Err(error) => InputOutcome::Status(error),
                };
            }
            _ => {}
        }
        InputOutcome::Consumed
    }

    pub fn start(&mut self) -> bool {
        if !self.reap {
            return false;
        }
        self.submitted = true;
        self.submitted_at = Some(Instant::now());
        for (host, tx) in &self.commands {
            let protected = if host == &self.owner { self.protected_local_sessions() } else { Vec::new() };
            if tx.send((self.approved_sessions(host), protected)).is_err() {
                self.errors.insert(
                    host.clone(),
                    "Cleanup connection closed; request not sent.".into(),
                );
            }
        }
        true
    }

    /// Every host's job finished (or failed), or nothing was ever accepted.
    fn finished(&self) -> Option<Outcome> {
        let accepted = |job: &Value| {
            job["apply_requested"] == true
                || matches!(job["phase"].as_str(), Some("queued" | "running" | "complete" | "error"))
        };
        let all_done = !self.commands.is_empty()
            && self.commands.keys().all(|h| {
                self.jobs.get(h).is_some_and(|j| matches!(j["phase"].as_str(), Some("complete" | "error")))
            });
        let stalled = self.submitted_at.is_some_and(|t| t.elapsed() >= ACCEPT_TIMEOUT)
            && self.commands.keys().any(|h| !self.jobs.get(h).is_some_and(accepted));
        if !all_done && !stalled {
            return None;
        }
        let mut out = Outcome::default();
        for (host, job) in &self.jobs {
            if job["phase"] == "error" {
                out.failed.push(format!("{}: {}", host.as_str(), job["message"].as_str().unwrap_or("failed")));
            }
            for row in job["results"].as_array().into_iter().flatten() {
                if row["removed"] == true {
                    out.reaped += 1;
                } else if row["already_absent"] != true {
                    out.retained.push(format!(
                        "{} ({})",
                        row["path"].as_str().unwrap_or("?"),
                        row["message"].as_str().unwrap_or("retained")
                    ));
                }
            }
        }
        if stalled {
            for host in self.commands.keys().filter(|h| !self.jobs.get(*h).is_some_and(accepted)) {
                let why = self.errors.get(host).map(String::as_str).unwrap_or("no answer");
                out.failed.push(format!("{}: cleanup not accepted ({why})", host.as_str()));
            }
        }
        Some(out)
    }

    /// Short progress for the status bar, e.g. `cleanup: reaping 2/5`.
    fn progress(&self) -> String {
        let mut phases: Vec<String> = Vec::new();
        for host in self.commands.keys() {
            let text = match (self.jobs.get(host), self.errors.get(host)) {
                (_, Some(_)) => "retrying host".to_string(),
                (None, None) => "finding worktrees".to_string(),
                (Some(job), None) => match job["phase"].as_str() {
                    Some("scanning") => "scanning".into(),
                    Some("preview" | "queued") => "queued".into(),
                    Some("running") => {
                        let total = job["candidates"].as_array().map_or(0, Vec::len);
                        let done = job["results"].as_array().map_or(0, Vec::len);
                        format!("reaping {done}/{total}")
                    }
                    Some(other) => other.to_string(),
                    None => "working".into(),
                },
            };
            if !phases.contains(&text) {
                phases.push(text);
            }
        }
        format!("cleanup: {}", phases.join(", "))
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        let width = area.width.saturating_sub(4).min(120);
        let height = area.height.saturating_sub(4).min(32);
        let popup = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .title(if self.submitted {
                " Worktree cleanup "
            } else if self.mark_done {
                " Finish task · worktrees "
            } else {
                " Close workspace · worktrees "
            })
            .borders(Borders::ALL);
        let inner = block.inner(popup);
        frame.render_widget(block, popup);
        let mut lines = vec![Line::from(self.title.clone()), Line::from("")];
        if !self.submitted {
            lines.push(Line::styled(
                format!(
                    "{} Keep worktrees     {} Reap {} + descendants",
                    if self.reap { "○" } else { "●" },
                    if self.reap { "●" } else { "○" },
                    if self.mark_done { "task" } else { "workspace" }
                ),
                Style::default().fg(theme::TEXT),
            ));
            lines.push(Line::from(if self.reap {
                "Tab/←/→ choose · Enter reap (runs in the background) · j/k scroll · Esc cancel"
            } else {
                "Tab/←/→ choose · Enter close · j/k scroll · Esc cancel"
            }));
        } else {
            lines.push(Line::from(if self.closed {
                "Cleanup continues on the host if you disconnect. Esc closes this report."
            } else {
                "Waiting for hosts to accept cleanup before closing. Esc leaves the task open."
            }));
        }
        if !self.submitted {
            lines.push(Line::from(format!("[{}] Include listed unfinished-task sessions (i)", if self.include_unfinished { "x" } else { " " })));
            lines.push(Line::from(if self.mark_done {
                "Marks the selected task done, then closes its sessions."
            } else {
                "Closes workspace sessions. Task status stays unchanged; Alt+D finishes a task."
            }));
        }
        lines.push(Line::from(
            "Branches, saved changes and useful artifacts are preserved. Active/shared work stays.",
        ));
        lines.push(Line::from(""));
        let mut detail = Vec::new();
        let mut hosts: Vec<_> = self.commands.keys().collect();
        hosts.sort_by_key(|h| h.as_str());
        for host in hosts {
            if let Some(error) = self.errors.get(host) {
                detail.push(format!("{}: {}", host.as_str(), error));
                continue;
            }
            let Some(job) = self.jobs.get(host) else {
                detail.push(format!("{}: finding worktrees…", host.as_str()));
                continue;
            };
            detail.push(format!(
                "{}: {}",
                host.as_str(),
                job["message"].as_str().unwrap_or("Working…")
            ));
            if let Some(rows) = job["unfinished_sessions"].as_array() {
                for row in rows {
                    let will_close = self.include_unfinished && (self.reap || (!self.mark_done
                        && row["workspace_id"].as_str() == Some(self.workspace_id.as_str())));
                    detail.push(format!("  Unfinished task session: {} ({}, task {}) — {}",
                        row["label"].as_str().unwrap_or("?"), row["session_uid"].as_str().unwrap_or("?"),
                        row["task_id"].as_str().unwrap_or("?"),
                        if will_close { "will close" } else { "kept" }));
                }
            }
            if let Some(rows) = job["closing_sessions"].as_array() {
                for row in rows {
                    let in_workspace = row["workspace_id"].as_str() == Some(self.workspace_id.as_str());
                    let selected_task = row["task_id"].as_str().is_some_and(|id| self.completion_task_ids().iter().any(|tid| tid == id));
                    if !self.reap && !(in_workspace && (!self.mark_done || selected_task)) { continue; }
                    detail.push(format!("  Task session: {} ({}, task {}) — will close",
                        row["label"].as_str().unwrap_or("?"), row["session_uid"].as_str().unwrap_or("?"),
                        row["task_id"].as_str().unwrap_or("taskless")));
                }
            }
            let results = job.get("results").and_then(Value::as_array);
            if let Some(rows) = results {
                for row in rows {
                    detail.push(format!(
                        "  {} — {}",
                        row["path"].as_str().unwrap_or("?"),
                        row["message"].as_str().unwrap_or("")
                    ));
                }
            } else if let Some(rows) = job["candidates"].as_array() {
                for row in rows {
                    detail.push(format!(
                        "  {} — {}",
                        row["path"].as_str().unwrap_or("?"),
                        reason_text(
                            row["reason"].as_str().unwrap_or("recheck after close"),
                            self.mark_done
                        )
                    ));
                }
            }
            if let Some(warnings) = job["warnings"].as_array() {
                for warning in warnings {
                    detail.push(format!(
                        "  Kept / untracked: {}",
                        warning.as_str().unwrap_or("")
                    ));
                }
            }
            if let Some(id) = job["id"].as_str() {
                detail.push(format!("  Receipt: ~/.cm/worktree-cleanup/{id}.json"));
            }
        }
        // Wrap before calculating scroll bounds: long remote paths must not
        // hide their retention reason or make the final rows unreachable.
        let detail = wrap_details(detail, usize::from(inner.width));
        let available = usize::from(inner.height).saturating_sub(lines.len());
        self.scroll_page.set(available);
        self.scroll_max.set(detail.len().saturating_sub(available));
        let start = self.scroll.min(self.scroll_max.get());
        lines.extend(
            detail
                .into_iter()
                .skip(start)
                .take(available)
                .map(Line::from),
        );
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

#[derive(Default, Debug)]
struct Outcome {
    reaped: usize,
    retained: Vec<String>,
    failed: Vec<String>,
}

fn reason_text(reason: &str, mark_done: bool) -> &str {
    match reason {
        "shared_with_another_task" => "Shared with a task outside this cleanup scope",
        "task_not_terminal" if mark_done => "Task is still open; rechecked after marking done",
        "task_not_terminal" => "Task is still open; use Alt+D to finish it before reaping",
        "live_session" => "Session is active; rechecked after closing",
        "live_process_reference" => "A process is still using this checkout",
        other => other,
    }
}

fn wrap_details(lines: Vec<String>, width: usize) -> Vec<String> {
    let mut wrapped = Vec::new();
    for line in lines {
        let mut current = String::new();
        let mut used = 0;
        for ch in line.chars() {
            let columns = Span::raw(ch.to_string()).width();
            if used + columns > width.max(1) && !current.is_empty() {
                wrapped.push(std::mem::take(&mut current));
                used = 0;
            }
            current.push(ch);
            used += columns;
        }
        wrapped.push(current);
    }
    wrapped
}

impl App {
    pub(super) fn open_worktree_completion(&mut self, mark_done: bool) {
        let Some(wi) = self.active_workspace_index() else {
            return;
        };
        let workspace = &self.workspaces[wi];
        // A session's task, or the workspace row's task (the task header
        // it replaced, 2026-11-05).
        let task_id = self.cursor_scope_task_id().or_else(|| {
            let ids: Vec<_> = self
                .tasks
                .iter()
                .filter(|t| t.workspace_id.as_deref() == Some(&workspace.id))
                .filter_map(|t| t.task_id.clone())
                .collect();
            (ids.len() == 1).then(|| ids[0].clone())
        });
        if mark_done
            && task_id.is_none()
            && self
                .tasks
                .iter()
                .filter(|t| t.workspace_id.as_deref() == Some(&workspace.id) && t.task_id.is_some())
                .count()
                > 1
        {
            self.set_status_msg("Several tasks share this workspace — A-D on one of their sessions");
            return;
        }
        // A workspace shared by several tasks cannot acquire one task's scope
        // merely because that task happened to be the focused session.
        let task_id = if mark_done { task_id } else { None };
        let owner = workspace.host_id.clone();
        let hosts = if task_id.is_some() {
            self.hosts
                .hosts
                .iter()
                .filter(|h| h.id == owner || h.id != HostId::local())
                .map(|h| h.id.clone())
                .collect()
        } else {
            vec![owner.clone()]
        };
        self.input_mode = InputMode::WorktreeCleanup(Menu::new(
            Arc::clone(&self.host_pool),
            hosts,
            owner,
            workspace.id.clone(),
            task_id,
            workspace.worktree_path.clone(),
            workspace.name.clone(),
            mark_done,
        ));
    }

    pub(super) fn complete_with_cleanup(&mut self, mut menu: Menu) {
        if !menu.ready() || menu.validated.is_none() {
            self.set_status_msg("Cleanup preview is not ready; reopen the confirmation.");
            return;
        }
        let Some(wi) = self
            .workspaces
            .iter()
            .position(|w| w.id == menu.workspace_id)
        else {
            self.set_status_msg("Task workspace changed; reopen the completion dialog.");
            return;
        };
        if menu.mark_done && menu.task_id.is_none() {
            let ids = menu.completion_task_ids();
            if ids.len() > 1 {
                self.set_status_msg(
                    "Several tasks own this workspace — A-D on one of their sessions to mark one done.",
                );
                return;
            }
            menu.task_id = ids.into_iter().next();
        }
        self.cursor = Cursor::Workspace(wi);
        let confirmed = menu.confirmed_local_sessions(&self.workspaces[wi].host_id, &self.workspaces[wi].sessions);
        let reaping = !menu.submitted && menu.start();
        if menu.mark_done {
            self.mark_done_in_workspace_confirmed(menu.task_id.clone(), &confirmed);
        } else {
            self.close_cleanup_workspace(&confirmed);
        }
        if reaping {
            menu.closed = true;
            if let Some(error) = &menu.validation_error {
                self.set_status_msg(&format!("Task verification failed; local sessions kept: {error}"));
            } else {
                self.set_status_msg("Cleanup continues in the background; you are told only if something is kept or fails.");
            }
            self.cleanup_jobs.push(menu);
        } else if let Some(error) = menu.validation_error {
            self.set_status_msg(&format!("Task verification failed; sessions kept: {error}"));
        }
    }

    /// Track background cleanups: progress for the status bar, a notification
    /// only when something was retained or failed.
    pub(super) fn cleanup_tick(&mut self) {
        let mut finished = Vec::new();
        for (i, job) in self.cleanup_jobs.iter_mut().enumerate() {
            self.needs_redraw |= job.poll();
            if let Some(outcome) = job.finished() {
                finished.push((i, outcome, job.title.clone()));
            }
        }
        for (i, outcome, title) in finished.into_iter().rev() {
            self.cleanup_jobs.remove(i);
            self.needs_redraw = true;
            if outcome.retained.is_empty() && outcome.failed.is_empty() {
                self.set_status_msg(&format!("Cleanup of {title} finished: reaped {}.", outcome.reaped));
                continue;
            }
            let mut parts = Vec::new();
            if !outcome.failed.is_empty() {
                parts.push(format!("failed: {}", outcome.failed.join("; ")));
            }
            if !outcome.retained.is_empty() {
                parts.push(format!("kept {}: {}", outcome.retained.len(), outcome.retained.join("; ")));
            }
            let message = format!("reaped {}, {}", outcome.reaped, parts.join(" · "));
            self.set_status_msg(&format!("Cleanup of {title}: {message} (receipts in ~/.cm/worktree-cleanup/)"));
            if !cfg!(test) {
                crate::app::notify_user_alert(&format!("Cleanup of {title}"), &message);
            }
        }
    }

    /// `cleanup: reaping 2/5` while background cleanups run.
    pub(super) fn cleanup_progress(&self) -> Option<String> {
        match self.cleanup_jobs.as_slice() {
            [] => None,
            [one] => Some(one.progress()),
            many => Some(format!("cleanup: {} jobs running", many.len())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (
        Menu,
        mpsc::Sender<(HostId, Result<Value, String>)>,
        Vec<mpsc::Receiver<(Vec<String>, Vec<String>)>>,
    ) {
        let (tx, updates) = mpsc::channel();
        let (validation_tx, validation_rx) = mpsc::channel();
        let mut commands = HashMap::new();
        let mut receivers = vec![];
        for host in ["sessions", "manager"] {
            let (send, recv) = mpsc::channel();
            commands.insert(HostId::new(host), send);
            receivers.push(recv);
        }
        (
            Menu {
                workspace_id: "captured-workspace".into(),
                task_id: Some("captured-task".into()),
                mark_done: true,
                title: "Test task".into(),
                owner: HostId::new("sessions"),
                pool: None,
                validation_tx,
                validation_rx,
                validating: false,
                validated: None,
                validation_error: None,
                reap: false,
                include_unfinished: false,
                submitted: false,
                closed: false,
                scroll: 0,
                scroll_page: std::cell::Cell::new(1),
                scroll_max: std::cell::Cell::new(0),
                updates,
                commands,
                jobs: HashMap::new(),
                errors: HashMap::new(),
                submitted_at: None,
            },
            tx,
            receivers,
        )
    }

    fn key(code: KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn review107_app(rows: Vec<(&str, &str, Option<&str>)>) -> App {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(), api_token: String::new(), gcp_project: String::new(),
            gcp_zone: String::new(), repos: HashMap::new(),
        });
        let sessions = rows.into_iter().map(|(uid, kind, task)| {
            let mut row = super::super::lifecycle::revive_session_tests::dummy_ts(uid, false, HostId::new("sessions"));
            row.session_type = kind.into();
            row.task_id = task.map(str::to_owned);
            row
        }).collect();
        app.workspaces = vec![Workspace {
            org: None, color: None, pinned: false, id: "captured-workspace".into(),
            name: "test".into(), is_closed: false, is_cloud: false, repo_url: None,
            worktree_path: None, main_repo_path: None, worker_vm: None, worker_zone: None,
            host_id: HostId::new("sessions"), sessions, tombstones: vec![],
        }];
        app.cursor = Cursor::Workspace(0);
        app
    }

    #[test]
    fn review107_local_finish_closes_only_previewed_sessions_and_never_shells() {
        for reap in [false, true] {
            let (mut menu, tx, _rx) = fixture();
            menu.reap = reap;
            menu.commands.retain(|host, _| host.as_str() == "sessions");
            tx.send((HostId::new("sessions"), Ok(json!({"phase":"preview", "confirmation_protocol":2, "unfinished_sessions":[],
                "closing_sessions":[{"session_uid":"seen", "task_id":"captured-task", "workspace_id":"captured-workspace"},
                                    {"session_uid":"shell", "task_id":"captured-task", "workspace_id":"captured-workspace", "kind":"shell"}]})))).unwrap();
            menu.poll();
            menu.validated = Some(["seen".to_string(), "shell".to_string()].into_iter().collect());
            let mut app = review107_app(vec![("seen", "codex", Some("captured-task")),
                ("late", "codex", Some("captured-task")), ("shell", "bash", Some("captured-task"))]);
            app.complete_with_cleanup(menu);
            let left: Vec<_> = app.workspaces[0].sessions.iter().map(|s| s.uid.as_str()).collect();
            assert_eq!(left, ["late", "shell"], "reap={reap}");
        }
    }

    #[test]
    fn cleanup_preview_does_not_close_equal_uid_on_another_host() {
        let (mut menu, tx, _rx) = fixture();
        menu.mark_done = false;
        menu.task_id = None;
        menu.commands.retain(|host, _| host.as_str() == "sessions");
        tx.send((HostId::new("sessions"), Ok(json!({"phase":"preview", "confirmation_protocol":2,
            "unfinished_sessions":[], "closing_sessions":[{"session_uid":"same", "task_id":null, "workspace_id":"captured-workspace"}]})))).unwrap();
        menu.poll();
        menu.validated = Some(["same".to_string()].into_iter().collect());
        let mut app = review107_app(vec![("same", "codex", None), ("same", "codex", None)]);
        app.workspaces[0].sessions[1].host_id = HostId::new("other");
        app.complete_with_cleanup(menu);
        assert_eq!(app.workspaces[0].sessions.len(), 1);
        assert_eq!(app.workspaces[0].sessions[0].host_id.as_str(), "other");
    }

    #[test]
    fn review107_workspace_keep_does_not_close_unseen_taskless_or_shell_sessions() {
        let (mut menu, tx, _rx) = fixture();
        menu.mark_done = false;
        menu.task_id = None;
        menu.commands.retain(|host, _| host.as_str() == "sessions");
        tx.send((HostId::new("sessions"), Ok(json!({"phase":"preview", "confirmation_protocol":2, "unfinished_sessions":[], "closing_sessions":[]})))).unwrap();
        menu.poll();
        menu.validated = Some(HashSet::new());
        let mut app = review107_app(vec![("unseen", "codex", None), ("shell", "bash", None)]);
        app.complete_with_cleanup(menu);
        let left: Vec<_> = app.workspaces[0].sessions.iter().map(|s| s.uid.as_str()).collect();
        assert_eq!(left, ["unseen", "shell"]);
    }

    #[test]
    fn round3_workspace_keep_closes_previewed_terminal_and_taskless_but_not_reopened_or_late() {
        let (mut menu, tx, _rx) = fixture();
        menu.mark_done = false;
        menu.task_id = None;
        menu.commands.retain(|host, _| host.as_str() == "sessions");
        tx.send((HostId::new("sessions"), Ok(json!({"phase":"preview", "confirmation_protocol":2, "unfinished_sessions":[],
            "closing_sessions":[
                {"session_uid":"done", "task_id":"completed", "workspace_id":"captured-workspace"},
                {"session_uid":"taskless", "task_id":null, "workspace_id":"captured-workspace"},
                {"session_uid":"reopened", "task_id":"reopened-task", "workspace_id":"captured-workspace"}
            ]})))).unwrap();
        menu.poll();
        menu.validated = Some(["done".to_string(), "taskless".to_string()].into_iter().collect());
        let mut app = review107_app(vec![("done", "codex", Some("completed")),
            ("taskless", "codex", None), ("reopened", "codex", Some("reopened-task")),
            ("late", "codex", None), ("shell", "bash", None)]);
        // The Done entry has been reconciled away. A reopened task is present.
        app.tasks.push(TaskEntry {
            task_id: Some("reopened-task".into()), name: "reopened".into(), api_status: TaskStatus::Running,
            repo_url: None, prompt: None, wip_branch: None, session_id: None, blocked_at: None,
            is_cloud: false, is_continuous: false, workspace_id: Some("captured-workspace".into()),
            project: None, parent_task_id: None, worktree_mode: WorktreeMode::Inherit, metadata: None,
        });
        app.complete_with_cleanup(menu);
        let left: Vec<_> = app.workspaces[0].sessions.iter().map(|s| s.uid.as_str()).collect();
        assert_eq!(left, ["reopened", "late", "shell"]);
    }

    #[test]
    fn round4_keep_does_not_close_without_authoritative_task_recheck() {
        let (mut menu, tx, _rx) = fixture();
        menu.mark_done = false;
        menu.task_id = None;
        menu.commands.retain(|host, _| host.as_str() == "sessions");
        tx.send((HostId::new("sessions"), Ok(json!({"phase":"preview", "confirmation_protocol":2,
            "unfinished_sessions":[], "closing_sessions":[{"session_uid":"reopened", "task_id":"reopened-task",
                "workspace_id":"captured-workspace"}]})))).unwrap();
        menu.poll();
        // The task has reopened remotely, but reconciliation has not populated
        // the local task cache. Without a fresh host response it must stay.
        let mut app = review107_app(vec![("reopened", "codex", Some("reopened-task"))]);
        app.complete_with_cleanup(menu);
        assert_eq!(app.workspaces[0].sessions.len(), 1);
    }

    #[test]
    fn round4_unverifiable_validation_keeps_session_and_protects_reap() {
        let (mut menu, tx, _rx) = fixture();
        menu.mark_done = false;
        menu.task_id = None;
        menu.commands.retain(|host, _| host.as_str() == "sessions");
        tx.send((HostId::new("sessions"), Ok(json!({"phase":"preview", "confirmation_protocol":2,
            "unfinished_sessions":[], "closing_sessions":[{"session_uid":"reopened", "task_id":"task",
                "workspace_id":"captured-workspace"}]})))).unwrap();
        menu.poll();
        menu.validating = true;
        menu.validation_tx.send(Err("planning API unavailable".into())).unwrap();
        menu.poll();
        assert!(menu.validation_complete());
        assert_eq!(menu.protected_local_sessions(), vec!["reopened"]);
        let mut app = review107_app(vec![("reopened", "codex", Some("task"))]);
        app.complete_with_cleanup(menu);
        assert_eq!(app.workspaces[0].sessions.len(), 1);
    }

    #[test]
    fn round4_completed_host_recheck_submits_without_waiting_for_another_key() {
        let (mut menu, tx, _rx) = fixture();
        menu.mark_done = false;
        menu.task_id = None;
        menu.commands.retain(|host, _| host.as_str() == "sessions");
        tx.send((HostId::new("sessions"), Ok(json!({"phase":"preview", "confirmation_protocol":2,
            "unfinished_sessions":[], "closing_sessions":[{"session_uid":"done", "task_id":"task",
                "workspace_id":"captured-workspace"}]})))).unwrap();
        menu.poll();
        menu.validating = true;
        menu.validation_tx.send(Ok(["done".to_string()].into_iter().collect())).unwrap();
        let mut app = review107_app(vec![("done", "codex", Some("task"))]);
        app.input_mode = InputMode::WorktreeCleanup(menu);
        app.maybe_adopt_daemon_sessions();
        assert!(matches!(app.input_mode, InputMode::Normal));
        assert!(app.workspaces[0].sessions.is_empty());
    }

    #[test]
    fn worktree_cleanup_keep_default_waits_for_names_and_does_not_queue() {
        let (mut menu, tx, receivers) = fixture();
        assert!(matches!(menu.key(key(KeyCode::Enter)), InputOutcome::Status(_)));
        for host in ["sessions", "manager"] {
            tx.send((HostId::new(host), Ok(json!({"phase":"preview", "confirmation_protocol":2, "unfinished_sessions":[], "closing_sessions":[]})))).unwrap();
        }
        menu.poll();
        assert!(matches!(menu.key(key(KeyCode::Enter)), InputOutcome::Status(_)));
        assert!(!menu.start());
        assert!(receivers.iter().all(|rx| rx.try_recv().is_err()));
        assert!(menu.submitted_at.is_none(), "keep queues nothing");
    }

    #[test]
    fn reap_waits_for_named_sessions_and_requires_opt_in() {
        let (mut menu, tx, receivers) = fixture();
        menu.key(key(KeyCode::Tab));
        assert!(matches!(menu.key(key(KeyCode::Enter)), InputOutcome::Status(_)));
        for host in ["sessions", "manager"] {
            tx.send((HostId::new(host), Ok(json!({"phase":"preview", "confirmation_protocol":2, "unfinished_sessions":
                [{"session_uid":format!("{host}-uid"), "label":"Worker One", "task_id":"child"}],
                "closing_sessions":[{"session_uid":"done-uid", "label":"Finished Worker", "task_id":"done"}]})))).unwrap();
        }
        menu.poll();
        let backend = ratatui::backend::TestBackend::new(120, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal.draw(|frame| menu.draw(frame, frame.area())).unwrap();
        let text: String = terminal.backend().buffer().content.iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Worker One") && text.contains("kept") && text.contains("Finished Worker"), "{text}");
        assert!(matches!(menu.key(key(KeyCode::Enter)), InputOutcome::Status(_)));
        assert!(menu.start());
        assert!(receivers.iter().all(|rx| rx.try_recv().unwrap().0.is_empty()), "default approves none");
        assert!(menu.finished().is_none());
        let (mut menu, tx, receivers) = fixture();
        for host in ["sessions", "manager"] {
            tx.send((HostId::new(host), Ok(json!({"phase":"preview", "confirmation_protocol":2, "unfinished_sessions":[{"session_uid":format!("{host}-uid") }], "closing_sessions":[]})))).unwrap();
        }
        menu.poll();
        menu.key(key(KeyCode::Tab));
        menu.key(key(KeyCode::Char('i')));
        assert!(menu.start());
        assert!(receivers.iter().all(|rx| rx.try_recv().unwrap().0.len() == 1));
    }

    #[test]
    fn background_cleanup_reports_progress_then_only_retained_or_failed() {
        let (mut menu, tx, _rx) = fixture();
        menu.reap = true;
        menu.start();
        tx.send((HostId::new("sessions"), Ok(json!({"phase":"scanning","apply_requested":true})))).unwrap();
        tx.send((HostId::new("manager"), Ok(json!({"phase":"running",
            "candidates":[{"path":"/a"},{"path":"/b"}], "results":[{"path":"/a","removed":true}]})))).unwrap();
        menu.poll();
        assert!(menu.finished().is_none());
        let progress = menu.progress();
        assert!(progress.contains("scanning") && progress.contains("reaping 1/2"), "{progress}");
        tx.send((HostId::new("sessions"), Ok(json!({"phase":"complete","results":[]})))).unwrap();
        tx.send((HostId::new("manager"), Ok(json!({"phase":"complete","results":[
            {"path":"/a","removed":true},
            {"path":"/b","removed":false,"message":"retained: live_session"},
            {"path":"/c","removed":false,"already_absent":true}]})))).unwrap();
        menu.poll();
        let outcome = menu.finished().expect("finished");
        assert_eq!(outcome.reaped, 1);
        assert_eq!(outcome.retained, vec!["/b (retained: live_session)".to_string()]);
        assert!(outcome.failed.is_empty());
    }

    #[test]
    fn an_unaccepted_cleanup_is_reported_as_failed_after_the_timeout() {
        let (mut menu, tx, _rx) = fixture();
        menu.reap = true;
        menu.start();
        tx.send((HostId::new("sessions"), Ok(json!({"phase":"complete","results":[]})))).unwrap();
        tx.send((HostId::new("manager"), Err("offline".into()))).unwrap();
        menu.poll();
        assert!(menu.finished().is_none(), "still within the timeout");
        menu.submitted_at = Some(Instant::now() - ACCEPT_TIMEOUT);
        let outcome = menu.finished().expect("gives up");
        assert_eq!(outcome.failed, vec!["manager: cleanup not accepted (offline)".to_string()]);
        assert!(menu.progress().contains("retrying host"), "{}", menu.progress());
    }

    #[test]
    fn worktree_cleanup_wraps_entire_paths_and_reasons_without_losing_characters() {
        let detail = format!(
            "/home/lucas/.cm/worktrees/{} — shared with another task",
            "long-task/".repeat(20)
        );
        let wrapped = wrap_details(vec![detail.clone()], 48);
        assert!(wrapped.len() > 4);
        assert_eq!(wrapped.concat(), detail);
        assert!(wrapped
            .iter()
            .all(|line| Span::raw(line.as_str()).width() <= 48));
    }

    #[test]
    fn worktree_cleanup_resolves_finished_session_task_without_viewer_binding() {
        let (mut menu, tx, _receivers) = fixture();
        menu.task_id = None;
        menu.commands.retain(|host, _| host.as_str() == "manager");
        assert!(matches!(
            menu.key(key(KeyCode::Enter)),
            InputOutcome::Status(_)
        ));
        tx.send((
            HostId::new("manager"),
            Ok(json!({"phase":"preview", "confirmation_protocol":2, "root_task_ids":["host-task"], "unfinished_sessions":[], "closing_sessions":[]})),
        ))
        .unwrap();
        menu.poll();
        assert_eq!(menu.completion_task_ids(), vec!["host-task"]);
        assert!(matches!(menu.key(key(KeyCode::Enter)), InputOutcome::Status(_)));
        menu.validated = Some(HashSet::new());

        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        app.workspaces = vec![Workspace {
            org: None,
            color: None,
            pinned: false,
            id: "captured-workspace".into(),
            name: "exited worker".into(),
            is_closed: false,
            is_cloud: false,
            repo_url: None,
            worktree_path: None,
            main_repo_path: None,
            worker_vm: None,
            worker_zone: None,
            host_id: HostId::local(),
            sessions: vec![],
            tombstones: vec![],
        }];
        // An unbound planning entry models an adopted worker whose workspace
        // binding no longer exists in the viewer.
        app.tasks.push(TaskEntry {
            task_id: Some("host-task".into()),
            name: "host task".into(),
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
        });
        app.complete_with_cleanup(menu);
        assert_eq!(app.tasks.last().unwrap().api_status, TaskStatus::Done);
    }

    #[test]
    fn worktree_cleanup_does_not_guess_between_multiple_host_task_owners() {
        let (mut menu, tx, _receivers) = fixture();
        menu.task_id = None;
        menu.commands.retain(|host, _| host.as_str() == "manager");
        tx.send((
            HostId::new("manager"),
            Ok(json!({"phase":"preview", "confirmation_protocol":2, "root_task_ids":["one","two"], "unfinished_sessions":[], "closing_sessions":[]})),
        ))
        .unwrap();
        menu.poll();
        assert!(matches!(
            menu.key(key(KeyCode::Enter)),
            InputOutcome::Status(_)
        ));
        assert!(reason_text("task_not_terminal", false).contains("Alt+D"));
        assert!(reason_text("task_not_terminal", true).contains("after marking done"));
    }

    #[test]
    fn worktree_cleanup_modal_scrolls_long_reports_and_escape_does_not_queue() {
        let (mut menu, tx, receivers) = fixture();
        let rows: Vec<_> = (0..60)
            .map(|i| json!({"path":format!("/worktrees/path-{i}"), "reason":"live_session"}))
            .collect();
        tx.send((
            HostId::new("sessions"),
            Ok(json!({"phase":"preview", "confirmation_protocol":2, "candidates":rows})),
        ))
        .unwrap();
        menu.poll();
        for _ in 0..100 {
            menu.key(key(KeyCode::Char('j')));
        }
        let backend = ratatui::backend::TestBackend::new(120, 30);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| menu.draw(frame, frame.area()))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            text.contains("path-59"),
            "last checkout can be reached: {text}"
        );
        assert!(matches!(menu.key(key(KeyCode::Esc)), InputOutcome::Cancel));
        assert!(receivers.iter().all(|rx| rx.try_recv().is_err()));
        for _ in 0..100 {
            menu.key(key(KeyCode::Char('k')));
        }
        assert_eq!(menu.scroll, 0);
    }
}
