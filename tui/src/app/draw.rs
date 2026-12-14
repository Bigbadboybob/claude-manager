//! Rendering: the frame draw entrypoint, sidebar/status-bar/terminal/continuous-column painters, and every dialog overlay.

use super::*;

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

const SPINNER_INTERVAL_MS: u128 = 80;

/// Frame duration of the `notify_user` attention animation — the "rainbow
/// heartbeat". A session with a pending alert advances one frame every
/// `ALERT_FRAME_MS`, pulsing its glyph small→large while the color cycles
/// through the rainbow so it pops against the steady green-spinner / white-dot
/// indicators around it.
const ALERT_FRAME_MS: u128 = 120;

/// Glyph pulse — the bead grows then shrinks. 6 frames. The color it cycles
/// through per frame is `theme::ALERT_RAINBOW`.
const ALERT_PULSE: &[&str] = &["\u{00b7}", "\u{2022}", "\u{25cf}", "\u{25c9}", "\u{25cf}", "\u{2022}"];

fn compact_duration(seconds: f64) -> String {
    let mut whole = seconds.max(0.0).round() as u64;
    let days = whole / 86_400;
    whole %= 86_400;
    let hours = whole / 3_600;
    whole %= 3_600;
    let minutes = whole / 60;
    if days > 0 { return format!("{days}d{hours}h"); }
    if hours > 0 {
        return if minutes == 0 { format!("{hours}h") } else { format!("{hours}h{minutes:02}m") };
    }
    if minutes > 0 { return format!("{minutes}m"); }
    "now".into()
}

pub(super) fn continuous_team_header(
    name: &str,
    marker: &crate::app::org_model::ContinuousMarker,
    now: f64,
) -> String {
    let health = if marker.health.is_empty() { "blocked" } else { marker.health.as_str() };
    if let Some(cadence) = marker.cadence_secs {
        let next = marker.next_run.map(|at| compact_duration(at - now)).unwrap_or_else(|| "—".into());
        return format!("⟳ every {} · next {} · {}", compact_duration(cadence), next, health);
    }
    let pending: u64 = marker.queues.iter().filter_map(|row| row.get("pending").and_then(serde_json::Value::as_u64)).sum();
    if !marker.queues.is_empty() {
        return format!("⟳ queue · {pending} pending · {health}");
    }
    format!("⟳ {name} · {health}")
}

pub(super) fn continuous_team_box_header(header: &str) -> String {
    format!("╭─ {header} ─╮")
}

pub(super) const fn continuous_team_box_footer() -> &'static str {
    "╰────────────────────╯"
}

/// Value spans for a color field in the A-e settings dialogs: the current
/// swatch and its name, or "none". While focused, a hint names the key
/// that opens the grid picker (`color_grid.rs`).
fn color_picker_spans(current: Option<&str>, focused: bool) -> Vec<Span<'static>> {
    let dim = Style::default().fg(theme::DIM);
    let mut spans: Vec<Span<'static>> = Vec::new();
    match current.and_then(|name| theme::user_color(name).map(|c| (name, c))) {
        Some((name, color)) => {
            spans.push(Span::styled("\u{2588}\u{2588} ", Style::default().fg(color)));
            spans.push(Span::styled(name.to_string(), Style::default().fg(theme::TEXT)));
        }
        None => spans.push(Span::styled("none", dim)),
    }
    if focused {
        spans.push(Span::styled("  Enter: pick", dim));
    }
    spans
}

fn aggregate_indicator(
    run: &WorkflowRun,
    ws: &Workspace,
    spinner: &'static str,
) -> (&'static str, Style) {
    match run.status {
        workflow::RunStatus::Done => ("\u{2713}", Style::default().fg(theme::OK)),
        workflow::RunStatus::Paused => ("\u{25cf}", Style::default().fg(theme::ATTN)),
        _ => {
            // Match the per-session indicator logic: active iff any participant
            // session tagged with this run_id is Running and not exited.
            let any_running = ws.sessions.iter().any(|ts| {
                ts.workflow_run_id.as_ref() == Some(&run.run_id)
                    && ts.status == SessionStatus::Running
                    && !ts.session.exited
            });
            if any_running {
                (spinner, Style::default().fg(theme::OK))
            } else {
                ("\u{25cf}", Style::default().fg(theme::TEXT))
            }
        }
    }
}

/// Per-draw-section timing logger. Mirrors `main::log_slow_phase`
/// but with a tighter 50ms threshold so sub-components of a slow
/// `draw` phase get attributed individually (the main-loop
/// `phase=draw` log only fires on the aggregate, which can hide
/// a single hot widget). Same log file + format prefix so a
/// reader can tail one file for both granularities.
fn log_draw_section(section: &str, elapsed: std::time::Duration) {
    const THRESHOLD: std::time::Duration = std::time::Duration::from_millis(50);
    if elapsed < THRESHOLD {
        return;
    }
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let dir = std::path::PathBuf::from(home).join(".cm");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("slow-ticks.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(
            f,
            "{} phase=draw:{} elapsed_ms={}",
            now,
            section,
            elapsed.as_millis(),
        );
    }
}

impl App {
    pub(super) fn spinner_frame(&self) -> &'static str {
        let elapsed = self.start_time.elapsed().as_millis();
        let idx = (elapsed / SPINNER_INTERVAL_MS) as usize % SPINNER_FRAMES.len();
        SPINNER_FRAMES[idx]
    }

    /// Current animation frame of the alert heartbeat — a monotonic counter
    /// off the same clock the spinner uses. Drives both the glyph/color pick
    /// and the redraw trigger in `tick_alerts`.
    pub(super) fn alert_frame(&self) -> u64 {
        (self.start_time.elapsed().as_millis() / ALERT_FRAME_MS) as u64
    }

    /// Glyph + style for an alerting session's indicator at the current frame:
    /// a bold bead that pulses small→large while its color cycles through the
    /// rainbow. Fully replaces the normal status indicator while the alert is
    /// pending — the animation *is* the signal.
    pub(super) fn alert_indicator(&self) -> (&'static str, Style) {
        let f = self.alert_frame() as usize;
        let glyph = ALERT_PULSE[f % ALERT_PULSE.len()];
        let color = theme::ALERT_RAINBOW[f % theme::ALERT_RAINBOW.len()];
        (glyph, Style::default().fg(color).add_modifier(Modifier::BOLD))
    }

    pub fn draw(&mut self, frame: &mut Frame) {
        if self.usage.open {
            self.draw_usage(frame, frame.area());
            return;
        }
        if self.roster.visible {
            self.draw_roster(frame);
            self.global_settings.draw(frame, frame.area());
            self.draw_availability(frame, frame.area());
            return;
        }
        if self.orgchart.visible {
            self.draw_orgchart(frame);
            self.global_settings.draw(frame, frame.area());
            self.draw_availability(frame, frame.area());
            return;
        }
        if self.board.visible {
            self.draw_board(frame);
            self.global_settings.draw(frame, frame.area());
            self.draw_availability(frame, frame.area());
            return;
        }
        if self.messages.visible {
            self.draw_messages(frame);
            self.global_settings.draw(frame, frame.area());
            self.draw_availability(frame, frame.area());
            return;
        }
        let area = frame.area();

        // Phase 6: bottom layout — content / [activity strip] / status bar.
        // Activity strip renders only when toggled on (Alt-,) and we have
        // entries to show; fixed at 5 lines so it doesn't dominate the
        // screen but shows enough recent context to be useful.
        let activity_height: u16 = if self.activity_visible
            && !self.activity_log.is_empty()
            && area.height >= 8
        {
            5
        } else {
            0
        };
        let rows = if activity_height > 0 {
            Layout::vertical([
                Constraint::Min(1),
                Constraint::Length(activity_height),
                Constraint::Length(1),
            ])
            .split(area)
        } else {
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(area)
        };

        let content_area = rows[0];
        let bar_area = if activity_height > 0 { rows[2] } else { rows[1] };
        let activity_area = if activity_height > 0 { Some(rows[1]) } else { None };

        // Wipe the content area first so stale cells from a previous frame's
        // wider/taller widgets don't bleed through when a new panel renders
        // less content. Ratatui only diffs touched cells; without this, the
        // user sees artifacts in the gaps after switching views/panels (the
        // status bar is fully painted by draw_status_bar so it doesn't need
        // clearing here).
        // Clear-on-transition: only wipe the content area when a
        // layout-changing event happened (view switch, input
        // dialog open/close). Steady-state draws skip Clear and
        // let ratatui's incremental diff handle redraw — which
        // was the dominant cost pre-fix (Clear forced every cell
        // changed → ratatui flushed the entire screen as ANSI
        // escapes on every frame, ~200-400ms per draw).
        let cur_input_disc = std::mem::discriminant(&self.input_mode);
        let layout_changed = self.last_drawn_view_mode.as_ref() != Some(&self.view_mode)
            || self.last_drawn_input_disc != Some(cur_input_disc);
        if layout_changed {
            let t = std::time::Instant::now();
            frame.render_widget(Clear, content_area);
            log_draw_section("clear", t.elapsed());
        }
        self.last_drawn_view_mode = Some(self.view_mode.clone());
        self.last_drawn_input_disc = Some(cur_input_disc);

        match self.view_mode {
            ViewMode::Sessions => {
                // Phase 5: the dedicated continuous pane is retired. Every
                // session, including legacy continuous sessions, uses the
                // ordinary main sidebar.
                let cols = Layout::horizontal([
                    Constraint::Min(40),
                    Constraint::Length(SIDEBAR_WIDTH),
                ])
                .split(content_area);

                let t = std::time::Instant::now();
                self.draw_terminal(frame, cols[0]);
                log_draw_section("sessions:terminal", t.elapsed());

                let t = std::time::Instant::now();
                self.draw_session_list(frame, cols[1]);
                log_draw_section("sessions:list", t.elapsed());

            }
            ViewMode::Planning => {
                let t = std::time::Instant::now();
                let strip = self.on_boards_height(content_area);
                let rows = Layout::vertical([Constraint::Min(1), Constraint::Length(strip)]).split(content_area);
                self.planning.draw(frame, rows[0]);
                self.draw_on_boards(frame, rows[1]);
                self.draw_place(frame, rows[0]);
                log_draw_section("planning", t.elapsed());
            }
        }

        if let Some(act_area) = activity_area {
            let t = std::time::Instant::now();
            self.draw_activity_feed(frame, act_area);
            log_draw_section("activity", t.elapsed());
        }
        let t = std::time::Instant::now();
        self.draw_status_bar(frame, bar_area);
        log_draw_section("status", t.elapsed());

        // Draw input overlay if active (sessions mode only).
        if matches!(self.view_mode, ViewMode::Sessions) {
            // A-i peek: the draw computes the wrapped content height (the
            // only place the final wrap width is known) and reports the max
            // scroll offset; it's written back into the modal state after
            // the immutable borrow of `input_mode` ends.
            let mut peek_max: Option<u16> = None;
            match &self.input_mode {
                InputMode::ContinuousControl(menu) => menu.draw(frame, area),
                InputMode::WorktreeCleanup(menu) => menu.draw(frame, area),
                InputMode::ForkSession(form) => form.draw(frame, area),
                InputMode::Handoff(form) => form.draw(frame, area),
                InputMode::NewSession {
                    engine,
                    label_text,
                    branch_text,
                    idle_timeout_text,
                    repo_url,
                    seed_from,
                    host_id,
                    active_field,
                } => {
                    self.draw_input_dialog(
                        frame,
                        area,
                        label_text,
                        branch_text,
                        idle_timeout_text,
                        repo_url,
                        seed_from.as_deref(),
                        host_id,
                        *engine,
                        *active_field,
                    );
                }
                InputMode::NewTerminalSession {
                    workspace_id,
                    session_type,
                    seed_from,
                    resume_from,
                    active_field,
                    ..
                } => {
                    self.draw_new_terminal_dialog(
                        frame,
                        area,
                        workspace_id,
                        session_type,
                        seed_from.as_deref(),
                        resume_from.as_deref(),
                        *active_field,
                    );
                }
                InputMode::SessionSettings { name, idle_timeout, burst_threshold, hidden, notify_on_idle, global_perms, color, seeded_from_snapshot, transcript_id, session_type, member_section, active_field, .. } => {
                    self.draw_session_settings(
                        frame,
                        area,
                        name,
                        idle_timeout,
                        burst_threshold,
                        *hidden,
                        *notify_on_idle,
                        *global_perms,
                        color.as_deref(),
                        seeded_from_snapshot.as_deref(),
                        transcript_id.as_deref(),
                        session_type,
                        member_section.as_ref(),
                        *active_field,
                    );
                }
                InputMode::TranscriptPicker { candidates, selected, target } => {
                    self.draw_transcript_picker(frame, area, candidates, *selected, target);
                }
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
                } => {
                    self.draw_workspace_settings(
                        frame,
                        area,
                        workspace_id,
                        name,
                        color.as_deref(),
                        *pinned,
                        section.as_deref(),
                        anchor.as_deref(),
                        anchor_choices,
                        tasks,
                        *task_at,
                        *active_field,
                    );
                }
                InputMode::SectionSettings { section_id, name, color, active_field } => {
                    self.draw_section_settings(
                        frame,
                        area,
                        section_id.is_none(),
                        name,
                        color.as_deref(),
                        *active_field,
                    );
                }
                InputMode::SaveSnapshot {
                    name_text,
                    description_text,
                    active_field,
                    error,
                    ..
                } => {
                    self.draw_save_snapshot(
                        frame,
                        area,
                        name_text,
                        description_text,
                        *active_field,
                        error.as_deref(),
                    );
                }
                InputMode::SnapshotCatalog {
                    snapshots,
                    selected,
                    mode,
                    picker_target,
                    status_msg,
                } => {
                    self.draw_snapshot_catalog(
                        frame,
                        area,
                        snapshots,
                        *selected,
                        mode,
                        picker_target.is_some(),
                        status_msg.as_deref(),
                    );
                }
                InputMode::WorkflowPicker { names, selected, .. } => {
                    self.draw_workflow_picker(frame, area, names, *selected);
                }
                InputMode::WorkflowLaunchConfirm { ws_id, workflow_name, slots, active_slot, goal, .. } => {
                    self.draw_workflow_launch(
                        frame,
                        area,
                        ws_id,
                        workflow_name,
                        slots,
                        *active_slot,
                        goal,
                    );
                }
                InputMode::WorkflowHistory { run_id } => {
                    self.draw_workflow_history(frame, area, run_id);
                }
                InputMode::PastWorkspacePicker { candidates, query, selected } => {
                    self.draw_past_workspace_picker(frame, area, candidates, query, *selected);
                }
                InputMode::SessionPalette { candidates, query, selected } => {
                    self.draw_session_palette(frame, area, candidates, query, *selected);
                }
                InputMode::SidebarSearch { query } => {
                    self.draw_sidebar_search(frame, area, query);
                }
                InputMode::TaskPeek { lines, scroll, .. } => {
                    peek_max = Some(self.draw_task_peek(frame, area, lines, *scroll));
                }
                InputMode::Confirm { prompt, action } => {
                    self.draw_confirm(frame, area, prompt, matches!(action, ConfirmAction::BackgroundRecovery { .. } | ConfirmAction::ReconcileBackground { .. }));
                }
                InputMode::Normal => {}
            }
            self.draw_color_grid(frame, area);
            if let Some(m) = peek_max {
                if let InputMode::TaskPeek { scroll, max_scroll, .. } = &mut self.input_mode {
                    *max_scroll = m;
                    *scroll = (*scroll).min(m);
                }
            }
        }
        // Leave the task sidebar visible beside the live appearance preview.
        let terminal_width = area.width.saturating_sub(SIDEBAR_WIDTH);
        let settings_area = if self.view_mode == ViewMode::Sessions && terminal_width >= 40 {
            Rect { width: terminal_width, ..area }
        } else { area };
        self.global_settings.draw(frame, settings_area);
        self.draw_availability(frame, area);
    }

    /// The Lead field's text: the pinned session's label, or what the
    /// shared rule picks with no pin.
    fn lead_label(&self, task: &super::input::WorkspaceTaskEdit) -> String {
        match &task.lead {
            Some(uid) => task
                .lead_choices
                .iter()
                .find(|(u, _)| u == uid)
                .map_or_else(|| uid.clone(), |(_, label)| label.clone()),
            None => {
                let rule = match self.all_leads().get(task.task_id.as_str()) {
                    Some(super::tree::Lead::Session(uid)) => {
                        task.lead_choices.iter().find(|(u, _)| u == uid).map(|(_, l)| l.clone())
                    }
                    Some(super::tree::Lead::Owner { stand_in }) => {
                        Some(super::symbols::owner_label(*stand_in).to_owned())
                    }
                    _ => None,
                };
                format!("auto ({})", rule.as_deref().unwrap_or("no live agent"))
            }
        }
    }

    /// `<label>: <choice>` row for the sidebar-section picker on the
    /// workspace settings form. `auto` = inherit through the task
    /// tree, `none` = explicitly loose, else the section name.
    fn section_picker_line(
        &self,
        label: &str,
        section: Option<&str>,
        focused: bool,
    ) -> Line<'static> {
        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);
        let mut spans = vec![Span::styled(label.to_string(), if focused { white } else { dim })];
        let value = self.section_choice_label(section);
        let value_style = match section {
            Some(id) if !id.is_empty() => self
                .section_by_id(id)
                .and_then(|s| s.color.as_deref())
                .and_then(theme::user_color)
                .map(|c| Style::default().fg(c))
                .unwrap_or(white),
            _ => white,
        };
        spans.push(Span::styled(value, value_style));
        if focused {
            spans.push(Span::styled(
                if self.sections.is_empty() {
                    "  \u{2190}/\u{2192}  (no sections yet — A-N creates one)".to_string()
                } else {
                    "  \u{2190}/\u{2192}".to_string()
                },
                dim,
            ));
        }
        Line::from(spans)
    }

    /// Create / edit form for a sidebar section (A-N / A-e on a header).
    fn draw_section_settings(
        &self,
        frame: &mut Frame,
        area: Rect,
        creating: bool,
        name: &str,
        color: Option<&str>,
        active_field: u8,
    ) {
        let width = 60u16.min(area.width.saturating_sub(4));
        let height = 7u16;
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::TEXT))
            .title(if creating { " New Section " } else { " Section Settings " });
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);
        let name_cursor = if active_field == 0 { "\u{2588}" } else { "" };
        let lines = vec![
            Line::from(vec![
                Span::styled("   Name: ", dim),
                Span::styled(name.to_string(), white),
                Span::styled(name_cursor, white),
            ]),
            Line::from(""),
            {
                let mut spans = vec![Span::styled(
                    "  Color: ",
                    if active_field == 1 { white } else { dim },
                )];
                spans.extend(color_picker_spans(color, active_field == 1));
                Line::from(spans)
            },
            Line::from(""),
            Line::from(Span::styled(
                if creating {
                    "Tab next \u{00b7} Enter create \u{00b7} Esc cancel"
                } else {
                    "Tab next \u{00b7} Enter save \u{00b7} Esc cancel"
                },
                dim,
            )),
        ];
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_confirm(&self, frame: &mut Frame, area: Rect, prompt: &str, background: bool) {
        let width = if background { 100 } else { 70 }.min(area.width.saturating_sub(4));
        let height = if background {
            let inner = usize::from(width.saturating_sub(2)).max(1);
            let lines = prompt.lines().map(|line| 1 + unicode_width::UnicodeWidthStr::width(line).div_ceil(inner)).sum::<usize>();
            u16::try_from(lines.saturating_add(6)).unwrap_or(u16::MAX).min(area.height.saturating_sub(2))
        } else { 5 };
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::ATTN))
            .title(" Confirm ");
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);
        let mut lines: Vec<Line<'_>> = prompt.lines()
            .map(|line| Line::from(Span::styled(line.to_owned(), white))).collect();
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(if background { "y confirm \u{00b7} n/Esc cancel" } else { "y/Enter confirm \u{00b7} n/Esc cancel" }, dim)));
        frame.render_widget(Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false }), inner);
    }

    fn draw_input_dialog(
        &self,
        frame: &mut Frame,
        area: Rect,
        label_text: &str,
        branch_text: &str,
        idle_timeout_text: &str,
        repo_url: &str,
        seed_from: Option<&str>,
        host_id: &cm_daemon::host_id::HostId,
        engine: LaunchEngine,
        active_field: u8,
    ) {
        let agy = self.antigravity_hosts.contains(host_id);
        let width = 68u16.min(area.width.saturating_sub(4));
        let height = 17u16;
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::TEXT))
            .title(Span::styled(
                " New Workspace ",
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ));

        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let repo_name = repo_url
            .trim_end_matches('/')
            .trim_end_matches(".git")
            .rsplit('/')
            .next()
            .unwrap_or(repo_url);

        let cursor = "\u{2588}";
        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);
        let highlight = Style::default()
            .fg(theme::TEXT)
            .add_modifier(Modifier::BOLD);

        let repo_style = if active_field == 0 { highlight } else { white };
        let repo_hint = if active_field == 0 && self.config.repos.len() > 1 {
            "  \u{2190}/\u{2192} change"
        } else {
            ""
        };
        let name_cursor = if active_field == 1 { cursor } else { "" };
        let branch_cursor = if active_field == 2 { cursor } else { "" };
        let timeout_cursor = if active_field == 3 { cursor } else { "" };

        let branch_hint = if branch_text.trim() == "." {
            "  in-place (main repo, no worktree)"
        } else if branch_text.is_empty() && active_field != 2 {
            "main"
        } else {
            ""
        };

        let seed_label = sanitize_for_display(seed_from.unwrap_or(
            if engine == LaunchEngine::Antigravity { "[N/A]" } else { "[none]" },
        ));
        let seed_style = if active_field == 4 { highlight } else { white };
        let seed_hint = match (active_field == 4, seed_from.is_some()) {
            (true, true) => "  Esc clear",
            (true, false) if engine == LaunchEngine::Antigravity => "  snapshots unavailable",
            (true, false) => "  Enter pick",
            _ => "",
        };

        let host_label = sanitize_for_display(host_id.as_str());
        let host_style = if active_field == 5 { highlight } else { white };
        // ←/→ only does something with more than one configured host.
        let host_hint = if active_field == 5 && self.hosts.hosts.len() > 1 {
            "  \u{2190}/\u{2192} change"
        } else {
            ""
        };

        let mut engine_line = crate::planning::engine_line(engine, agy);
        if active_field == 6 {
            engine_line.spans.push(Span::styled("  ←/→ change", dim));
        }

        let reports_style = if active_field == 7 { highlight } else { white };
        let reports_hint = match (&self.new_session_reports_to, active_field == 7) {
            (crate::task_picker::ReportsTo::Standalone, true) => "  Enter or type to pick a task",
            (crate::task_picker::ReportsTo::Task(_), true) => "  Enter change \u{00b7} Bksp standalone",
            _ => "",
        };

        let lines = vec![
            Line::from(vec![
                Span::styled("    Repo: ", dim),
                Span::styled(repo_name, repo_style),
                Span::styled(repo_hint, dim),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("    Name: ", dim),
                Span::styled(label_text, white),
                Span::styled(name_cursor, white),
            ]),
            Line::from(vec![
                Span::styled("  Branch: ", dim),
                Span::styled(branch_text, white),
                Span::styled(branch_cursor, white),
                Span::styled(branch_hint, dim),
            ]),
            Line::from(vec![
                Span::styled("Idle (s): ", dim),
                Span::styled(idle_timeout_text, white),
                Span::styled(timeout_cursor, white),
            ]),
            Line::from(vec![
                Span::styled("    Seed: ", dim),
                Span::styled(seed_label, seed_style),
                Span::styled(seed_hint, dim),
            ]),
            Line::from(vec![
                Span::styled("    Host: ", dim),
                Span::styled(host_label, host_style),
                Span::styled(host_hint, dim),
            ]),
            engine_line,
            Line::from(vec![
                Span::styled("Reports to: ", dim),
                Span::styled(self.new_session_reports_to.label(), reports_style),
                Span::styled(reports_hint, dim),
            ]),
            self.form_model.line("   Model: ", active_field == 8),
            Line::from(""),
            Line::from(Span::styled(
                "Tab switch field \u{00b7} Enter start \u{00b7} Esc cancel",
                dim,
            )),
        ];

        frame.render_widget(Paragraph::new(lines), inner);
        if let Some(picker) = &self.new_session_picker {
            picker.draw(frame, dialog_area);
        }
    }

    fn draw_new_terminal_dialog(
        &self,
        frame: &mut Frame,
        area: Rect,
        workspace_id: &str,
        session_type: &str,
        seed_from: Option<&str>,
        resume_from: Option<&str>,
        active_field: u8,
    ) {
        let agy = self.form_host(workspace_id).is_some_and(|h| self.antigravity_hosts.contains(h));
        let options = super::input::session_types(agy || session_type == "antigravity");
        let width = 68u16.min(area.width.saturating_sub(4));
        let height = 11 + options.len() as u16;
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);

        // Resolve workspace name from the stable id at render time —
        // tolerates a reorder while the form is open.
        let ws_name = self
            .workspaces
            .iter()
            .find(|w| w.id == workspace_id)
            .map(|w| w.name.as_str())
            .unwrap_or("?");

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::TEXT))
            .title(Span::styled(
                " Add Session ",
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ));

        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let max_name = (width as usize).saturating_sub(8);
        let display_name: String = ws_name.chars().take(max_name).collect();

        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);
        let highlight = Style::default()
            .fg(theme::TEXT)
            .add_modifier(Modifier::BOLD);

        let mut lines = vec![
            Line::from(vec![
                Span::styled("  Task: ", dim),
                Span::styled(display_name, white),
            ]),
            Line::from(""),
        ];
        // The session-type rows are field 0 and j/k cycle them in place.
        // A `▸` marker on the active row group makes it easy to see which
        // field has focus once the seed-from line is in play below.
        let type_marker = if active_field == 0 { "▸ " } else { "  " };
        for opt in options {
            let ind = if session_type == *opt { ">" } else { " " };
            let st = if session_type == *opt {
                if active_field == 0 { highlight } else { white }
            } else {
                Style::default().fg(theme::MUTED)
            };
            lines.push(Line::from(Span::styled(
                format!("{}{} {}{}", type_marker, ind, opt,
                    if *opt == "antigravity" && !agy { " (unavailable)" } else { "" }),
                st,
            )));
        }
        lines.push(Line::from(Span::styled(self.form_host_label(workspace_id), dim)));
        lines.push(Line::from(""));
        let seed_label = sanitize_for_display(seed_from.unwrap_or(
            if matches!(session_type, "bash" | "antigravity") { "[N/A]" } else { "[none]" },
        ));
        let seed_style = if active_field == 1 { highlight } else { white };
        let seed_hint = match (active_field == 1, seed_from.is_some(), session_type) {
            (true, _, "bash" | "antigravity") => "  not pickable",
            (true, true, _) => "  Esc clear",
            (true, false, _) => "  Enter pick",
            _ => "",
        };
        lines.push(Line::from(vec![
            Span::styled("  Seed: ", dim),
            Span::styled(seed_label, seed_style),
            Span::styled(seed_hint, dim),
        ]));
        // proper-resume: resume an existing conversation of this
        // worktree (the native replacement for A-s + `/resume`).
        let resume_label = match (resume_from, session_type) {
            (_, "bash") => "[N/A]".to_string(),
            (Some(id), _) => format!("{}\u{2026}", transcripts::short_id(id)),
            (None, _) => "[none]".to_string(),
        };
        let resume_style = if active_field == 2 { highlight } else { white };
        let resume_hint = match (active_field == 2, resume_from.is_some(), session_type) {
            (true, _, "bash") => "  not pickable",
            (true, true, _) => "  Esc clear",
            (true, false, _) => "  Enter pick",
            _ => "",
        };
        lines.push(Line::from(vec![
            Span::styled("Resume: ", dim),
            Span::styled(resume_label, resume_style),
            Span::styled(resume_hint, dim),
        ]));
        if resume_from.is_some() {
            lines.push(Line::from(Span::styled(" Model and effort: use resumed session settings", dim)));
        } else {
            lines.push(self.form_model.line(" Model: ", active_field == 3));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Tab field \u{00b7} j/k type \u{00b7} Enter start \u{00b7} Esc cancel",
            dim,
        )));

        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_session_settings(
        &self,
        frame: &mut Frame,
        area: Rect,
        name: &str,
        idle_timeout: &str,
        burst_threshold: &str,
        hidden: bool,
        notify_on_idle: bool,
        global_perms: bool,
        color: Option<&str>,
        seeded_from_snapshot: Option<&str>,
        transcript_id: Option<&str>,
        session_type: &str,
        member_section: Option<&super::input::MemberSectionForm>,
        active_field: u8,
    ) {
        let width = 55u16.min(area.width.saturating_sub(4));
        // Seeded-from line is a 2-line block (blank + "Seeded from: <name>")
        // only when the field is set; otherwise the dialog keeps its old
        // size so the unrelated common case doesn't grow. +2 rows for the
        // global-perms field (blank + line), +2 for the color picker,
        // +2 for the transcript field.
        let height = (if seeded_from_snapshot.is_some() { 23u16 } else { 21u16 })
            .saturating_add(if member_section.is_some() { 2 } else { 0 }).min(area.height.saturating_sub(2).max(1));
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::TEXT))
            .title(Span::styled(
                " Session Settings ",
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ));

        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let cursor = "\u{2588}";
        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);

        let name_cursor = if active_field == 0 { cursor } else { "" };
        let timeout_cursor = if active_field == 1 { cursor } else { "" };
        let burst_cursor = if active_field == 2 { cursor } else { "" };
        let hidden_marker = if hidden { "[x]" } else { "[ ]" };
        let hidden_style = if active_field == 3 { white } else { dim };
        let notify_marker = if notify_on_idle { "[x]" } else { "[ ]" };
        let notify_style = if active_field == 4 { white } else { dim };
        let perms_marker = if session_type == "bash" { "[N/A]" } else if global_perms { "[x]" } else { "[ ]" };
        // Highlight the grant in yellow when on — it's a privileged,
        // cross-session capability, not a routine toggle.
        let perms_style = if active_field == 5 {
            Style::default().fg(theme::ATTN)
        } else if global_perms {
            Style::default().fg(theme::ATTN).add_modifier(Modifier::DIM)
        } else {
            dim
        };

        let mut lines = vec![
            Line::from(vec![
                Span::styled("           Name: ", dim),
                Span::styled(name, white),
                Span::styled(name_cursor, white),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("       Idle (s): ", dim),
                Span::styled(idle_timeout, white),
                Span::styled(timeout_cursor, white),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("Burst (wakeups): ", dim),
                Span::styled(burst_threshold, white),
                Span::styled(burst_cursor, white),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("         Hidden: ", dim),
                Span::styled(hidden_marker, hidden_style),
                Span::styled(if active_field == 3 { "  Space to toggle" } else { "" }, dim),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled(" Notify on idle: ", dim),
                Span::styled(notify_marker, notify_style),
                Span::styled(if active_field == 4 { "  Space to toggle" } else { "" }, dim),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("   Global perms: ", dim),
                Span::styled(perms_marker, perms_style),
                Span::styled(
                    if session_type == "bash" {
                        "  shell terminal"
                    } else if active_field == 5 {
                        "  Space — control ANY session"
                    } else {
                        ""
                    },
                    dim,
                ),
            ]),
            Line::from(""),
            {
                let mut spans = vec![Span::styled(
                    "          Color: ",
                    if active_field == 6 { white } else { dim },
                )];
                spans.extend(color_picker_spans(color, active_field == 6));
                Line::from(spans)
            },
            Line::from(""),
            {
                // proper-resume: the row's transcript binding — what A-R
                // and a startup restore resume from. Enter opens the
                // picker to rebind it.
                let value = match (session_type, transcript_id) {
                    ("bash", _) => "[N/A]".to_string(),
                    (_, Some(id)) => format!("{}\u{2026}", transcripts::short_id(id)),
                    (_, None) => "[none]".to_string(),
                };
                let hint = match (active_field == 7, session_type) {
                    (true, "bash") => "  no transcript",
                    (true, _) => "  Enter to rebind",
                    _ => "",
                };
                Line::from(vec![
                    Span::styled(
                        "     Transcript: ",
                        if active_field == 7 { white } else { dim },
                    ),
                    Span::styled(value, if active_field == 7 { white } else { dim }),
                    Span::styled(hint, dim),
                ])
            },
        ];

        if let Some(member) = member_section {
            lines.push(Line::from(""));
            let value = if member.editable && member.choice.is_none() { format!("auto ({})", member.effective_label) }
                else if member.editable { self.section_choice_label(member.choice.as_deref()) }
                else { format!("{} (read-only)", member.effective_label) };
            lines.push(Line::from(vec![
                Span::styled("Section (member): ", if active_field == 8 { white } else { dim }),
                Span::styled(value, white),
                Span::styled(if member.editable && active_field == 8 { "  ←/→" } else { "" }, dim),
            ]));
        }

        if let Some(snap) = seeded_from_snapshot {
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("   Seeded from: ", dim),
                Span::styled(snap, white),
            ]));
        }

        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Tab next field \u{00b7} Enter save \u{00b7} Esc cancel",
            dim,
        )));

        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_save_snapshot(
        &self,
        frame: &mut Frame,
        area: Rect,
        name_text: &str,
        description_text: &str,
        active_field: u8,
        error: Option<&str>,
    ) {
        let width = 60u16.min(area.width.saturating_sub(4));
        // Base = 11 rows (title, name, blank, description, blank, blank,
        // hint). +2 when an error is being shown.
        let height = if error.is_some() { 13u16 } else { 11u16 };
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::TEXT))
            .title(Span::styled(
                " Save Snapshot ",
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let cursor = "\u{2588}";
        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);
        let red = Style::default().fg(theme::ERROR);

        let name_cursor = if active_field == 0 { cursor } else { "" };
        let desc_cursor = if active_field == 1 { cursor } else { "" };

        let mut lines = vec![
            Line::from(vec![
                Span::styled("        Name: ", dim),
                Span::styled(name_text, white),
                Span::styled(name_cursor, white),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled(" Description: ", dim),
                Span::styled(description_text, white),
                Span::styled(desc_cursor, white),
            ]),
            Line::from(""),
        ];

        if let Some(msg) = error {
            // Validation errors that quote an offending character can
            // include ESC / control bytes — sanitize on render so they
            // don't drive the terminal.
            lines.push(Line::from(Span::styled(sanitize_for_display(msg), red)));
            lines.push(Line::from(""));
        }

        lines.push(Line::from(Span::styled(
            "Tab switch field \u{00b7} Enter save \u{00b7} Esc cancel",
            dim,
        )));

        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_workspace_settings(
        &self,
        frame: &mut Frame,
        area: Rect,
        workspace_id: &str,
        name: &str,
        color: Option<&str>,
        pinned: bool,
        section: Option<&str>,
        anchor: Option<&str>,
        anchor_choices: &[(String, String)],
        tasks: &[super::input::WorkspaceTaskEdit],
        task_at: usize,
        active_field: u8,
    ) {
        let width = 60u16.min(area.width.saturating_sub(4));
        // The workspace's task adds its name, lead and default models.
        let conflict = !self.workspace_override_conflicts(workspace_id, section).is_empty();
        let height = (if tasks.is_empty() { 13u16 } else { 18u16 }).saturating_add(u16::from(conflict));
        let x = (area.width.saturating_sub(width)) / 2;
        let y = (area.height.saturating_sub(height)) / 2;
        let dialog_area = Rect::new(x, y, width, height);

        frame.render_widget(Clear, dialog_area);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::TEXT))
            .title(Span::styled(
                " Workspace Settings ",
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(dialog_area);
        frame.render_widget(block, dialog_area);

        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);
        let name_cursor = if active_field == 0 { "\u{2588}" } else { "" };
        let pinned_marker = if pinned { "[x]" } else { "[ ]" };
        let pinned_style = if active_field == 2 { white } else { dim };
        let mut lines = vec![
            Line::from(vec![
                Span::styled("    Name: ", dim),
                Span::styled(name, white),
                Span::styled(name_cursor, white),
            ]),
            Line::from(""),
            {
                let mut spans = vec![Span::styled(
                    "   Color: ",
                    if active_field == 1 { white } else { dim },
                )];
                spans.extend(color_picker_spans(color, active_field == 1));
                Line::from(spans)
            },
            Line::from(""),
            Line::from(vec![
                Span::styled("  Pinned: ", dim),
                Span::styled(pinned_marker, pinned_style),
                Span::styled(
                    if active_field == 2 { "  Space to toggle" } else { "" },
                    dim,
                ),
            ]),
            Line::from(""),
            self.section_picker_line(" Section: ", section, active_field == 3),
            Line::from(""),
            Line::from(vec![Span::styled(" Display anchor: ", if active_field == 8 { white } else { dim }),
                Span::styled(anchor.map_or("Auto", |key| anchor_choices.iter().find(|(k, _)| k == key).map_or("Saved anchor", |(_, label)| label.as_str())), white)]),
            Line::from(""),
        ];
        if conflict { lines.push(Line::from(Span::styled("Saved override; workspace stays with its group", Style::default().fg(theme::ATTN)))); }
        if let Some(task) = tasks.get(task_at.min(tasks.len().saturating_sub(1))) {
            let field = |n: u8| if active_field == n { white } else { dim };
            let mut name_line = vec![
                Span::styled("    Task: ", field(4)),
                Span::styled(task.name.clone(), white),
                Span::styled(if active_field == 4 { "\u{2588}" } else { "" }, white),
            ];
            // Several tasks share the checkout: ←/→ picks which one.
            if tasks.len() > 1 {
                name_line.push(Span::styled(
                    format!("  {}/{}{}", task_at + 1, tasks.len(), if active_field == 4 { " \u{2190}/\u{2192}" } else { "" }),
                    dim,
                ));
            }
            lines.push(Line::from(name_line));
            lines.push(Line::from(vec![
                Span::styled("    Lead: ", field(5)),
                Span::styled("\u{2605} ", Style::default().fg(theme::LEAD)),
                Span::styled(self.lead_label(task), white),
                Span::styled(if active_field == 5 { "  \u{2190}/\u{2192}" } else { "" }, dim),
            ]));
            lines.push(task.models.line(0, "  Claude: ", active_field == 6));
            lines.push(task.models.line(1, "   Codex: ", active_field == 7));
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            "Tab next \u{00b7} Enter save \u{00b7} Esc cancel  (branch unchanged)",
            dim,
        )));
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_terminal(&self, frame: &mut Frame, area: Rect) {
        let has_session = self.active_session().is_some();

        let title_style = if has_session {
            Style::default().fg(theme::TEXT)
        } else {
            Style::default().fg(theme::DIM)
        };

        // Border stays calm DIM chrome except for a genuine alarm: a
        // reconnecting `⟳` session tints it ATTN. Running/afterglow state
        // deliberately does NOT tint the window border (owner call,
        // 2026-07-18 — the persistent green frame around the whole session
        // window was distracting); the sidebar indicator remains the
        // per-session state signal.
        let border_color = match self.active_session() {
            Some((_, ts)) if self.reconnecting_sessions.contains(&session_key(&ts.host_id, &ts.uid)) => theme::ATTN,
            _ => theme::DIM,
        };

        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color))
            .title(Span::styled(self.active_title(), title_style));

        if let Some((_, ts)) = self.active_session() {
            if let Some(health) = self.notification_health.get(&(ts.host_id.clone(), ts.uid.clone())) {
                let warning = if health["reason"] == "external_background" {
                    " Claude background session: notifications stalled · A-R to inspect "
                } else {
                    " Notifications stalled · A-R to inspect "
                };
                block = block.title_bottom(Line::from(Span::styled(
                    warning,
                    Style::default().fg(theme::ATTN),
                )));
            }
        }

        // Scrollback cue: when the active session's viewport is scrolled up
        // (not showing the live tail), surface a right-aligned ATTN tag in
        // the top border. Reading the offset per-frame means it vanishes the
        // moment the view returns to the tail (any input / Scroll::Bottom).
        let scrolled_back = self
            .active_session()
            .map(|(_, ts)| {
                crate::terminal_widget::scrollback_offset(&ts.session.term) > 0
            })
            .unwrap_or(false);
        if scrolled_back {
            block = block.title_top(
                Line::from(Span::styled(
                    " \u{25b2} scrollback ",
                    Style::default().fg(theme::ATTN),
                ))
                .right_aligned(),
            );
        }

        let inner = block.inner(area);
        frame.render_widget(block, area);

        if let Some((_, ts)) = self.active_session() {
            let widget = TerminalWidget::new(&ts.session.term, true)
                .images(ts.session.graphics.as_ref().map(|g| g.ids()));
            frame.render_widget(widget, inner);
        } else if let Some(wi) = self.active_workspace_index() {
            let ws = &self.workspaces[wi];
            let mut lines = vec![];
            // Show prompt + repo from first bound task, if any.
            if let Some(task) = self.first_task_for_ws(&ws.id) {
                if let Some(ref prompt) = task.prompt {
                    lines.push(Line::from(Span::styled(
                        prompt.as_str(),
                        Style::default().fg(theme::TEXT),
                    )));
                    lines.push(Line::from(""));
                }
            }
            if let Some(ref repo) = ws.repo_url {
                lines.push(Line::from(Span::styled(
                    format!("Repo: {}", repo),
                    Style::default().fg(theme::DIM),
                )));
            }
            if let Some(ref vm) = ws.worker_vm {
                lines.push(Line::from(Span::styled(
                    format!("VM: {}", vm),
                    Style::default().fg(theme::DIM),
                )));
            }
            if !lines.is_empty() {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                if ws.worker_vm.is_some() {
                    "Press Alt+A to SSH into this session"
                } else {
                    "Press Alt+A to attach"
                },
                Style::default().fg(theme::DIM),
            )));

            frame.render_widget(Paragraph::new(lines), inner);
        } else {
            let msg = if self.connected {
                Paragraph::new(
                    "No tasks \u{2014} press Alt+n to start a local session",
                )
                .style(Style::default().fg(theme::DIM))
            } else {
                Paragraph::new("Connecting to API...")
                    .style(Style::default().fg(theme::DIM))
            };
            frame.render_widget(msg, inner);
        }
    }

    /// A legacy continuous row needs the operator when its durable stage is
    /// OwnerReview, including the raw-`blocked` compatibility mapping.
    /// Never derive review ownership from session activity or idle time.
    fn session_needs_human(&self, ts: &TerminalSession) -> bool {
        let Some(tid) = ts.task_id.as_deref() else {
            return false;
        };
        self.tasks.iter().find(|t| t.task_id.as_deref() == Some(tid)).is_some_and(|t| {
            crate::continuous_stage::ContinuousStage::resolve(
                t.metadata.as_ref(), matches!(t.api_status, TaskStatus::Done),
                matches!(t.api_status, TaskStatus::Blocked),
            ) == crate::continuous_stage::ContinuousStage::OwnerReview
        })
    }

    /// P3 (Feature 1): the operator-facing question an orchestrator has parked on
    /// its planning task's metadata (`metadata.operator_question`), if any. A
    /// headless orchestrator can also call daemon-owned `notify_user` for an
    /// immediate attention alert. This durable question is set through
    /// `update_task(metadata=…)` (daemon-routed, works headless) and it
    /// rides the existing task-metadata sync (`reconcile_tasks`) to here —
    /// rendered as a distinct `◉` glyph + an inline text line in legacy
    /// continuous grouping so a pending decision (e.g. a `needs_human_decision`) is visible
    /// without attaching. The orchestrator clears it by writing the key back to
    /// null once resolved (the question is pending until IT resolves, not until
    /// the operator glances). Empty/whitespace is treated as absent.
    fn session_question(&self, ts: &TerminalSession) -> Option<String> {
        let tid = ts.task_id.as_deref()?;
        let task = self.tasks.iter().find(|t| t.task_id.as_deref() == Some(tid))?;
        Self::extract_operator_question(task.metadata.as_ref())
    }

    /// Pull `operator_question` out of a task's metadata bag, treating an
    /// empty/whitespace value (or a missing key / non-string) as absent — so a
    /// blank string never lights a content-less `◉`. Pure, so it's unit-testable
    /// without an App or a live session.
    fn extract_operator_question(metadata: Option<&serde_json::Value>) -> Option<String> {
        let q = metadata?.get("operator_question")?.as_str()?.trim();
        if q.is_empty() {
            None
        } else {
            Some(q.to_string())
        }
    }

    /// Dispatch-pending issues to render under an orchestrator row (gap found
    /// 2026-07-18): index issues an operator UNBLOCKED (cleared
    /// `blocked_reason` + dated `OPERATOR` directive, per the daemon's
    /// `continuous.dispatch_pending` scan) that the orchestrator has neither
    /// acknowledged (`operator_ack`) nor dispatched. The daemon can't see
    /// planning rows, so the liveness half of "not dispatched" is applied
    /// HERE: an issue whose `subtask_task_id` maps to a live planning task is
    /// dropped — the orchestrator already acted on it.
    pub(super) fn session_dispatch_pending(
        &self,
        ts: &TerminalSession,
    ) -> Vec<&cm_daemon::continuous::dispatch_pending::PendingIssue> {
        let Some(ct) = ts.continuous_task_id.as_deref() else {
            return Vec::new();
        };
        let Some(issues) = self
            .continuous_dispatch_pending
            .get(&ts.host_id)
            .and_then(|m| m.get(ct))
        else {
            return Vec::new();
        };
        issues
            .iter()
            .filter(|i| Self::issue_awaits_dispatch(i, &self.tasks))
            .collect()
    }

    /// Planning-liveness half of the dispatch-pending predicate. Pure, so
    /// it's unit-testable without an App: an issue still awaits dispatch
    /// unless its `subtask_task_id` maps to a non-done planning row (Done —
    /// or a task_id the board doesn't know, e.g. long-archived — is NOT
    /// live: a finished subtask doesn't clear a directive, only the
    /// orchestrator's ack or a fresh dispatch does).
    fn issue_awaits_dispatch(
        issue: &cm_daemon::continuous::dispatch_pending::PendingIssue,
        tasks: &[TaskEntry],
    ) -> bool {
        match issue.subtask_task_id.as_deref() {
            None => true,
            Some(tid) => !tasks.iter().any(|t| {
                t.task_id.as_deref() == Some(tid)
                    && !matches!(t.api_status, TaskStatus::Done)
            }),
        }
    }

    /// Legacy continuous grouping renderer retained for compatibility; the
    /// production layout no longer calls it. It renders orchestrators (depth
    /// 0) and their spawned subtasks (depth 1) from `visual_items_continuous`.
    fn draw_continuous_column(&mut self, frame: &mut Frame, area: Rect) {
        let title = self
            .sidebar_filter
            .as_deref()
            .map(|q| format!(" Continuous · /{} ", q))
            .unwrap_or_else(|| " Continuous ".to_string());
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::DIM))
            .title(Span::styled(title, Style::default().fg(theme::TEXT)));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height < 2 || inner.width < 4 {
            return;
        }

        let legend = crate::continuous_stage::legend();
        let legend_height = (legend.len() as u16).min(inner.height.saturating_sub(2));
        let rows_area = Rect { height: inner.height - legend_height, ..inner };
        let legend_area = Rect { y: inner.y + rows_area.height, height: legend_height, ..inner };
        frame.render_widget(Paragraph::new(legend).style(Style::default().fg(theme::DIM)), legend_area);

        let spinner = self.spinner_frame();
        // One clock sample for every row's idle-age bucket this frame.
        let now = Instant::now();
        let rows = self.visual_items_continuous();
        let mut items: Vec<ListItem> = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            let Some(si) = r.sess_idx else {
                let ws = &self.workspaces[r.ws_idx];
                let selected = self.cursor_column == SidebarColumn::Continuous && self.cursor == r.cursor();
                let last = rows[i + 1..].iter().find(|next| next.depth <= r.depth).is_none_or(|next| next.depth < r.depth);
                let name = crate::planning::truncate_with_ellipsis(&ws.name, (inner.width as usize).saturating_sub(19));
                let style = if selected { Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD) } else { Style::default().fg(theme::DIM) };
                items.push(ListItem::new(Line::from(Span::styled(format!("   {} {} (no session)", if last { "└" } else { "├" }, name), style))));
                continue;
            };
            let ts = &self.workspaces[r.ws_idx].sessions[si];
            // P3 (Feature 1): a parked operator-question wins the idle glyph and
            // adds a dim inline text line below the row (see the second Line push).
            let question = self.session_question(ts);
            // Dispatch-pending sub-lines (hollow yellow ○): operator-unblocked
            // index issues the orchestrator hasn't acted on yet. Orchestrator
            // rows only — a subtask row can't own index-level state.
            let pending = if r.depth == 0 {
                self.session_dispatch_pending(ts)
            } else {
                Vec::new()
            };
            // Idle age tints the needs-human ● and stale orchestrator labels.
            // Subtask labels retain their durable lifecycle color.
            let idle_bucket = self.display_idle_bucket(ts, now);
            let (indicator, indicator_style) = if self.reconnecting_sessions.contains(&session_key(&ts.host_id, &ts.uid)) {
                ("\u{27f3}", Style::default().fg(theme::ATTN))
            } else if ts.session_type == "bash" {
                super::symbols::engine("bash")
            } else if ts.hidden {
                (" ", Style::default())
            } else if let Some(engine) = self.agent_indicator(ts) {
                engine
            } else {
                match if self.display_running(ts) { SessionStatus::Running } else { SessionStatus::Idle } {
                    SessionStatus::Running => (spinner, Style::default().fg(theme::OK)),
                    // Idle splits three ways: ◉ (cyan) = a pending operator
                    // QUESTION the orchestrator parked (metadata.operator_question);
                    // ● = the operator must act (fix-ready to review, or an
                    // explicit human decision — raw planning status `blocked`),
                    // age-tinted like the main sidebar's idle dot (afterglow /
                    // white / dim); ◇ (dim) = the orchestrator will advance it
                    // on its next fire. (A fourth state — ○ hollow yellow,
                    // dispatch pending — is a per-ISSUE sub-line below the row,
                    // not a row glyph: the operator unblocked an index issue and
                    // the orchestrator hasn't acked/dispatched it yet.)
                    SessionStatus::Idle => {
                        if question.is_some() {
                            ("\u{25c9}", Style::default().fg(theme::HEADER))
                        } else if self.session_needs_human(ts) {
                            let color = match idle_bucket {
                                Some(IdleAgeBucket::Afterglow) => theme::AFTERGLOW,
                                Some(IdleAgeBucket::Stale) => theme::DIM,
                                _ => theme::TEXT,
                            };
                            ("\u{25cf}", Style::default().fg(color))
                        } else {
                            ("\u{25c7}", Style::default().fg(theme::DIM))
                        }
                    }
                }
            };
            let (indicator, indicator_style) = if self.session_has_alert(&ts.uid, &ts.host_id) {
                self.alert_indicator()
            } else if self.owner_blocked_session(&ts.uid) {
                self.owner_indicator()
            } else {
                (indicator, indicator_style)
            };

            // depth 0 → 4 cells, depth 1 → 6, depth 2 (session nested under a
            // subtask) → 8 — each level indents 2 more before the label.
            let prefix_cells = 4 + (r.depth as usize) * 2;
            let stage = (r.depth >= 1).then(|| {
                let task = ts.task_id.as_deref().and_then(|tid| self.tasks.iter().find(|t| t.task_id.as_deref() == Some(tid)));
                crate::continuous_stage::ContinuousStage::resolve(
                    task.and_then(|t| t.metadata.as_ref()),
                    task.is_some_and(|t| matches!(t.api_status, TaskStatus::Done)),
                    task.is_some_and(|t| matches!(t.api_status, TaskStatus::Blocked)),
                )
            });
            let max_name = (inner.width as usize).saturating_sub(prefix_cells);
            let label = crate::planning::truncate_with_ellipsis(&ts.label, max_name);

            let mut spans = vec![Span::styled(
                format!(" {} ", indicator),
                indicator_style,
            )];
            if r.depth >= 1 {
                // Tree glyph for a nested row (subtask under orchestrator, or a
                // session under a subtask). Extra 2-space indent per level below
                // depth 1 so a depth-2 session sits under its subtask's agent.
                if r.depth >= 2 {
                    spans.push(Span::raw("  ".repeat((r.depth - 1) as usize)));
                }
                // LAST sibling at THIS depth gets the corner `└`, earlier ones
                // the tee `├`. Look past any DEEPER-nested rows to the next row
                // at depth <= mine: if it's shallower (or none) I'm the last
                // sibling; if it's the same depth another sibling follows.
                let is_last_child = rows[i + 1..]
                    .iter()
                    .find(|nx| nx.depth <= r.depth)
                    .map_or(true, |nx| nx.depth < r.depth);
                let glyph = if is_last_child {
                    "\u{2514} "
                } else {
                    "\u{251c} "
                };
                spans.push(Span::styled(
                    glyph,
                    Style::default().fg(theme::DIM),
                ));
            }
            // Focus takes precedence over lifecycle color, matching the main sidebar.
            let is_selected = self.cursor_column == SidebarColumn::Continuous
                && matches!(
                    &self.cursor,
                    Cursor::Session(cwi, csi) if *cwi == r.ws_idx && Some(*csi) == r.sess_idx
                );
            let label_style = if is_selected {
                Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)
            } else if let Some(stage) = stage {
                Style::default().fg(stage.color())
            } else if matches!(idle_bucket, Some(IdleAgeBucket::Stale))
                && !self.session_has_alert(&ts.uid, &ts.host_id)
                && !self.owner_blocked_session(&ts.uid)
                && !self.reconnecting_sessions.contains(&session_key(&ts.host_id, &ts.uid))
            {
                // Stale-idle rows fade like the main sidebar's — see the
                // matching branch in `draw_session_list`.
                Style::default().fg(theme::DIM)
            } else if r.depth == 0 {
                // Orchestrators (depth 0) get a slightly brighter label so the
                // parent/child split reads at a glance.
                Style::default().fg(theme::MUTED).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::MUTED)
            };
            spans.push(Span::styled(label, label_style));
            let item_style = if is_selected {
                Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            // P3 (Feature 1): render the parked question as a dim second line
            // under the orchestrator row so it's readable without attaching.
            let mut lines = vec![Line::from(spans)];
            if let Some(q) = &question {
                let qmax = (inner.width as usize).saturating_sub(prefix_cells + 2);
                let qtext = crate::planning::truncate_with_ellipsis(q, qmax);
                lines.push(Line::from(vec![
                    Span::raw(" ".repeat(prefix_cells)),
                    Span::styled(
                        format!("\u{21b3} {}", qtext),
                        Style::default().fg(theme::HEADER).add_modifier(Modifier::DIM),
                    ),
                ]));
            }
            // Dispatch-pending issues: one hollow-yellow ○ line each, under
            // the orchestrator row (same visual slot as the question line) —
            // approved-awaiting-dispatch is visible without attaching, and
            // distinct from ● (operator must act) / ◇ (orchestrator has it).
            for issue in &pending {
                let imax = (inner.width as usize).saturating_sub(prefix_cells + 2);
                let itext = crate::planning::truncate_with_ellipsis(
                    &format!(
                        "{} · dispatch pending ({})",
                        issue.issue_id, issue.directive_date
                    ),
                    imax,
                );
                lines.push(Line::from(vec![
                    Span::raw(" ".repeat(prefix_cells)),
                    Span::styled(
                        format!("\u{25cb} {}", itext),
                        Style::default().fg(theme::ATTN),
                    ),
                ]));
            }
            items.push(ListItem::new(lines).style(item_style));
        }
        let backtests = self.continuous_backtest_items();
        items.extend(self.backtest_list_items(&backtests, inner.width, spinner, now));
        if items.is_empty() {
            items.push(ListItem::new(Line::from(Span::styled(
                "  (no continuous tasks)",
                Style::default().fg(theme::DIM),
            ))));
        }
        let mut state = std::mem::take(&mut self.continuous_list_state);
        if self.cursor_column == SidebarColumn::Continuous {
            let selected = match &self.cursor {
                Cursor::Session(_, _) | Cursor::Workspace(_) => rows.iter().position(|r| r.cursor() == self.cursor),
                Cursor::Backtest(_) => self
                    .sidebar_cursor_index(&backtests)
                    .map(|index| rows.len() + index),
                _ => None,
            };
            state.select(selected);
        }
        frame.render_stateful_widget(List::new(items).highlight_style(Style::default()), rows_area, &mut state);
        self.continuous_list_state = state;
        self.continuous_page_rows = rows_area.height;
    }

    fn backtest_list_items(
        &self,
        visual: &[VisualItem],
        width: u16,
        spinner: &str,
        now: Instant,
    ) -> Vec<ListItem<'static>> {
        let mut items = Vec::new();
        for vi in visual {
            match vi {
                // Cloud-backtests group header. Selectable (Space/Enter
                // folds); always carries the per-state rollup so the
                // group is legible at a glance even collapsed.
                VisualItem::BacktestHeader => {
                    let is_selected =
                        matches!(&self.cursor, Cursor::Backtest(BacktestCursor::Group));
                    let arrow = if self.backtests_folded { "\u{25b8}" } else { "\u{25be}" };
                    let name_style = if is_selected {
                        Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme::MUTED).add_modifier(Modifier::BOLD)
                    };
                    let mut spans = vec![Span::styled(
                        format!(" {} backtests", arrow),
                        name_style,
                    )];
                    let count_of = |f: &dyn Fn(&BacktestState) -> bool| {
                        self.backtest_rows.iter().filter(|r| f(&r.state)).count()
                    };
                    let running =
                        count_of(&|s| matches!(s, BacktestState::Running { .. }));
                    let queued = count_of(&|s| matches!(s, BacktestState::Queued));
                    let done = count_of(&|s| matches!(s, BacktestState::Done));
                    let failed = count_of(&|s| matches!(s, BacktestState::Failed));
                    for (n, glyph, color) in [
                        (running, spinner, theme::OK),
                        (queued, "\u{00b7}", theme::DIM),
                        (done, "\u{2713}", theme::OK),
                        (failed, "\u{2717}", theme::ERROR),
                    ] {
                        if n > 0 {
                            spans.push(Span::styled(
                                format!(" {}{}", glyph, n),
                                Style::default().fg(color),
                            ));
                        }
                    }
                    items.push(ListItem::new(Line::from(spans)));
                }
                // Fleet row: one line for a set of runs sharing a label
                // stem. Shows the member rollup; `▸` until unfolded.
                VisualItem::BacktestFleet(stem) => {
                    let is_selected = matches!(
                        &self.cursor,
                        Cursor::Backtest(BacktestCursor::Fleet(s)) if s == stem
                    );
                    let unfolded = self.backtest_unfolded_fleets.contains(stem);
                    let arrow = if unfolded { "\u{25be}" } else { "\u{25b8}" };
                    let members: Vec<&BacktestRow> = self
                        .backtest_rows
                        .iter()
                        .filter(|r| fleet_stem(&r.label) == Some(stem.as_str()))
                        .collect();
                    let name_style = if is_selected {
                        Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme::MUTED)
                    };
                    let name = crate::planning::truncate_with_ellipsis(
                        stem,
                        (width as usize).saturating_sub(14),
                    );
                    let mut spans = vec![Span::styled(
                        format!("   {} {}", arrow, name),
                        name_style,
                    )];
                    let count_of = |f: &dyn Fn(&BacktestState) -> bool| {
                        members.iter().filter(|r| f(&r.state)).count()
                    };
                    for (n, glyph, color) in [
                        (
                            count_of(&|s| matches!(s, BacktestState::Running { .. })),
                            spinner,
                            theme::OK,
                        ),
                        (
                            count_of(&|s| matches!(s, BacktestState::Queued)),
                            "\u{00b7}",
                            theme::DIM,
                        ),
                        (
                            count_of(&|s| matches!(s, BacktestState::Done)),
                            "\u{2713}",
                            theme::OK,
                        ),
                        (
                            count_of(&|s| matches!(s, BacktestState::Failed)),
                            "\u{2717}",
                            theme::ERROR,
                        ),
                    ] {
                        if n > 0 {
                            spans.push(Span::styled(
                                format!(" {}{}", glyph, n),
                                Style::default().fg(color),
                            ));
                        }
                    }
                    items.push(ListItem::new(Line::from(spans)));
                }
                // One backtest run: state glyph + label (fleet members show
                // just their distinguishing suffix) + runtime + VM tag.
                VisualItem::BacktestRun { task_id, depth } => {
                    let Some(row) =
                        self.backtest_rows.iter().find(|r| &r.task_id == task_id)
                    else {
                        continue;
                    };
                    let is_selected = matches!(
                        &self.cursor,
                        Cursor::Backtest(BacktestCursor::Run(t)) if t == task_id
                    );
                    let (glyph, glyph_style) = match &row.state {
                        BacktestState::Running { .. } => {
                            (spinner, Style::default().fg(theme::OK))
                        }
                        BacktestState::Queued => {
                            ("\u{00b7}", Style::default().fg(theme::DIM))
                        }
                        BacktestState::Done => {
                            ("\u{2713}", Style::default().fg(theme::OK))
                        }
                        BacktestState::Failed => {
                            ("\u{2717}", Style::default().fg(theme::ERROR))
                        }
                    };
                    let display = if *depth > 0 {
                        row.label
                            .rsplit('-')
                            .next()
                            .unwrap_or(row.label.as_str())
                            .to_string()
                    } else {
                        row.label.clone()
                    };
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let mut tags = String::new();
                    if let Some(secs) = runtime_secs(row, now, now_ms) {
                        tags.push_str(&format!(" {}", fmt_runtime(secs)));
                    }
                    if let BacktestState::Running { vm: Some(vm) } = &row.state {
                        tags.push_str(&format!(" @{}", vm));
                    }
                    let indent = if *depth > 0 { "     " } else { "   " };
                    let max_name = (width as usize)
                        .saturating_sub(indent.len() + 2 + tags.chars().count());
                    let name =
                        crate::planning::truncate_with_ellipsis(&display, max_name);
                    let name_style = if is_selected {
                        Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme::MUTED)
                    };
                    let mut spans = vec![
                        Span::raw(indent.to_string()),
                        Span::styled(glyph.to_string(), glyph_style),
                        Span::raw(" "),
                        Span::styled(name, name_style),
                    ];
                    if !tags.is_empty() {
                        spans.push(Span::styled(tags, Style::default().fg(theme::DIM)));
                    }
                    items.push(ListItem::new(Line::from(spans)));
                }
                _ => {}
            }
        }
        items
    }

    pub(super) fn draw_session_list(&mut self, frame: &mut Frame, area: Rect) {
        let view_label = match self.sidebar_view {
            SidebarView::Status => " Sessions ",
            SidebarView::Team if self.org_live().is_some() => " Teams ",
            SidebarView::Task | SidebarView::Team => " Workspaces ",
        };
        let view_label = if let Some(filter) = self.sidebar_filter.as_deref() {
            format!("{} · /{}{} ", view_label.trim(), filter, if self.sidebar_filter_stale() { " · stale" } else { "" })
        } else {
            view_label.to_string()
        };

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::DIM))
            .title(Span::styled(
                view_label,
                Style::default().fg(theme::TEXT),
            ));

        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.height < 2 || inner.width < 4 {
            return;
        }

        let spinner = self.spinner_frame();
        // One clock sample for every row's idle-age bucket this frame.
        let now = Instant::now();
        let dim = Style::default().fg(theme::DIM);

        // Help text — two columns. Defined up here so `list_height` can size
        // itself around the help footer (otherwise the help overdraws the
        // bottom rows of the list and indicators vanish).
        let help_entries: Vec<(&str, &str)> = if self.keybinding_helper_visible { vec![
            ("A-/    filter", "A-?  helper"),
            ("A-j/k  nav", "A-D  done"),
            ("A-Space fold", "C-A-e workspace"),
            ("A-h/l  free", "A-x  delete"),
            ("A-a    attach", "A-v  view"),
            ("A-n    new ws", "A-r  refresh"),
            ("A-s    +session", "A-q  quit"),
            ("A-w    close sess", "A-y  history"),
            ("A-W    close ws", "A-U  resume wf"),
            ("A-e    settings", "F9   global"),
            ("A-H    hide", "A-z  catalog"),
            ("A-f    workflow", "A-t  planning"),
            ("A-o    stop wf", "A-C  dashboard"),
            ("A-c    free", "A-,  activity"),
            ("A-b    snapshot", "A-g  attention"),
            ("A-O    reopen ws", "A-F  fork task"),
            ("A-N    +section", "A-J/K sect order"),
            ("PgUp/Dn scroll", "A-u/d half page"),
            ("Spc    fold hdr", "F9   badges"),
            ("A-Ent  newline", "A-;  recent"),
            ("A-p    find", "A-i  info"),
            ("A-'    yank", "A-M  mouse"),
            ("F8     messages", "A-m  messages"),
        ] } else { Vec::new() };
        let helper_height = if self.keybinding_helper_visible {
            inner.height.saturating_sub(4).min(help_entries.len() as u16 + 1)
        } else {
            0
        };
        let help_rows = helper_height.saturating_sub(1) as usize;
        let help_entries = help_entries.into_iter().take(help_rows).collect::<Vec<_>>();
        let list_height = inner.height.saturating_sub(helper_height);

        // Task sub-view: the nested work tree (app/tree.rs) and its row
        // metadata, built once per frame. When the cursor has moved since
        // the last draw (a jump, spawn, fork, restore or event) and a fold,
        // folded section or filter hides its row, reveal it and rebuild.
        // A draw with the cursor unmoved never undoes Owner's own filter
        // or folds.
        let moved = self.last_drawn_cursor.as_ref() != Some(&self.cursor);
        self.last_drawn_cursor = Some(self.cursor.clone());
        let mut tree = self.tree_view().then(|| self.task_tree_shared());
        let mut visual = match &tree {
            Some(t) => self.filter_visual_items(t.items.clone()),
            None => self.visual_items(),
        };
        if moved && tree.is_some() && self.cursor_row_hidden(&visual) && self.reveal_cursor() {
            let t = self.task_tree_shared();
            visual = self.filter_visual_items(t.items.clone());
            tree = Some(t);
        }
        let tree = tree;
        let mut items: Vec<ListItem> = Vec::new();
        // A nested block renders inside its root block's section.
        let block_root = |wi: usize| tree.as_ref().and_then(|t| t.block_root.get(&wi).copied()).unwrap_or(wi);
        // The section a workspace's rows draw in (its root block's): the
        // tree resolved them once per build, so a frame only looks them up.
        let section_of =
            |wi: usize| tree.as_ref().and_then(|t| t.section_of.get(&wi)).map(String::as_str);
        // Workspaces rendered inside a section get one extra leading space
        // on every row (header, sessions, workflow headers) so the
        // grouping reads at a glance. Resolved once per
        // frame; empty when no sections exist (byte-identical pre-feature
        // rendering).
        let in_section: HashSet<usize> = if self.sections.is_empty() {
            HashSet::new()
        } else if tree.is_some() {
            visual
                .iter()
                .filter_map(|vi| match vi {
                    VisualItem::WorkspaceHeader(wi) => Some(*wi),
                    _ => None,
                })
                .filter(|wi| section_of(*wi).is_some())
                .collect()
        } else {
            let lookup = self.section_lookup();
            visual
                .iter()
                .filter_map(|vi| match vi {
                    VisualItem::WorkspaceHeader(wi) => Some(*wi),
                    _ => None,
                })
                .filter(|wi| self.section_of_workspace_in(&lookup, block_root(*wi)).is_some())
                .collect()
        };
        let indent = |wi: usize| -> &'static str {
            if in_section.contains(&wi) { " " } else { "" }
        };
        // The focused row's group: its node and everything under it.
        let focus = tree.as_ref().zip(self.cursor_node());
        let in_group = |vi: &VisualItem| -> bool {
            let Some((t, f)) = &focus else { return false };
            t.rows.get(vi).and_then(|r| r.node.as_ref()).is_some_and(|n| t.within(n, f))
        };
        // Tree rows start with the sidebar's left-edge cell: a narrow strip
        // there marks the focused group, clear of the row text (Owner,
        // 2026-10-21: it replaces the group tint and the ancestor bar). No
        // indent by depth: every block draws at the top-level indent, and
        // the strip and the level marks carry the hierarchy.
        let tree_prefix = |vi: &VisualItem, wi: usize| -> Vec<Span<'static>> {
            let edge = if in_group(vi) {
                Span::styled("\u{258f}", Style::default().fg(theme::TREE_FOCUS))
            } else {
                Span::raw(" ")
            };
            let row = tree.as_ref().and_then(|t| t.rows.get(vi));
            let depth = row.map_or(0, |r| r.cells.iter()
                .filter(|n| matches!(n, super::tree::Node::Workspace(_))).count());
            let section_pad = if let Some(section) = tree.as_ref().and_then(|t| t.row_sections.get(vi)) {
                if section.is_empty() { "" } else { " " }
            } else { indent(wi) };
            vec![edge, Span::raw(format!("{section_pad}{}", "  ".repeat(depth)))]
        };
        let fold_tail = |node: &super::tree::Node| -> String {
            let Some((n, running, idle, alerting)) = tree.as_ref().and_then(|t| t.folded.get(node)) else {
                return String::new();
            };
            let mut t = format!("  ({n})");
            if *alerting > 0 {
                t.push_str(&format!(" \u{2691}{alerting}"));
            }
            if *running > 0 {
                t.push_str(&format!(" \u{283f}{running}"));
            }
            if *idle > 0 {
                t.push_str(&format!(" \u{25cf}{idle}"));
            }
            t
        };
        // Leader marks: the lead of each task with subtasks, by level.
        // Leadership marks come from host-qualified org facts only. A task
        // tree without a live org snapshot has no marks.
        let marks: HashMap<String, &'static str> = HashMap::new();
        let org_marks = tree.as_ref().map(|t| &t.org_marks);
        let org_rows: HashSet<_> = tree.as_ref().into_iter().flat_map(|t| t.session_members.keys().copied()).collect();
        // Owner-led tasks (pinned, or standing in for a division root): their
        // workspace header carries the level's leader mark with Owner's ♔
        // beside it.
        let owner_led: HashMap<String, bool> = HashMap::new();
        let owner_mark = |task_id: &str| -> Option<Vec<Span<'static>>> {
            owner_led.get(task_id)?;
            let level = tree.as_ref().map_or(1, |t| t.org.level(task_id));
            Some(vec![
                Span::styled(super::tree::leader_glyph(level), Style::default().fg(theme::LEAD)),
                Span::styled(super::symbols::OWNER, super::symbols::owner_style()),
                Span::raw(" "),
            ])
        };

        let initiative_markers = self.planning.initiative_markers();
        let empty_sections = HashMap::new();
        let empty_boxed = HashSet::new();
        let section_backgrounds = self.sidebar_section_backgrounds(&visual, &section_of,
            tree.as_ref().map_or(&empty_sections, |t| &t.row_sections),
            tree.as_ref().map_or(&empty_boxed, |t| &t.boxed_rows));
        let filter_query = self.sidebar_filter.as_ref().filter(|_| self.sidebar_filter_dim).map(|q| q.to_lowercase());
        for (row_index, (vi, background)) in visual.iter().zip(section_backgrounds).enumerate() {
            let first_item = items.len();
            match vi {
                VisualItem::WorkspaceHeader(wi) => {
                    let ws = &self.workspaces[*wi];
                    let is_selected = match &self.cursor {
                        Cursor::Workspace(cwi) => cwi == wi,
                        _ => false,
                    };

                    let host_tag = super::symbols::host_tag(&ws.host_id);

                    // Reserve room for the tags so the name truncates before
                    // them (the pin glyph 📌 is double-width + a space).
                    // A member session blocked on Owner marks the header too.
                    let ws_owner_blocked = ws
                        .sessions
                        .iter()
                        .any(|s| self.owner_blocked_session(&s.uid));
                    // Task sub-view: the header stands for the workspace's
                    // task — a fold glyph when blocks nest under it, the
                    // folded rollup, Owner's lead mark and the initiative
                    // marker of its (first) root task.
                    let node = super::tree::Node::Workspace(*wi);
                    let root_task = tree
                        .as_ref()
                        .and_then(|t| t.roots.get(wi))
                        .and_then(|r| r.first())
                        .cloned();
                    let fold_glyph = match &tree {
                        Some(t) if t.foldable.contains(wi) => {
                            if self.tree_folded(&node) { "\u{25b8} " } else { "\u{25be} " }
                        }
                        _ => "",
                    };
                    let tail = fold_tail(&node);
                    let owner = if ws.sessions.iter().enumerate().any(|(si, _)| org_rows.contains(&(*wi, si))) {
                        None
                    } else {
                        root_task.as_deref().and_then(|t| owner_mark(t))
                    };
                    let initiative_marker = root_task
                        .as_deref()
                        .map_or("", |t| initiative_markers.get(t).copied().unwrap_or(""));
                    let max_name = (inner.width as usize)
                        .saturating_sub(2)
                        .saturating_sub(host_tag.chars().count())
                        .saturating_sub(if ws.pinned { 3 } else { 0 })
                        .saturating_sub(if ws_owner_blocked { 8 } else { 0 })
                        .saturating_sub(fold_glyph.chars().count())
                        .saturating_sub(tail.chars().count())
                        .saturating_sub(initiative_marker.chars().count())
                        .saturating_sub(owner.as_ref().map_or(0, |o| o.len()));
                    // Char-boundary-safe truncation — a raw `&ws.name[..n]` byte
                    // slice panics when the cut lands inside a multibyte char
                    // (e.g. '≤' in a workspace name). Matches the session/task
                    // name truncation sites below.
                    let name = crate::planning::truncate_with_ellipsis(&ws.name, max_name);

                    let mut header_spans = tree_prefix(vi, *wi);
                    header_spans.push(Span::raw(fold_glyph));
                    header_spans.extend(owner.into_iter().flatten());
                    if ws_owner_blocked {
                        let (glyph, style) = self.owner_indicator();
                        header_spans.push(Span::styled(format!("{glyph} "), style));
                    }
                    if ws.pinned {
                        header_spans.push(Span::raw("\u{1f4cc} "));
                    }
                    header_spans.push(Span::raw(initiative_marker));
                    header_spans.push(Span::raw(name));
                    if tree.as_ref().is_some_and(|t| t.unresolved_anchors.contains(wi)) {
                        header_spans.push(Span::styled(" · choose display anchor", Style::default().fg(theme::ATTN)));
                    }
                    if ws_owner_blocked {
                        header_spans.push(super::owner_blocked::owner_tag());
                    }
                    if !host_tag.is_empty() {
                        header_spans.push(Span::styled(host_tag, Style::default().fg(theme::DIM)));
                    }
                    if !tail.is_empty() {
                        header_spans.push(Span::styled(tail, Style::default().fg(theme::DIM)));
                    }
                    if tree.as_ref().is_some_and(|t| t.boxed_rows.contains(vi)) {
                        header_spans.insert(0, Span::styled("│ ", Style::default().fg(theme::HEADER)));
                        header_spans.push(Span::styled(" │", Style::default().fg(theme::HEADER)));
                    }
                    let header_line = Line::from(header_spans);

                    // The user accent tints unselected rows; selection keeps
                    // the White+BOLD highlight so the cursor stays obvious.
                    // A workspace without its own colour takes the legacy
                    // colour of its task (set on the old task subheader),
                    // read from the cached tree, not a per-frame task scan.
                    let ws_accent = ws
                        .color
                        .as_deref()
                        .or_else(|| {
                            tree.as_ref()
                                .and_then(|t| t.roots.get(wi))?
                                .iter()
                                .find_map(|t| self.task_colors.get(t.as_str()).map(String::as_str))
                        })
                        .and_then(theme::user_color);
                    let filter_dim = self.sidebar_filter_dim
                        && self.sidebar_filter.is_some()
                        && matches!(self.sidebar_view, SidebarView::Task | SidebarView::Team)
                        && !self.visual_item_matches(vi, filter_query.as_deref().unwrap_or(""));
                    let base_style = if filter_dim {
                        let style = Style::default().fg(theme::DIM);
                        if is_selected { style.add_modifier(Modifier::BOLD) } else { style }
                    } else if is_selected {
                        Style::default()
                            .fg(theme::TEXT)
                            .add_modifier(Modifier::BOLD)
                    } else if let Some(c) = ws_accent {
                        Style::default().fg(c)
                    } else {
                        Style::default().fg(theme::MUTED)
                    };

                    let mut lines = vec![header_line];
                    if tree.as_ref().is_some_and(|t| t.boxed_last.contains(vi)) {
                        lines.push(Line::from(Span::styled(continuous_team_box_footer(), Style::default().fg(theme::HEADER))));
                    }
                    items.push(ListItem::new(lines).style(base_style));
                }
                VisualItem::Session(wi, si) | VisualItem::ContinuousTeamSession(wi, si) => {
                    let boxed = matches!(vi, VisualItem::ContinuousTeamSession(..));
                    let ws = &self.workspaces[*wi];
                    let ts = &ws.sessions[*si];
                    let is_selected = match &self.cursor {
                        Cursor::Session(cwi, csi) => cwi == wi && csi == si,
                        _ => false,
                    };

                    // Find enclosing workflow run, if any — controls vertical-line
                    // prefix for visual grouping in task view.
                    let in_active_workflow = ts
                        .workflow_run_id
                        .as_deref()
                        .is_some_and(|id| self.workflow_runs.iter().any(|r| r.run_id == id));

                    // Idle-age bucket — colors the idle dot (afterglow /
                    // settled / stale) and, when stale, dims the whole row.
                    let idle_bucket = self.display_idle_bucket(ts, now);

                    let (indicator, indicator_style) = if self
                        .reconnecting_sessions
                        .contains(&session_key(&ts.host_id, &ts.uid))
                    {
                        // Remote auto-reconnect: this session's attach
                        // I/O stream died (tunnel dropped) but its
                        // daemon-side PTY keeps running. The `⟳` marks
                        // it reconnecting; the slot stays put and
                        // rebinds when connectivity returns. Shown even
                        // for hidden sessions — a stuck stream is worth
                        // surfacing.
                        ("\u{27f3}", Style::default().fg(theme::ATTN))
                    } else if ts.session_type == "bash" {
                        super::symbols::engine("bash")
                    } else if ts.hidden {
                        (" ", Style::default())
                    } else if let Some(engine) = self.agent_indicator(ts) {
                        // Engine-reported state the PTY cannot express:
                        // ◐ background work, ? waiting on a human,
                        // ✗ errored, · unknown (never shown as idle).
                        engine
                    } else {
                        match if self.display_running(ts) { SessionStatus::Running } else { SessionStatus::Idle } {
                            SessionStatus::Running => {
                                (spinner, Style::default().fg(theme::OK))
                            }
                            SessionStatus::Idle => {
                                // Dot color by idle age: warm afterglow for
                                // "just went idle — probably wants you",
                                // plain white while settled, dim once stale.
                                let color = match idle_bucket {
                                    Some(IdleAgeBucket::Afterglow) => theme::AFTERGLOW,
                                    Some(IdleAgeBucket::Stale) => theme::DIM,
                                    _ => theme::TEXT,
                                };
                                ("\u{25cf}", Style::default().fg(color))
                            }
                        }
                    };
                    // notify_user attention animation: while an alert is
                    // pending, the rainbow-heartbeat bead takes over the icon
                    // cell entirely (overriding even a hidden session's blank)
                    // — the whole point is to grab the eye regardless of status.
                    // Below a pending alert: work blocked on an Owner decision.
                    let owner_blocked = self.owner_blocked_session(&ts.uid);
                    let revive_failed = self.revive_failed.contains_key(&session_key(&ts.host_id, &ts.uid));
                    let (indicator, indicator_style) = if self.session_has_alert(&ts.uid, &ts.host_id) {
                        self.alert_indicator()
                    } else if revive_failed {
                        ("\u{2717}", Style::default().fg(theme::ERROR).add_modifier(Modifier::BOLD))
                    } else if owner_blocked {
                        self.owner_indicator()
                    } else {
                        (indicator, indicator_style)
                    };

                    // Role badge for workflow-participant sessions, e.g.
                    // "[worker] " / "[reviewer] " / "[manager] ". Phase 6
                    // widened the sidebar so the full role name fits;
                    // single-char tags like "[W]" were too cryptic at a
                    // glance once feedback workflows became routine.
                    let wf_badge: Option<(String, Style)> =
                        if let (Some(run_id), Some(role)) =
                            (ts.workflow_run_id.as_deref(), ts.workflow_role.as_deref())
                        {
                            let active = self
                                .workflow_runs
                                .iter()
                                .any(|r| r.run_id == run_id && r.active_role.as_deref() == Some(role));
                            let style = if active {
                                Style::default().fg(theme::ATTN)
                            } else {
                                Style::default().fg(theme::HEADER)
                            };
                            Some((format!("[{}] ", role), style))
                        } else {
                            None
                        };

                    let display = match self.sidebar_view {
                        SidebarView::Status => {
                            let max_name =
                                (inner.width as usize).saturating_sub(8);
                            let full = format!("{} / {}", ws.name, ts.label);
                            crate::planning::truncate_with_ellipsis(&full, max_name)
                        }
                        SidebarView::Team if tree.is_none() => format!("      {}", ts.label),
                        SidebarView::Task | SidebarView::Team => {
                            // Sessions sit directly under their workspace
                            // (2 spaces); a workflow participant goes one
                            // tier deeper, under its workflow header.
                            let in_active_wf = ts
                                .workflow_run_id
                                .as_deref()
                                .is_some_and(|id| {
                                    self.workflow_runs.iter().any(|r| r.run_id == id)
                                });
                            let pad = if in_active_wf { "    " } else { "  " };
                            format!("{pad}{}", ts.label)
                        }
                    };

                    let mut spans = if tree.is_some() {
                        let mut spans = tree_prefix(vi, *wi);
                        spans.push(Span::styled(format!("{} ", indicator), indicator_style));
                        spans
                    } else {
                        vec![
                            Span::raw(indent(*wi)),
                            Span::styled(format!(" {} ", indicator), indicator_style),
                        ]
                    };
                    // The lead of a task with subtasks carries its level's
                    // leader mark in front of its label (app/tree.rs).
                    let mark = if org_rows.contains(&(*wi, *si)) {
                        org_marks.and_then(|m| m.get(&(*wi, *si))).copied()
                    } else {
                        marks.get(&ts.uid).copied()
                    };
                    let (display, lead_mark) = match (mark, display.find(|c: char| c != ' ')) {
                        (Some(g), Some(at)) => (display[at..].to_string(), Some((display[..at].to_string(), g))),
                        _ => (display, None),
                    };
                    // Vertical line prefix for sessions inside a workflow group
                    // (only in task view where grouping makes sense visually).
                    if in_active_workflow && self.tree_view() {
                        spans.push(Span::styled(
                            "\u{2502} ",
                            Style::default().fg(theme::DIM),
                        ));
                    }
                    if let Some((badge, style)) = wf_badge {
                        spans.push(Span::styled(badge, style));
                    }
                    if let Some((pad, glyph)) = lead_mark {
                        spans.push(Span::raw(pad));
                        let style = if glyph == super::symbols::OWNER { super::symbols::owner_style() }
                            else { Style::default().fg(theme::LEAD) };
                        spans.push(Span::styled(format!("{glyph} "), style));
                    }
                    let mut tail: Vec<Span> = Vec::new();
                    if let Some(team) = tree.as_ref().and_then(|t| t.team_labels.get(vi)) {
                        tail.push(Span::styled(format!(" · {team}"), Style::default().fg(theme::DIM)));
                    }
                    if owner_blocked {
                        tail.push(super::owner_blocked::owner_tag());
                    }
                    if revive_failed {
                        tail.push(Span::styled(
                            " revive failed",
                            Style::default().fg(theme::ERROR).add_modifier(Modifier::BOLD),
                        ));
                    } else if let Some(note) = super::model::exit_note(ts.preserved_last_exit.as_ref()) {
                        tail.push(Span::styled(format!(" {note}"), Style::default().fg(theme::DIM)));
                    }
                    if self.sidebar_view == SidebarView::Status {
                        let tag = super::symbols::host_tag(&ts.host_id);
                        if !tag.is_empty() {
                            tail.push(Span::styled(tag, Style::default().fg(theme::DIM)));
                        }
                    }
                    // Live activity badge (agent_state.rs), right-aligned,
                    // at most BADGE_MAX cells. The name has priority: a row
                    // too narrow for both drops the badge, never cuts the
                    // name for it. Rows that already carry a status
                    // (hidden, owner-blocked, revive failed) show none.
                    let width = |v: &[Span]| v.iter().map(|s| s.width()).sum::<usize>();
                    let room = (inner.width as usize).saturating_sub(width(&spans) + width(&tail));
                    let label_w = display.chars().count();
                    let badge = (!ts.hidden && !owner_blocked && !revive_failed)
                        .then(|| self.row_badge(ts))
                        .flatten()
                        .filter(|b| super::agent_state::badge_fits(room, label_w, b));
                    spans.push(Span::raw(display));
                    spans.extend(tail);
                    if let Some(b) = badge {
                        let pad = room - label_w - super::agent_state::badge_width(&b);
                        spans.push(Span::raw(" ".repeat(pad)));
                        spans.extend(super::agent_state::badge_spans(&b));
                    }
                    if boxed {
                        spans.insert(0, Span::styled("│ ", Style::default().fg(theme::HEADER)));
                        spans.push(Span::styled(" │", Style::default().fg(theme::HEADER)));
                    }
                    let line = Line::from(spans);

                    // Session accent falls back to the workspace accent so a
                    // colored workspace tints its whole group; selection keeps
                    // the White+BOLD highlight.
                    let accent = ts
                        .color
                        .as_deref()
                        .or(ws.color.as_deref())
                        .and_then(theme::user_color);
                    let filter_dim = self.sidebar_filter_dim
                        && self.sidebar_filter.is_some()
                        && matches!(self.sidebar_view, SidebarView::Task | SidebarView::Team)
                        && !self.visual_item_matches(vi, filter_query.as_deref().unwrap_or(""));
                    let base_style = if filter_dim {
                        let style = Style::default().fg(theme::DIM);
                        if is_selected { style.add_modifier(Modifier::BOLD) } else { style }
                    } else if is_selected {
                        Style::default()
                            .fg(theme::TEXT)
                            .add_modifier(Modifier::BOLD)
                    } else if matches!(idle_bucket, Some(IdleAgeBucket::Stale))
                        && !self.session_has_alert(&ts.uid, &ts.host_id)
                        && !owner_blocked
                        && !self.reconnecting_sessions.contains(&session_key(&ts.host_id, &ts.uid))
                    {
                        // Stale-idle rows (idle > 30 min) fade out label and
                        // all — they're background noise; a pending alert or
                        // an in-flight reconnect still gets full styling, and
                        // the selection branch above keeps the cursor legible.
                        // A user accent fades instead of turning grey.
                        Style::default().fg(accent.map_or(theme::DIM, theme::faded))
                    } else if let Some(c) = accent {
                        Style::default().fg(c)
                    } else {
                        Style::default().fg(theme::MUTED)
                    };
                    let mut lines = vec![line];
                    if boxed {
                        let ends_box = tree.as_ref().filter(|t| t.boxed_rows.contains(vi))
                            .map_or_else(|| !matches!(visual.get(row_index + 1), Some(VisualItem::ContinuousTeamSession(..))),
                                |t| t.boxed_last.contains(vi));
                        if ends_box {
                            lines.push(Line::from(Span::styled(continuous_team_box_footer(), Style::default().fg(theme::HEADER))));
                        }
                    }
                    items.push(ListItem::new(lines).style(base_style));
                }
                VisualItem::Separator | VisualItem::SectionEnd => {
                    let (glyph, style) = if matches!(vi, VisualItem::SectionEnd) {
                        ("\u{2501}", Style::default().fg(theme::SECTION_BOUNDARY).add_modifier(Modifier::BOLD))
                    } else {
                        ("\u{2500}", dim)
                    };
                    let sep_line = Line::from(Span::styled(
                        format!(
                            " {}",
                            glyph
                                .repeat(
                                    inner.width.saturating_sub(2) as usize
                                )
                        ),
                        style,
                    ));
                    items.push(ListItem::new(sep_line));
                }
                VisualItem::WorkflowHeader { ws_idx, run_id } => {
                    let ws = &self.workspaces[*ws_idx];
                    let run = self.workflow_runs.iter().find(|r| &r.run_id == run_id);
                    let (agg_indicator, agg_style) = match run {
                        Some(r) => aggregate_indicator(r, ws, spinner),
                        None => ("\u{25cf}", Style::default().fg(theme::DIM)),
                    };
                    // If any participant of this workflow has a pending alert,
                    // blink the group header too (the participant rows blink
                    // individually, but the header keeps the signal visible
                    // when the group reads as one unit).
                    let agg_alerting = ws.sessions.iter().any(|ts| {
                        ts.workflow_run_id.as_deref() == Some(run_id.as_str())
                            && self.session_has_alert(&ts.uid, &ts.host_id)
                    });
                    let (agg_indicator, agg_style) = if agg_alerting {
                        self.alert_indicator()
                    } else {
                        (agg_indicator, agg_style)
                    };
                    let name = run
                        .map(|r| r.workflow_name.clone())
                        .unwrap_or_else(|| "workflow".into());
                    let paused_suffix = run
                        .map(|r| match r.status {
                            workflow::RunStatus::Paused => " (paused)",
                            workflow::RunStatus::Done => " (done)",
                            _ => "",
                        })
                        .unwrap_or("");
                    let mut lead_in = if tree.is_some() {
                        let mut spans = tree_prefix(vi, *ws_idx);
                        spans.push(Span::styled(format!("{} ", agg_indicator), agg_style));
                        spans
                    } else {
                        vec![Span::raw(indent(*ws_idx)), Span::styled(format!(" {} ", agg_indicator), agg_style)]
                    };
                    let line = Line::from({
                        lead_in.push(Span::styled(
                            format!("\u{256d}\u{2500} {}{}", name, paused_suffix),
                            Style::default().fg(theme::HEADER),
                        ));
                        if tree.as_ref().is_some_and(|t| t.boxed_rows.contains(vi)) {
                            lead_in.insert(0, Span::styled("│ ", Style::default().fg(theme::HEADER)));
                            lead_in.push(Span::styled(" │", Style::default().fg(theme::HEADER)));
                        }
                        lead_in
                    });
                    items.push(ListItem::new(line));
                }
                // Division header: `▾ ◆ Name`, `▸ ◆ Name (n) ⠿r ●i` folded,
                // in the initiative's colour (else HEADER), bold.
                VisualItem::DivisionHeader(key) => {
                    let is_selected = matches!(&self.cursor, Cursor::Division(cid) if cid == key);
                    let id = &key.id;
                    let division = tree.as_ref().and_then(|t| t.divisions.get(id)).cloned();
                    let node = super::tree::Node::Division(key.clone());
                    let glyph = if self.tree_folded(&node) { "\u{25b8}" } else { "\u{25be}" };
                    let tail = fold_tail(&node);
                    let prefix = tree_prefix(vi, usize::MAX);
                    // Led by Owner when its root task is.
                    let owner = self.planning.division_root(id).and_then(|root| owner_mark(&root));
                    let max_name = (inner.width as usize)
                        .saturating_sub(5 + tail.chars().count() + owner.as_ref().map_or(0, |o| o.len()));
                    let name = division.as_ref().map_or_else(|| "division".to_string(), |d| d.name.clone());
                    let name = crate::planning::truncate_with_ellipsis(&name, max_name);
                    let accent = division.as_ref().and_then(|d| d.color.as_deref()).and_then(theme::user_color);
                    let filter_dim = filter_query.as_deref().is_some_and(|q| !self.visual_item_matches(vi, q));
                    let base_style = if filter_dim {
                        Style::default().fg(theme::DIM).add_modifier(Modifier::BOLD)
                    } else if is_selected {
                        Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(accent.unwrap_or(theme::HEADER)).add_modifier(Modifier::BOLD)
                    };
                    let mut spans = prefix;
                    spans.push(Span::raw(format!("{glyph} \u{25c6} ")));
                    spans.extend(owner.into_iter().flatten());
                    spans.push(Span::raw(name));
                    spans.push(Span::styled(tail, Style::default().fg(theme::DIM)));
                    items.push(ListItem::new(Line::from(spans)).style(base_style));
                }
                // Sidebar section header: `▾ Name` unfolded, `▸ Name (n)`
                // with a running/idle rollup when folded. Colored by the
                // section's accent (else HEADER); selection keeps White+BOLD.
                VisualItem::SectionHeader(id) => {
                    let is_selected = matches!(&self.cursor, Cursor::Section(cid) if cid == id);
                    let Some(sec) = self.section_by_id(id) else {
                        continue;
                    };
                    let (n, running, idle) = match &tree {
                        Some(t) => self.section_rollup_in(id, t),
                        None => self.section_rollup(id),
                    };
                    let glyph = if sec.folded { "\u{25b8}" } else { "\u{25be}" };
                    let tail = if sec.folded {
                        let mut t = format!("  ({})", n);
                        if running > 0 {
                            t.push_str(&format!(" \u{283f}{}", running));
                        }
                        if idle > 0 {
                            t.push_str(&format!(" \u{25cf}{}", idle));
                        }
                        t
                    } else {
                        String::new()
                    };
                    let max_name = (inner.width as usize)
                        .saturating_sub(3)
                        .saturating_sub(tail.chars().count());
                    let name = crate::planning::truncate_with_ellipsis(&sec.name, max_name);
                    let accent = sec.color.as_deref().and_then(theme::user_color);
                    let filter_dim = filter_query.as_deref().is_some_and(|q| !self.visual_item_matches(vi, q));
                    let base_style = if filter_dim {
                        Style::default().fg(theme::DIM).add_modifier(Modifier::BOLD)
                    } else if is_selected {
                        Style::default()
                            .fg(theme::TEXT)
                            .add_modifier(Modifier::BOLD)
                    } else if let Some(c) = accent {
                        Style::default().fg(c).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme::HEADER).add_modifier(Modifier::BOLD)
                    };
                    let line = Line::from(vec![
                        Span::raw(format!("{} {}", glyph, name)),
                        Span::styled(tail, Style::default().fg(theme::DIM)),
                    ]);
                    items.push(ListItem::new(line).style(base_style));
                }
                // Continuous count spans all visible hosts.
                VisualItem::ContinuousHeader => {
                    let count = self
                        .workspaces
                        .iter()
                        .enumerate()
                        .filter(|(wi, ws)| !ws.is_closed && !self.is_past_workspace(*wi))
                        .flat_map(|(_, ws)| ws.sessions.iter())
                        .filter(|ts| ts.continuous_task_id.is_some())
                        .count();
                    let line = Line::from(vec![Span::styled(
                        format!("  continuous ({})", count),
                        Style::default()
                            .fg(theme::DIM)
                            .add_modifier(Modifier::BOLD),
                    )]);
                    items.push(ListItem::new(line));
                }
                VisualItem::ContinuousTeamHeader(team_id) => {
                    let (name, marker) = self.org_live().and_then(|snap| snap.team(team_id)).map(|t| (t.name.clone(), t.continuous.clone())).unwrap_or_else(|| (team_id.clone(), None));
                    let header = marker.as_ref().map(|m| continuous_team_header(&name, m, super::board::now_unix() as f64)).unwrap_or_else(|| format!("⟳ {name} · blocked"));
                    let line = continuous_team_box_header(&header);
                    items.push(ListItem::new(Line::from(Span::styled(line, Style::default().fg(theme::HEADER).add_modifier(Modifier::BOLD)))));
                }
                VisualItem::OrgHeader { key, depth } => {
                    let dimmed = filter_query.as_deref().is_some_and(|q| !self.visual_item_matches(vi, q));
                    if let Some((t, label)) = tree.as_ref().and_then(|t| t.org_labels.get(key).map(|label| (t, label))) {
                        let glyph = if key.starts_with("sidebar:team:") {
                            if self.folded_org.contains(key) { "▸ ◆ " } else { "▾ ◆ " }
                        } else { "" };
                        let mut spans = tree_prefix(vi, usize::MAX);
                        spans.push(Span::styled(format!("{glyph}{label}"), Style::default().fg(theme::HEADER)));
                        if let Some(team) = t.team_labels.get(vi) { spans.push(Span::styled(format!(" · {team}"), Style::default().fg(theme::DIM))); }
                        if t.boxed_rows.contains(vi) {
                            spans.insert(0, Span::styled("│ ", Style::default().fg(theme::HEADER)));
                            spans.push(Span::styled(" │", Style::default().fg(theme::HEADER)));
                        }
                        if dimmed { for span in &mut spans { span.style = span.style.fg(theme::DIM); } }
                        let mut lines = vec![Line::from(spans)];
                        if t.boxed_last.contains(vi) { lines.push(Line::from(Span::styled(continuous_team_box_footer(), Style::default().fg(theme::HEADER)))); }
                        let style = if matches!(&self.cursor, Cursor::Org(selected) if selected == key) {
                            Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)
                        } else { Style::default() };
                        items.push(ListItem::new(lines).style(style));
                    } else {
                        let mut line = self.org_header_line(key, *depth, inner.width as usize);
                        if dimmed { line.style = line.style.fg(theme::DIM); for span in &mut line.spans { span.style = span.style.fg(theme::DIM); } }
                        items.push(ListItem::new(line));
                    }
                }
                VisualItem::BacktestHeader
                | VisualItem::BacktestFleet(_)
                | VisualItem::BacktestRun { .. } => {}

            }
            // Apply the surface to the whole row, including trailing cells,
            // while retaining foreground/status colors and selection emphasis.
            if let Some(bg) = background {
                use ratatui::style::Stylize;
                for item in &mut items[first_item..] {
                    *item = item.clone().bg(bg);
                }
            }
        }

        // Backtests used to be drawn in the retired continuous pane. Keep
        // them visible in the single sidebar with the existing renderer.
        let backtests: Vec<VisualItem> = visual
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    VisualItem::BacktestHeader
                        | VisualItem::BacktestFleet(_)
                        | VisualItem::BacktestRun { .. }
                )
            })
            .cloned()
            .collect();
        if !backtests.is_empty() {
            items.extend(self.backtest_list_items(&backtests, inner.width, spinner, now));
        }

        let mut state = std::mem::take(&mut self.sidebar_list_state);
        if self.cursor_column == SidebarColumn::Main {
            state.select(self.sidebar_cursor_index(&visual));
        }
        frame.render_stateful_widget(
            List::new(items).highlight_style(Style::default()),
            Rect { x: inner.x, y: inner.y, width: inner.width, height: list_height },
            &mut state,
        );
        self.sidebar_list_state = state;
        self.sidebar_page_rows = list_height;

        if helper_height > 0 {
            let help_y = inner.y + inner.height.saturating_sub(helper_height);
            let help_area = Rect { x: inner.x, y: help_y, width: inner.width, height: helper_height };
            let sep = Line::from(Span::styled("\u{2500}".repeat(inner.width as usize), dim));
            let col = inner.width / 2;
            let mut lines = vec![sep];
            for (left, right) in &help_entries {
                let left_padded = format!("{:<w$}", left, w = col as usize);
                lines.push(Line::from(vec![Span::styled(left_padded, dim), Span::styled(*right, dim)]));
            }
            frame.render_widget(Paragraph::new(lines), help_area);
        }
    }

    /// Phase 6: render the activity-feed strip (Alt-, toggle). Shows the
    /// last few `ActivityEntry`s from `self.activity_log` formatted as
    /// `HH:MM:SS  caller → summary`. The strip is bordered so it's
    /// visually distinct from the main content and the status bar.
    fn draw_activity_feed(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(theme::DIM))
            .title(Span::styled(
                " Activity (Alt-, to hide) ",
                Style::default().fg(theme::TEXT),
            ));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height == 0 || inner.width < 8 {
            return;
        }

        // Render the most recent N entries (where N is the inner height),
        // bottom-anchored so the newest entry is closest to the status bar
        // and older entries scroll upward as new ones arrive.
        let take = inner.height as usize;
        let start = self.activity_log.len().saturating_sub(take);
        let mut lines: Vec<Line> = Vec::with_capacity(take);
        for entry in self.activity_log.iter().skip(start) {
            let ts_str = format_utc_hms(entry.ts);
            // Caller column padded to a stable width so summary text
            // aligns across entries even when caller names differ.
            let caller_col_width = 10;
            let caller_padded = if entry.caller_label.chars().count() >= caller_col_width {
                entry.caller_label.chars().take(caller_col_width).collect::<String>()
            } else {
                let pad = caller_col_width - entry.caller_label.chars().count();
                format!("{}{}", entry.caller_label, " ".repeat(pad))
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{} ", ts_str),
                    Style::default().fg(theme::DIM),
                ),
                Span::styled(caller_padded, Style::default().fg(theme::HEADER)),
                Span::raw(" → "),
                Span::raw(entry.summary.clone()),
            ]));
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_status_bar(&self, frame: &mut Frame, area: Rect) {
        // Degraded-mode banner. When this TUI doesn't own the control
        // socket it has NO MCP/agent control plane — `start_session`,
        // `send_input`, `start_workflow` etc. all route to whichever
        // instance does own it (or fail). That used to surface only as a
        // line in cm-tui.log; make it impossible to miss by taking over the
        // status bar with a red banner naming the PID to kill. Self-clears
        // once `maybe_rebind_control_socket` reclaims the socket.
        if !self.control_bound {
            let msg = match self.control_conflict_pid {
                Some(pid) => format!(
                    " \u{26a0} NO CONTROL PLANE — tui.sock held by another TUI (PID {pid}); \
                     MCP/agent control won't reach here. Run `kill {pid}`, then restart this TUI. ",
                ),
                None => " \u{26a0} NO CONTROL PLANE — tui.sock held by another instance; \
                     MCP/agent control won't reach here. Quit the other TUI, then restart this one. "
                    .to_string(),
            };
            // Truncate to the bar width, then pad so the red field spans it.
            let mut text: String = msg.chars().take(area.width as usize).collect();
            let used = text.chars().count() as u16;
            if used < area.width {
                text.push_str(&" ".repeat((area.width - used) as usize));
            }
            let line = Line::from(Span::styled(
                text,
                Style::default()
                    .fg(theme::TEXT)
                    .bg(theme::ERROR)
                    .add_modifier(Modifier::BOLD),
            ));
            frame.render_widget(Paragraph::new(line), area);
            return;
        }

        // One pass, each task's workspace found by id (a `task_status`
        // per task scanned every workspace, every frame).
        let mut by_id: HashMap<&str, &Workspace> = HashMap::new();
        for w in &self.workspaces {
            by_id.entry(w.id.as_str()).or_insert(w);
        }
        let (mut running, mut blocked, mut backlog) = (0, 0, 0);
        for t in &self.tasks {
            let ws = t.workspace_id.as_deref().and_then(|id| by_id.get(id).copied());
            match Self::task_status_in(t, ws) {
                TaskStatus::Running => running += 1,
                TaskStatus::Blocked => blocked += 1,
                TaskStatus::Backlog => backlog += 1,
                TaskStatus::Done => {}
            }
        }

        let conn_indicator = if self.connected { "\u{25cf}" } else { "\u{25cb}" };
        let conn_color = if self.connected {
            theme::OK
        } else {
            theme::ERROR
        };

        let center = if let Some((ref msg, when)) = self.status_msg {
            if when.elapsed().as_secs() < 3 {
                msg.clone()
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        // A workspace (Task sub-view) or division header is a tree row: say
        // so, since keys typed there reach no terminal.
        let center = if center.is_empty()
            && self.view_mode == ViewMode::Sessions
            && (matches!(self.cursor, Cursor::Division(_) | Cursor::Org(_))
                || (matches!(self.cursor, Cursor::Workspace(_)) && self.workspace_header_is_tree_row()))
        {
            "Space/Enter fold \u{00b7} headers don't send keys to a terminal".to_string()
        } else {
            center
        };
        let focused_session = self.view_mode == ViewMode::Sessions
            && matches!(self.cursor, Cursor::Session(wi, si)
                if self.workspaces.get(wi).and_then(|ws| ws.sessions.get(si)).is_some());
        let center = if focused_session {
            if center.is_empty() { "C-A-e workspace".to_string() }
            else { format!("C-A-e workspace · {center}") }
        } else { center };

        let mouse_off = !self.mouse_capture_enabled;
        let mouse_indicator = if mouse_off { " [mouse off] " } else { "" };

        // Session-state rollup, e.g. `⠹2 ●1 ⚑1`: running / idle-awaiting /
        // pending-alert counts across every open workspace (continuous
        // sessions included, exited sessions excluded). Zero-count clusters
        // are omitted. The idle dot borrows the afterglow tint when any
        // session just went idle; the alert flag is steady ATTN (the
        // sidebar bead does the animating).
        let mut n_running = 0usize;
        let mut n_idle = 0usize;
        let mut n_alert = 0usize;
        let mut n_waiting = 0usize;
        let mut n_errored = 0usize;
        let mut any_afterglow = false;
        let now = Instant::now();
        for ws in self.workspaces.iter().filter(|w| !w.is_closed) {
            for ts in &ws.sessions {
                if self.session_has_alert(&ts.uid, &ts.host_id) {
                    // An alerting session counts ONLY as an alert — it's
                    // already asking for a human, whatever its status.
                    n_alert += 1;
                    continue;
                }
                if ts.session.exited || ts.session_type == "bash" {
                    continue;
                }
                // Engine-reported state wins; waiting-on-human and errored
                // get their own clusters, background work counts as running.
                match self.agent_activity(ts) {
                    Some(super::agent_state::Activity::Waiting) => n_waiting += 1,
                    Some(super::agent_state::Activity::Errored) => n_errored += 1,
                    Some(super::agent_state::Activity::Unknown) => {}
                    _ if self.display_running(ts)
                        || self.agent_activity(ts) == Some(super::agent_state::Activity::Background) => n_running += 1,
                    _ => {
                        n_idle += 1;
                        if self.display_idle_bucket(ts, now) == Some(IdleAgeBucket::Afterglow) {
                            any_afterglow = true;
                        }
                    }
                }
            }
        }
        let mut rollup: Vec<Span> = Vec::new();
        if n_running > 0 {
            rollup.push(Span::styled(
                format!("{}{} ", self.spinner_frame(), n_running),
                Style::default().fg(theme::OK),
            ));
        }
        if n_idle > 0 {
            let idle_color = if any_afterglow {
                theme::AFTERGLOW
            } else {
                theme::TEXT
            };
            rollup.push(Span::styled(
                format!("\u{25cf}{} ", n_idle),
                Style::default().fg(idle_color),
            ));
        }
        if n_waiting > 0 {
            rollup.push(Span::styled(
                format!("?{} ", n_waiting),
                Style::default().fg(theme::ATTN).add_modifier(Modifier::BOLD),
            ));
        }
        if n_errored > 0 {
            rollup.push(Span::styled(
                format!("\u{2717}{} ", n_errored),
                Style::default().fg(theme::ERROR),
            ));
        }
        if n_alert > 0 {
            rollup.push(Span::styled(
                format!("\u{2691}{} ", n_alert),
                Style::default().fg(theme::ATTN),
            ));
        }
        // Background worktree cleanups (Alt+D / Alt+Shift+w reap).
        if let Some(progress) = self.cleanup_progress() {
            rollup.push(Span::styled(format!("\u{27f2} {progress} "), Style::default().fg(theme::MUTED)));
        }
        // A CM maintenance notice (deploy/restart) is in force somewhere.
        if let Some(span) = self.maintenance.status_span() {
            rollup.push(span);
        }
        // Sessions holding an item blocked on an Owner decision, across
        // every board (one per session, however many items it holds).
        let n_owner = self.owner_blocked.session_count();
        if n_owner > 0 {
            rollup.push(Span::styled(
                format!("\u{25c6}{} OWNER ", n_owner),
                super::owner_blocked::owner_style(),
            ));
        }

        let left1 = format!(" {} ", conn_indicator);
        let left2 = if focused_session && area.width < 48 { "cm " } else { "claude-manager " };
        // Owner availability (F7), e.g. `● focused 14m`; absent while unset.
        let availability = self.availability.status_span();
        let availability_width = availability.as_ref().map_or(0, |s| s.content.chars().count() as u16);
        let right = format!(" {}r {}b {}q ", running, blocked, backlog);

        // Width math from the ACTUAL span contents (every glyph used here is
        // single-cell, so char count == display width) — no hardcoded
        // left-side constant to drift out of sync.
        let left_used = (left1.chars().count() + left2.chars().count()) as u16 + availability_width;
        let right_width = right.chars().count() as u16;
        let center_width = center.chars().count() as u16;
        let mouse_width = mouse_indicator.chars().count() as u16;
        let rollup_width: u16 = rollup
            .iter()
            .map(|s| s.content.chars().count() as u16)
            .sum();
        let fixed = left_used + right_width + center_width + mouse_width;
        // Degrade on narrow terminals: the rollup is the first thing to go
        // (the rest keeps the pre-rollup behavior of clipping at the edge).
        let (rollup, rollup_width) = if fixed + rollup_width > area.width {
            (Vec::new(), 0u16)
        } else {
            (rollup, rollup_width)
        };
        // Owner's unread DMs / mentions (`✉2 @1 F8`), bottom right. Takes
        // only spare room: shortens to the glyph, then disappears, rather
        // than pushing anything else off the bar.
        let unread = super::unread::indicator_variants(self.unread.dms, self.unread.mentions)
            .into_iter()
            .find(|v| fixed + rollup_width + v.chars().count() as u16 <= area.width)
            .unwrap_or_default();
        let unread_width = unread.chars().count() as u16;
        let pad = area.width.saturating_sub(fixed + rollup_width + unread_width);
        let pad_left = pad / 2;
        let pad_right = pad - pad_left;

        let mut spans = vec![
            Span::styled(left1, Style::default().fg(conn_color)),
            Span::styled(left2, Style::default().fg(theme::DIM)),
            availability.unwrap_or_else(|| Span::raw("")),
            Span::styled(
                mouse_indicator,
                Style::default().fg(theme::BADGE_FG).bg(theme::ATTN).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                " ".repeat(pad_left as usize),
                Style::default(),
            ),
            Span::styled(center, Style::default().fg(theme::ATTN)),
            Span::styled(
                " ".repeat(pad_right as usize),
                Style::default(),
            ),
        ];
        spans.extend(rollup);
        spans.push(Span::styled(right, Style::default().fg(theme::DIM)));
        if !unread.is_empty() {
            spans.push(Span::styled(
                unread,
                Style::default().fg(theme::BADGE_FG).bg(theme::ATTN).add_modifier(Modifier::BOLD),
            ));
        }

        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn active_title(&self) -> String {
        if let Some((ws, ts)) = self.active_session() {
            format!(" {} / {} ", ws.name, ts.label)
        } else if let Some(wi) = self.active_workspace_index() {
            format!(" {} ", self.workspaces[wi].name)
        } else {
            " Terminal ".to_string()
        }
    }

    pub fn draw_workflow_picker(
        &self,
        frame: &mut Frame,
        area: Rect,
        names: &[String],
        selected: usize,
    ) {
        let err_rows = self.workflow_load_errors.len() as u16;
        let err_pad = if err_rows > 0 { 1 } else { 0 };
        let width = area.width.min(60).max(36);
        let height = (names.len() as u16 + 5 + err_rows + err_pad)
            .min(area.height.saturating_sub(2));
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog = Rect { x, y, width, height };

        frame.render_widget(Clear, dialog);

        let mut lines: Vec<Line> = Vec::new();
        for (path, err) in &self.workflow_load_errors {
            lines.push(Line::from(Span::styled(
                format_workflow_load_error(path, err),
                Style::default().fg(theme::DIM),
            )));
        }
        if !self.workflow_load_errors.is_empty() {
            lines.push(Line::from(""));
        }
        for (idx, name) in names.iter().enumerate() {
            let is_active = idx == selected;
            let cursor = if is_active { "▸ " } else { "  " };
            let desc = self
                .workflows
                .get(name)
                .map(|w| w.description.clone())
                .unwrap_or_default();
            let name_style = if is_active {
                Style::default().fg(theme::ATTN).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::HEADER)
            };
            let desc_style = if is_active {
                Style::default().fg(theme::TEXT)
            } else {
                Style::default().fg(theme::DIM)
            };
            let mut spans = vec![
                Span::raw(cursor),
                Span::styled(format!("{:<12}", name), name_style),
            ];
            if !desc.is_empty() {
                spans.push(Span::styled(desc, desc_style));
            }
            lines.push(Line::from(spans));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "\u{2191}\u{2193} select   Enter: choose   Esc: cancel",
            Style::default().fg(theme::DIM),
        )));

        let block = Block::default()
            .borders(Borders::ALL)
            .title(workflow_picker_title(self.workflow_load_errors.len()))
            .style(Style::default().fg(theme::TEXT));
        let paragraph = Paragraph::new(lines).block(block);
        frame.render_widget(paragraph, dialog);
    }

    /// proper-resume: the transcript picker — one row per resumable
    /// conversation of the target's worktree, newest first:
    /// `▸ 01a077ee  2h   142K  <first prompt>`, tagged `(this)` when the
    /// row being rebound already holds it and `[<label>]` when another
    /// sidebar row does.
    pub fn draw_transcript_picker(
        &self,
        frame: &mut Frame,
        area: Rect,
        candidates: &[TranscriptCandidate],
        selected: usize,
        target: &TranscriptPickTarget,
    ) {
        let total = candidates.len();
        let width = area.width.min(100).max(50);
        let max_dialog_height = area.height.saturating_sub(2).max(7);
        let desired_height = (total as u16).saturating_add(5).max(7);
        let height = desired_height.min(max_dialog_height);
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog = Rect { x, y, width, height };

        frame.render_widget(Clear, dialog);

        let inner_height = height.saturating_sub(2) as usize;
        let footer_rows = 2; // blank + key-hint line
        let list_budget = inner_height.saturating_sub(footer_rows).max(1);
        let needs_scroll = total > list_budget;
        let body_rows = if needs_scroll {
            list_budget.saturating_sub(2).max(1)
        } else {
            list_budget
        };
        let offset = if !needs_scroll || selected < body_rows {
            0
        } else {
            selected
                .saturating_sub(body_rows)
                .saturating_add(1)
                .min(total.saturating_sub(body_rows))
        };
        let above = offset;
        let end = (offset + body_rows).min(total);
        let below = total.saturating_sub(end);

        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);
        let bold = Style::default()
            .fg(theme::TEXT)
            .add_modifier(Modifier::BOLD);
        let (title, engine) = match target {
            TranscriptPickTarget::BindSession { .. } => (" Bind Transcript ", None),
            TranscriptPickTarget::NewTerminalSession { session_type, .. } => {
                (" Resume Transcript ", Some(session_type.as_str()))
            }
        };
        let now = std::time::SystemTime::now();
        let mut lines: Vec<Line> = Vec::new();
        if candidates.is_empty() {
            lines.push(Line::from(Span::styled(
                match engine {
                    Some(e) => format!("No {} transcripts for this worktree.", e),
                    None => "No transcripts for this worktree.".to_string(),
                },
                dim,
            )));
        } else {
            if needs_scroll {
                lines.push(Line::from(Span::styled(
                    if above > 0 { format!("  \u{2191} {} more", above) } else { String::new() },
                    dim,
                )));
            }
            // Preview budget: width minus borders, cursor, id, age, size,
            // and the separators between them.
            let fixed = 2 + 2 + 8 + 2 + 4 + 2 + 6 + 2;
            let preview_budget = (width as usize).saturating_sub(fixed).max(10);
            for idx in offset..end {
                let cand = &candidates[idx];
                let is_active = idx == selected;
                let cursor = if is_active { "\u{25b8} " } else { "  " };
                let style = if is_active { bold } else { white };
                let mut preview: String = if cand.preview.is_empty() {
                    "(no prompt yet)".to_string()
                } else {
                    cand.preview.clone()
                };
                let mut tag = match cand.bound_to.as_deref() {
                    Some("") => " (this)".to_string(),
                    Some(label) => format!(" [{}]", label),
                    None => String::new(),
                };
                if let Some(to) = cand.rotated_to.as_deref() {
                    tag.push_str(&format!(" (rotated \u{2192} {})", transcripts::short_id(to)));
                }
                let tag_len = tag.chars().count();
                let budget = preview_budget.saturating_sub(tag_len);
                if preview.chars().count() > budget {
                    preview = preview.chars().take(budget.saturating_sub(1)).collect();
                    preview.push('\u{2026}');
                }
                lines.push(Line::from(vec![
                    Span::styled(cursor, style),
                    Span::styled(transcripts::short_id(&cand.id), style),
                    Span::styled(
                        format!(
                            "  {:>4}  {:>6}  ",
                            transcripts::age_label(cand.modified, now),
                            transcripts::size_label(cand.size_bytes),
                        ),
                        dim,
                    ),
                    Span::styled(preview, if is_active { white } else { dim }),
                    Span::styled(tag, Style::default().fg(theme::ATTN)),
                ]));
            }
            if needs_scroll {
                lines.push(Line::from(Span::styled(
                    if below > 0 { format!("  \u{2193} {} more", below) } else { String::new() },
                    dim,
                )));
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            match target {
                TranscriptPickTarget::BindSession { .. } => {
                    "j/k move \u{00b7} Enter bind \u{00b7} Esc cancel"
                }
                TranscriptPickTarget::NewTerminalSession { .. } => {
                    "j/k move \u{00b7} Enter pick \u{00b7} Esc back to form"
                }
            },
            dim,
        )));

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::TEXT))
            .title(Span::styled(title, bold));
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);
        frame.render_widget(Paragraph::new(lines), inner);
    }

    pub fn draw_past_workspace_picker(
        &self,
        frame: &mut Frame,
        area: Rect,
        candidates: &[PastCandidate],
        query: &str,
        selected: usize,
    ) {
        // Same filtered view the handler indexes; `selected` points into it.
        let filtered = past_workspace_match_indices(query, candidates);
        let total = filtered.len();
        let selected = selected.min(total.saturating_sub(1));
        let width = area.width.min(80).max(40);
        // Dialog chrome: 2 border rows + query line + blank + blank +
        // footer line. Below that, each candidate (or scroll-indicator)
        // takes one row. Sized off the UNFILTERED count so the dialog
        // doesn't jump around while typing.
        let max_dialog_height = area.height.saturating_sub(2).max(9);
        let desired_height = (candidates.len() as u16).saturating_add(6).max(9);
        let height = desired_height.min(max_dialog_height);
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog = Rect { x, y, width, height };

        frame.render_widget(Clear, dialog);

        let inner_height = height.saturating_sub(2) as usize;
        let footer_rows = 4; // query + blank on top, blank + key-hint below
        let list_budget = inner_height.saturating_sub(footer_rows).max(1);
        let needs_scroll = total > list_budget;
        // Reserve one line each for "↑ N more" / "↓ N more" when scrolling.
        let body_rows = if needs_scroll {
            list_budget.saturating_sub(2).max(1)
        } else {
            list_budget
        };

        // Stable scroll: keep selected at the bottom edge when it would
        // otherwise scroll off, capped by the final page so we don't show
        // empty rows below the last candidate.
        let offset = if !needs_scroll || selected < body_rows {
            0
        } else {
            selected
                .saturating_sub(body_rows)
                .saturating_add(1)
                .min(total.saturating_sub(body_rows))
        };
        let above = offset;
        let end = (offset + body_rows).min(total);
        let below = total.saturating_sub(end);

        let dim = Style::default().fg(theme::DIM);
        let mut lines: Vec<Line> = Vec::new();

        lines.push(Line::from(vec![
            Span::styled("> ", dim),
            Span::styled(query.to_string(), Style::default().fg(theme::TEXT)),
            Span::styled("\u{2588}", Style::default().fg(theme::TEXT)),
            Span::styled(format!("   {} of {}", total, candidates.len()), dim),
        ]));
        lines.push(Line::from(""));
        if candidates.is_empty() {
            lines.push(Line::from(Span::styled("No past workspaces.", dim)));
        } else if filtered.is_empty() {
            lines.push(Line::from(Span::styled("(no matches)", dim)));
        } else {
            if needs_scroll {
                if above > 0 {
                    lines.push(Line::from(Span::styled(
                        format!("  \u{2191} {} more", above),
                        dim,
                    )));
                } else {
                    lines.push(Line::from(""));
                }
            }
            for idx in offset..end {
                let cand = &candidates[filtered[idx]];
                let is_active = idx == selected;
                let cursor = if is_active { "\u{25b8} " } else { "  " };
                let path_repr = cand
                    .worktree_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .unwrap_or("");
                let name_style = if cand.worktree_exists == Some(false) {
                    Style::default()
                        .fg(theme::DIM)
                        .add_modifier(Modifier::CROSSED_OUT)
                } else if is_active {
                    Style::default()
                        .fg(theme::ATTN)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme::HEADER)
                };
                let path_style = if cand.worktree_exists == Some(false) {
                    Style::default()
                        .fg(theme::ERROR)
                        .add_modifier(Modifier::CROSSED_OUT)
                } else if is_active {
                    Style::default().fg(theme::TEXT)
                } else {
                    Style::default().fg(theme::DIM)
                };
                let suffix = if cand.worktree_exists != Some(false) {
                    String::new()
                } else {
                    "  (worktree gone)".to_string()
                };
                let mut spans = vec![
                    Span::raw(cursor),
                    Span::styled(cand.display.clone(), name_style),
                ];
                if !path_repr.is_empty() {
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(path_repr.to_string(), path_style));
                }
                if !suffix.is_empty() {
                    spans.push(Span::styled(
                        suffix,
                        Style::default().fg(theme::ERROR),
                    ));
                }
                if let Some(note) = cand.note {
                    spans.push(Span::styled(format!("  {note}"), Style::default().fg(theme::DIM)));
                }
                lines.push(Line::from(spans));
            }
            if needs_scroll {
                if below > 0 {
                    lines.push(Line::from(Span::styled(
                        format!("  \u{2193} {} more", below),
                        dim,
                    )));
                } else {
                    lines.push(Line::from(""));
                }
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "type to filter   \u{2191}\u{2193}/C-j/C-k select   Enter: reopen   Esc: clear/close",
            dim,
        )));

        let block = Block::default()
            .borders(Borders::ALL)
            .title(" Reopen past workspace ")
            .style(Style::default().fg(theme::TEXT));
        let paragraph = Paragraph::new(lines).block(block);
        frame.render_widget(paragraph, dialog);
    }

    /// A-p fuzzy-find palette. Chrome mirrors the past-workspace picker:
    /// centered dialog, one row per match, dim key-hint footer. The query
    /// line renders on top; matches are the same filtered+ranked view the
    /// handler indexes, capped at [`PALETTE_MAX_RESULTS`].
    pub fn draw_session_palette(
        &self,
        frame: &mut Frame,
        area: Rect,
        candidates: &[PaletteCandidate],
        query: &str,
        selected: usize,
    ) {
        let displays: Vec<&str> = candidates.iter().map(|c| c.display.as_str()).collect();
        let mut filtered = palette_match_indices(query, &displays);
        filtered.truncate(PALETTE_MAX_RESULTS);

        let width = area.width.min(80).max(40);
        // Chrome: 2 border rows + query + blank + rows + blank + footer.
        let rows = filtered.len().max(1) as u16;
        let height = (rows + 6).min(area.height.saturating_sub(2).max(8));
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog = Rect { x, y, width, height };

        frame.render_widget(Clear, dialog);

        let dim = Style::default().fg(theme::DIM);
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(vec![
            Span::styled("> ", dim),
            Span::styled(query.to_string(), Style::default().fg(theme::TEXT)),
            Span::styled("\u{2588}", Style::default().fg(theme::TEXT)),
        ]));
        lines.push(Line::from(""));
        if filtered.is_empty() {
            lines.push(Line::from(Span::styled("(no matches)", dim)));
        } else {
            let sel = selected.min(filtered.len() - 1);
            for (i, &ci) in filtered.iter().enumerate() {
                let is_active = i == sel;
                let marker = if is_active { "\u{25b8} " } else { "  " };
                let style = if is_active {
                    Style::default()
                        .fg(theme::TEXT)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme::MUTED)
                };
                lines.push(Line::from(vec![
                    Span::styled(marker.to_string(), style),
                    Span::styled(candidates[ci].display.clone(), style),
                ]));
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "type to filter   \u{2191}\u{2193}/Tab select   Enter: jump   Esc: close",
            dim,
        )));

        let block = Block::default()
            .borders(Borders::ALL)
            .title(" Find session ")
            .style(Style::default().fg(theme::TEXT));
        frame.render_widget(Paragraph::new(lines).block(block), dialog);
    }

    fn draw_sidebar_search(&self, frame: &mut Frame, area: Rect, query: &str) {
        let width = area.width.min(72);
        let height = area.height.min(5);
        let dialog = Rect {
            x: area.x + area.width.saturating_sub(width) / 2,
            y: area.y + area.height.saturating_sub(height) / 2,
            width,
            height,
        };
        frame.render_widget(Clear, dialog);
        let block = Block::default().borders(Borders::ALL).title(" Filter sidebar ");
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);
        let lines = vec![
            Line::from(vec![Span::styled("> ", Style::default().fg(theme::DIM)), Span::raw(query), Span::styled("█", Style::default().fg(theme::TEXT))]),
            Line::from(""),
            Line::from(Span::styled("Enter apply · A-/ apply · Esc cancel", Style::default().fg(theme::DIM))),
        ];
        frame.render_widget(Paragraph::new(lines), inner);
    }

    /// A-i read-only info overlay — draw_confirm's chrome scaled up
    /// (~70% width, ~60% height, centered, cleared underneath). Body
    /// wraps and scrolls; the key-hint footer stays pinned below it.
    /// Returns the max scroll offset (wrapped height minus the body
    /// height) for the caller to write back into `TaskPeek::max_scroll`.
    pub fn draw_task_peek(
        &self,
        frame: &mut Frame,
        area: Rect,
        lines: &[PeekLine],
        scroll: u16,
    ) -> u16 {
        let width = (((area.width as u32) * 7 / 10) as u16)
            .max(40)
            .min(area.width.saturating_sub(2).max(1));
        let height = (((area.height as u32) * 6 / 10) as u16)
            .max(8)
            .min(area.height.saturating_sub(2).max(1));
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog = Rect { x, y, width, height };

        frame.render_widget(Clear, dialog);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::TEXT))
            .title(" Info ");
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);

        let dim = Style::default().fg(theme::DIM);
        let text = Style::default().fg(theme::TEXT);
        let rendered: Vec<Line> = lines
            .iter()
            .map(|pl| match pl {
                PeekLine::Title(t) => Line::from(Span::styled(
                    t.clone(),
                    Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD),
                )),
                PeekLine::Field { label, value } => Line::from(vec![
                    Span::styled(format!("{}: ", label), dim),
                    Span::styled(value.clone(), text),
                ]),
                PeekLine::Status { value, status } => {
                    let color = match status {
                        TaskStatus::Running => theme::OK,
                        TaskStatus::Blocked => theme::ATTN,
                        TaskStatus::Done => theme::DIM,
                        TaskStatus::Backlog => theme::MUTED,
                    };
                    Line::from(vec![
                        Span::styled("Status: ", dim),
                        Span::styled(value.clone(), Style::default().fg(color)),
                    ])
                }
                PeekLine::Text(t) => Line::from(Span::styled(t.clone(), text)),
                PeekLine::Blank => Line::from(""),
            })
            .collect();

        // Body above, pinned footer hint below.
        let body = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width,
            height: inner.height.saturating_sub(2),
        };

        // Estimated wrapped height (ceil of char width over body width per
        // line) → max scroll. Word wrap can occasionally break a line
        // earlier than the character count predicts, so this is a close
        // lower bound — good enough for a scroll clamp.
        let bw = body.width.max(1) as usize;
        let wrapped: usize = rendered
            .iter()
            .map(|l| {
                let w: usize = l.spans.iter().map(|s| s.content.chars().count()).sum();
                w.max(1).div_ceil(bw)
            })
            .sum();
        let max_scroll = wrapped
            .saturating_sub(body.height as usize)
            .min(u16::MAX as usize) as u16;

        frame.render_widget(
            Paragraph::new(rendered)
                .wrap(ratatui::widgets::Wrap { trim: false })
                .scroll((scroll.min(max_scroll), 0)),
            body,
        );
        if inner.height >= 2 {
            let footer = Rect {
                x: inner.x,
                y: inner.y + inner.height - 1,
                width: inner.width,
                height: 1,
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "j/k PgUp/PgDn scroll \u{00b7} Esc close",
                    dim,
                ))),
                footer,
            );
        }
        max_scroll
    }

    pub fn draw_snapshot_catalog(
        &self,
        frame: &mut Frame,
        area: Rect,
        snapshots: &[agent_memory::Snapshot],
        selected: usize,
        mode: &CatalogMode,
        is_picker: bool,
        status_msg: Option<&str>,
    ) {
        // Each sub-mode reuses the same outer dialog so transitions feel
        // in-place. Browse renders the list; Detail overlays the manifest
        // and head/tail; Rename overlays an inline editor; ConfirmDelete
        // overlays a y/n prompt.
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let width = area.width.min(78).max(40);
        let height = area.height.min(28).max(8);
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog = Rect { x, y, width, height };

        frame.render_widget(Clear, dialog);

        let title = match (is_picker, mode) {
            (true, _) => " Pick Snapshot ",
            (false, CatalogMode::Detail { .. }) => " Snapshot Detail ",
            (false, CatalogMode::Rename { .. }) => " Rename Snapshot ",
            (false, CatalogMode::ConfirmDelete) => " Delete Snapshot ",
            _ => " Snapshots ",
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(title, Style::default().fg(theme::TEXT)));
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);

        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);
        let cyan = Style::default().fg(theme::HEADER);
        let yellow = Style::default()
            .fg(theme::ATTN)
            .add_modifier(Modifier::BOLD);
        let red = Style::default().fg(theme::ERROR);

        if snapshots.is_empty() {
            let mut lines = vec![
                Line::from(""),
                Line::from(Span::styled(
                    "No snapshots saved yet.",
                    Style::default().fg(theme::MUTED),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Focus a claude / codex session and press A-b to save one.",
                    dim,
                )),
                Line::from(""),
            ];
            if let Some(msg) = status_msg {
                lines.push(Line::from(Span::styled(
                    sanitize_for_display(msg),
                    Style::default().fg(theme::ERROR),
                )));
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled("Esc / A-z close", dim)));
            frame.render_widget(Paragraph::new(lines), inner);
            return;
        }

        // Reserve rows for the footer (blank + optional status + hint).
        // Cap the visible row count by the inner area so the selection
        // never scrolls off-screen and the footer is always visible —
        // a long list without windowing would silently let the user
        // rename / delete an invisible row.
        let footer_rows: u16 = 1 // blank separator
            + if status_msg.is_some() { 1 } else { 0 }
            + 1; // hint
        let visible_rows = inner
            .height
            .saturating_sub(footer_rows) as usize;
        let (row_start, row_end) =
            visible_range(selected, snapshots.len(), visible_rows);

        let mut lines: Vec<Line> = Vec::new();
        for (idx, snap) in snapshots[row_start..row_end].iter().enumerate() {
            let global_idx = row_start + idx;
            let is_active = global_idx == selected;
            let cursor = if is_active { "▸ " } else { "  " };
            let engine = match snap.manifest.engine {
                Engine::ClaudeCode => "claude-code",
                Engine::Codex => "codex",
            };
            let when =
                format_relative_time(snap.manifest.created_at_unix, now_secs);
            // Sanitize every snapshot-sourced string — manifests come from
            // disk and could include ANSI/OSC bytes that would otherwise
            // execute against the user's terminal on render.
            let safe_name = sanitize_for_display(&snap.name);
            let desc_first = sanitize_for_display(
                snap.manifest.description.lines().next().unwrap_or(""),
            );

            let name_style = if is_active { yellow } else { cyan };
            let meta_style = if is_active { white } else { dim };
            let mut spans = vec![
                Span::raw(cursor),
                Span::styled(format!("{safe_name:<24}"), name_style),
                Span::styled(format!("{engine:<13}"), meta_style),
                Span::styled(format!("{when:<10}"), meta_style),
            ];
            if !desc_first.is_empty() {
                spans.push(Span::styled(desc_first, meta_style));
            }
            lines.push(Line::from(spans));
        }
        lines.push(Line::from(""));
        if let Some(msg) = status_msg {
            lines.push(Line::from(Span::styled(
                sanitize_for_display(msg),
                Style::default().fg(theme::ERROR),
            )));
        }
        let total = snapshots.len();
        let hint = if is_picker {
            "j/k select \u{00b7} Enter pick \u{00b7} Esc / A-z cancel"
        } else {
            "j/k select \u{00b7} Enter detail \u{00b7} r rename \u{00b7} d delete \u{00b7} Esc / A-z close"
        };
        // Indicator like " 41/53 " when only a window is visible, so the
        // user can tell their selection is part of a longer list.
        let footer = if row_end - row_start < total {
            format!(
                "{hint}    [{}/{}]",
                selected.saturating_add(1),
                total,
            )
        } else {
            hint.to_string()
        };
        lines.push(Line::from(Span::styled(footer, dim)));

        frame.render_widget(Paragraph::new(lines), inner);

        // Sub-mode overlays.
        match mode {
            CatalogMode::Browse => {}
            CatalogMode::Detail { head, tail } => {
                if let Some(snap) = snapshots.get(selected) {
                    self.draw_snapshot_detail(frame, inner, snap, head, tail);
                }
            }
            CatalogMode::Rename { text, error } => {
                self.draw_snapshot_rename_overlay(
                    frame,
                    inner,
                    text,
                    error.as_deref(),
                );
            }
            CatalogMode::ConfirmDelete => {
                if let Some(snap) = snapshots.get(selected) {
                    self.draw_snapshot_delete_overlay(frame, inner, &snap.name);
                }
            }
        }
        let _ = (white, red);
    }

    fn draw_snapshot_detail(
        &self,
        frame: &mut Frame,
        area: Rect,
        snap: &agent_memory::Snapshot,
        head: &[String],
        tail: &[String],
    ) {
        let width = area.width.saturating_sub(2).min(74).max(30);
        let height = area.height.saturating_sub(2).min(22).max(6);
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog = Rect { x, y, width, height };
        frame.render_widget(Clear, dialog);

        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(
                format!(" {} ", sanitize_for_display(&snap.name)),
                Style::default()
                    .fg(theme::TEXT)
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);

        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let engine = match snap.manifest.engine {
            Engine::ClaudeCode => "claude-code",
            Engine::Codex => "codex",
        };

        let mut lines: Vec<Line> = Vec::new();
        // Every snapshot-sourced string is sanitized — manifests live on
        // disk and could carry ANSI/OSC byte sequences that would
        // otherwise be replayed into the user's terminal here.
        let kv = |k: &str, v: &str| {
            Line::from(vec![
                Span::styled(format!("{k:<16}"), dim),
                Span::styled(sanitize_for_display(v), white),
            ])
        };
        lines.push(kv("Engine:", engine));
        lines.push(kv(
            "Created:",
            &format_relative_time(snap.manifest.created_at_unix, now_secs),
        ));
        lines.push(kv(
            "Transcript:",
            &format!("{} bytes", snap.manifest.transcript_bytes),
        ));
        lines.push(kv(
            "Memory files:",
            &snap.manifest.memory_files.to_string(),
        ));
        lines.push(kv("Source UID:", &snap.manifest.source_session_uid));
        lines.push(kv(
            "Source transcript:",
            &snap.manifest.source_transcript_id,
        ));
        lines.push(kv(
            "Source cwd:",
            &snap.manifest.source_cwd.display().to_string(),
        ));
        if !snap.manifest.description.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled("Description", dim)));
            for ln in snap.manifest.description.lines() {
                lines.push(Line::from(Span::styled(
                    sanitize_for_display(ln),
                    white,
                )));
            }
        }
        if !head.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled("Transcript head", dim)));
            for ln in head {
                lines.push(Line::from(Span::styled(
                    truncate(&sanitize_for_display(ln), 72),
                    white,
                )));
            }
        }
        if !tail.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled("Transcript tail", dim)));
            for ln in tail {
                lines.push(Line::from(Span::styled(
                    truncate(&sanitize_for_display(ln), 72),
                    white,
                )));
            }
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("Esc / Enter back", dim)));

        frame.render_widget(
            Paragraph::new(lines).wrap(ratatui::widgets::Wrap { trim: false }),
            inner,
        );
    }

    fn draw_snapshot_rename_overlay(
        &self,
        frame: &mut Frame,
        area: Rect,
        text: &str,
        error: Option<&str>,
    ) {
        let width = area.width.min(60).max(30);
        let height = if error.is_some() { 9u16 } else { 7u16 };
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog = Rect { x, y, width, height };
        frame.render_widget(Clear, dialog);

        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(" Rename ", Style::default().fg(theme::TEXT)));
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);

        let lines = rename_overlay_lines(text, error);
        frame.render_widget(Paragraph::new(lines), inner);
    }

    fn draw_snapshot_delete_overlay(
        &self,
        frame: &mut Frame,
        area: Rect,
        name: &str,
    ) {
        let width = area.width.min(60).max(30);
        let height = 5u16;
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog = Rect { x, y, width, height };
        frame.render_widget(Clear, dialog);

        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme::ATTN))
            .title(Span::styled(" Confirm ", Style::default().fg(theme::TEXT)));
        let inner = block.inner(dialog);
        frame.render_widget(block, dialog);

        let dim = Style::default().fg(theme::DIM);
        let white = Style::default().fg(theme::TEXT);

        let lines = vec![
            Line::from(Span::styled(
                format!("Delete snapshot `{}`?", sanitize_for_display(name)),
                white,
            )),
            Line::from(""),
            Line::from(Span::styled("y / Enter confirm \u{00b7} n / Esc cancel", dim)),
        ];
        frame.render_widget(Paragraph::new(lines), inner);
    }

    pub fn draw_workflow_launch(
        &self,
        frame: &mut Frame,
        area: Rect,
        ws_id: &str,
        workflow_name: &str,
        slots: &[WorkflowSlotChoice],
        active_slot: usize,
        goal: &str,
    ) {
        // Re-resolve the stable id each draw — workspaces may have reordered
        // since the modal opened (a frozen index would show the wrong name).
        let ws_index = resolve_workspace_by_id(&self.workspaces, ws_id)
            .unwrap_or(usize::MAX);
        let width = area.width.min(72).max(44);
        // +10 leaves room for the goal field row and the hint footer.
        let height = (slots.len() as u16 + 11).min(area.height.saturating_sub(2));
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog = Rect { x, y, width, height };

        frame.render_widget(Clear, dialog);

        let title = format!(" Launch workflow: {} ", workflow_name);
        let ws_name = self
            .workspaces
            .get(ws_index)
            .map(|w| w.name.clone())
            .unwrap_or_default();

        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(Span::styled(
            format!("Workspace: {}", ws_name),
            Style::default().fg(theme::TEXT),
        )));
        lines.push(Line::from(Span::styled(self.form_host_label(ws_id), Style::default().fg(theme::DIM))));
        lines.push(Line::from(""));
        for (idx, slot) in slots.iter().enumerate() {
            let is_active = idx == active_slot;
            let src_label = match slot.source() {
                WorkflowSlotSource::Existing(si) => {
                    let label = self
                        .workspaces
                        .get(ws_index)
                        .and_then(|w| w.sessions.get(*si))
                        .map(|s| s.label.clone())
                        .unwrap_or_else(|| "?".into());
                    format!("existing ({})", label)
                }
                WorkflowSlotSource::New(Engine::ClaudeCode) => "new claude".into(),
                WorkflowSlotSource::New(Engine::Codex) => "new codex".into(),
            };
            let cursor = if is_active { "▸ " } else { "  " };
            let role_style = if is_active {
                Style::default().fg(theme::ATTN).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::HEADER)
            };
            let value_style = if is_active {
                Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme::MUTED)
            };
            let decorator = if is_active && slot.options.len() > 1 {
                format!("◂ {} ▸", src_label)
            } else {
                src_label.clone()
            };
            lines.push(Line::from(vec![
                Span::raw(cursor),
                Span::styled(format!("{:<10}", slot.role), role_style),
                Span::styled(decorator, value_style),
            ]));
        }
        lines.push(Line::from(""));
        // Goal field (optional). Focused when `active_slot == slots.len()`.
        let goal_focused = active_slot == slots.len();
        let goal_cursor = if goal_focused { "▸ " } else { "  " };
        let goal_label_style = if goal_focused {
            Style::default().fg(theme::ATTN).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::HEADER)
        };
        let goal_value_style = if goal_focused {
            Style::default().fg(theme::TEXT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme::MUTED)
        };
        let goal_display: String = if goal.is_empty() {
            "(optional — overrides {{ goal }})".into()
        } else if goal_focused {
            format!("{}\u{258f}", goal)
        } else {
            goal.to_string()
        };
        lines.push(Line::from(vec![
            Span::raw(goal_cursor),
            Span::styled(format!("{:<10}", "goal"), goal_label_style),
            Span::styled(goal_display, goal_value_style),
        ]));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "\u{2191}\u{2193} field   \u{2190}\u{2192} choice   Enter: launch   Esc: cancel",
            Style::default().fg(theme::DIM),
        )));

        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .style(Style::default().fg(theme::TEXT));
        let paragraph = Paragraph::new(lines).block(block);
        frame.render_widget(paragraph, dialog);
    }

    pub fn draw_workflow_history(&self, frame: &mut Frame, area: Rect, run_id: &str) {
        let width = area.width.saturating_sub(4).min(90);
        let height = area.height.saturating_sub(4);
        let x = area.x + (area.width.saturating_sub(width)) / 2;
        let y = area.y + (area.height.saturating_sub(height)) / 2;
        let dialog = Rect { x, y, width, height };
        frame.render_widget(Clear, dialog);

        let run = self.workflow_runs.iter().find(|r| r.run_id == run_id);
        let mut lines: Vec<Line> = Vec::new();
        if let Some(run) = run {
            lines.push(Line::from(Span::styled(
                format!(
                    "{} • iter {} • status: {:?}",
                    run.workflow_name, run.iteration, run.status
                ),
                Style::default().fg(theme::TEXT),
            )));
            lines.push(Line::from(""));
            for h in &run.history {
                let msg = h
                    .last_message
                    .as_deref()
                    .map(|s| {
                        let first = s.lines().next().unwrap_or("");
                        let trimmed: String = first.chars().take(80).collect();
                        trimmed
                    })
                    .unwrap_or("(active)".into());
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("[{:>3}] {:<10}", h.iteration, h.role),
                        Style::default().fg(theme::HEADER),
                    ),
                    Span::raw("  "),
                    Span::styled(msg, Style::default().fg(theme::MUTED)),
                ]));
            }
            if let Some(reason) = &run.done_reason {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    format!("done: {}", reason),
                    Style::default().fg(theme::OK),
                )));
            }
        } else {
            lines.push(Line::from("(run not found)"));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Esc / Enter: close",
            Style::default().fg(theme::DIM),
        )));
        let block = Block::default()
            .borders(Borders::ALL)
            .title(format!(" Workflow history • {} ", run_id))
            .style(Style::default().fg(theme::TEXT));
        let paragraph = Paragraph::new(lines).block(block);
        frame.render_widget(paragraph, dialog);
    }
}

#[cfg(test)]
mod operator_question_tests {
    use super::*;

    #[test]
    fn extract_operator_question_reads_present_trims_and_ignores_blanks() {
        // present → Some, trimmed.
        assert_eq!(
            App::extract_operator_question(Some(&serde_json::json!({
                "operator_question": "  refill OpenAI billing  "
            }))),
            Some("refill OpenAI billing".to_string())
        );
        // empty / whitespace-only → None (a blank must never light a
        // content-less ◉).
        assert_eq!(
            App::extract_operator_question(Some(&serde_json::json!({"operator_question": "   "}))),
            None
        );
        assert_eq!(
            App::extract_operator_question(Some(&serde_json::json!({"operator_question": ""}))),
            None
        );
        // missing key / non-string value / absent metadata → None.
        assert_eq!(
            App::extract_operator_question(Some(&serde_json::json!({"other": "x"}))),
            None
        );
        assert_eq!(
            App::extract_operator_question(Some(&serde_json::json!({"operator_question": 42}))),
            None
        );
        assert_eq!(App::extract_operator_question(None), None);
    }
}

#[cfg(test)]
mod continuous_team_sidebar_tests {
    use super::*;
    use crate::app::org_model::ContinuousMarker;

    #[test]
    fn schedule_header_uses_cadence_and_relative_next_time() {
        let marker = ContinuousMarker {
            cadence_secs: Some(21_600.0),
            next_run: Some(4_320.0),
            health: "ok".into(),
            ..Default::default()
        };
        assert_eq!(continuous_team_header("Ingest", &marker, 0.0), "⟳ every 6h · next 1h12m · ok");
    }

    #[test]
    fn queue_header_reports_pending_depth() {
        let marker = ContinuousMarker {
            queues: vec![serde_json::json!({"queue":"momentum","pending":3})],
            health: "ok".into(),
            ..Default::default()
        };
        assert_eq!(continuous_team_header("Ingest", &marker, 0.0), "⟳ queue · 3 pending · ok");
    }

    #[test]
    fn boxed_block_has_top_and_bottom_edges() {
        assert_eq!(continuous_team_box_header("⟳ every 6h · next 1h12m · ok"), "╭─ ⟳ every 6h · next 1h12m · ok ─╮");
        assert!(continuous_team_box_footer().starts_with('╰'));
        assert!(continuous_team_box_footer().ends_with('╯'));
    }
}

#[cfg(test)]
mod dispatch_pending_filter_tests {
    //! Planning-liveness half of the continuous status dispatch-pending
    //! (○) indicator: `issue_awaits_dispatch`. The parse half (cleared
    //! blocked_reason + dated OPERATOR directive + no ack) is tested
    //! daemon-side in `cm_daemon::continuous::dispatch_pending`.
    use super::*;
    use cm_daemon::continuous::dispatch_pending::PendingIssue;

    fn issue(subtask: Option<&str>) -> PendingIssue {
        PendingIssue {
            issue_id: "PERF-083".into(),
            title: None,
            directive_date: "2026-07-18".into(),
            subtask_task_id: subtask.map(String::from),
        }
    }

    fn task(task_id: &str, status: TaskStatus) -> TaskEntry {
        TaskEntry {
            task_id: Some(task_id.into()),
            name: task_id.into(),
            api_status: status,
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
        }
    }

    #[test]
    fn no_subtask_awaits_dispatch() {
        // The PERF-083 exemplar: directive written, nothing spawned yet.
        assert!(App::issue_awaits_dispatch(&issue(None), &[]));
    }

    #[test]
    fn live_subtask_means_already_dispatched() {
        // The PERF-088 exemplar: OPERATOR comment present, but its subtask
        // maps to a running planning task → the orchestrator already acted.
        for status in [TaskStatus::Running, TaskStatus::Blocked, TaskStatus::Backlog] {
            let tasks = vec![task("94e3b1aa", status.clone())];
            assert!(
                !App::issue_awaits_dispatch(&issue(Some("94e3b1aa")), &tasks),
                "{:?} subtask must suppress the indicator",
                status
            );
        }
    }

    #[test]
    fn done_or_unknown_subtask_still_awaits() {
        // A finished (or archived-away) subtask doesn't clear a directive —
        // only the orchestrator's ack or a fresh dispatch does.
        let done = vec![task("94e3b1aa", TaskStatus::Done)];
        assert!(App::issue_awaits_dispatch(&issue(Some("94e3b1aa")), &done));
        let unrelated = vec![task("other-task", TaskStatus::Running)];
        assert!(App::issue_awaits_dispatch(&issue(Some("94e3b1aa")), &unrelated));
        assert!(App::issue_awaits_dispatch(&issue(Some("94e3b1aa")), &[]));
    }
}
