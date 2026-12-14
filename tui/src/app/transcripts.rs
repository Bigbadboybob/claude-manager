//! proper-resume: the transcript picker's data source.
//!
//! Lists the conversations an engine could `--resume` (claude) or
//! `codex resume` for a worktree — the same set the agents' own
//! `/resume` pickers show, since both scope their session lists to the
//! working directory. Two consumers:
//!
//! - **A-e → Transcript → Enter** binds an EXISTING row to a transcript
//!   (repair a mis-detected binding — the ESmisc codex incident — or
//!   point a dead row at the right conversation before A-R revives it).
//! - **A-s → Resume → Enter** spawns a NEW session resumed from a
//!   transcript, with the binding correct from the start — the native
//!   replacement for "A-s, then `/resume` inside the pane".
//!
//! Previews read only the head of each file (the JSONL files grow into
//! the megabytes and there are hundreds of them), so opening the picker
//! on a busy worktree stays sub-second.

use super::*;
use std::time::SystemTime;
#[cfg(test)]
use std::time::UNIX_EPOCH;

pub(crate) use cm_daemon::transcript_catalog::{TranscriptCandidate, list_transcript_candidates};
#[cfg(test)]
use cm_daemon::transcript_catalog::{PREVIEW_CHARS, as_preview, list_transcript_candidates_in};

/// `2m` / `3h` / `5d` style age for the picker row.
pub(crate) fn age_label(modified: SystemTime, now: SystemTime) -> String {
    let secs = now
        .duration_since(modified)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if secs < 60 {
        "now".to_string()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

/// `12K` / `1.4M` style size for the picker row.
pub(crate) fn size_label(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{}B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{}K", bytes / 1024)
    } else {
        format!("{:.1}M", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// The first 8 chars of a transcript id — how the picker and the A-e
/// form refer to one.
pub(crate) fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

impl App {
    /// Open the transcript picker for `target`. Candidates are the
    /// target worktree's transcripts for the target engine, newest
    /// first, each tagged with the sidebar row that already holds it
    /// (`bound_to = Some("")` for the row being rebound itself).
    pub(super) fn open_transcript_picker(&mut self, target: TranscriptPickTarget) {
        let (workspace_id, engine, target_host): (&str, String, Option<cm_daemon::host_id::HostId>) = match &target {
            TranscriptPickTarget::BindSession { workspace_id, session_uid, host } => {
                let engine = self
                    .workspaces
                    .iter()
                    .find(|w| w.id == *workspace_id)
                    .and_then(|w| w.sessions.iter().find(|s| s.uid == *session_uid && s.host_id == *host))
                    .map(|s| s.session_type.clone());
                let Some(engine) = engine else {
                    self.set_status_msg("Session no longer in the sidebar");
                    return;
                };
                (workspace_id.as_str(), engine, Some(host.clone()))
            }
            TranscriptPickTarget::NewTerminalSession { workspace_id, session_type, .. } => {
                (workspace_id.as_str(), session_type.clone(), None)
            }
        };
        if matches!(target, TranscriptPickTarget::NewTerminalSession { .. }) && self.alternate_form_host(workspace_id).is_some() {
            self.set_status_msg("Resume uses the existing workspace host; choose that host or seed a new workspace from a snapshot");
            return;
        }
        let Some(ws) = self.workspaces.iter().find(|w| w.id == workspace_id) else {
            self.set_status_msg("Workspace no longer exists");
            return;
        };
        let Some(wt) = ws.worktree_path.clone() else {
            self.set_status_msg("Workspace has no worktree — nothing to resume");
            return;
        };
        let target_host = target_host.unwrap_or_else(|| ws.host_id.clone());
        if target_host == cm_daemon::host_id::HostId::local() && engine != "antigravity" {
            let candidates = list_transcript_candidates(&wt, &engine);
            self.show_transcript_picker(target, candidates);
            return;
        }
        // Remote: the catalog is an RPC over the host's link, so it runs on
        // a worker (`background.rs`) and the picker opens when it answers.
        let host = target_host;
        let pool = std::sync::Arc::clone(&self.host_pool);
        let workspace_id = workspace_id.to_owned();
        let started = self.run_in_background(Some(format!("transcripts:{workspace_id}")), move || {
            let listed = match pool.live_socket_path(&host) {
                None => Err("Workspace host is unavailable".to_string()),
                Some(socket) => crate::client_session::rpc_catalog_control(
                    &socket,
                    &pool.operator_token_for(&host),
                    "session.list_transcripts",
                    serde_json::json!({"workspace_id": workspace_id, "engine": engine}),
                )
                .and_then(|value| Ok(serde_json::from_value::<Vec<TranscriptCandidate>>(value)?))
                .map_err(|e| format!("Transcript catalog: {}", e)),
            };
            Box::new(move |app: &mut App| {
                if !matches!(app.input_mode, InputMode::Normal) {
                    app.set_status_msg("Transcripts loaded, but another dialog is open — open the picker again");
                    return;
                }
                match listed {
                    Ok(candidates) => app.show_transcript_picker(target, candidates),
                    Err(e) => {
                        app.input_mode = rebuild_form_from_transcript_pick(target, None);
                        app.set_status_msg(&e);
                    }
                }
            })
        });
        if started {
            self.set_status_msg("Loading transcripts…");
        }
    }

    /// Tag each candidate with the sidebar row already holding it and open
    /// the picker, starting on the row's current binding when rebinding.
    fn show_transcript_picker(&mut self, target: TranscriptPickTarget, mut candidates: Vec<TranscriptCandidate>) {
        let (workspace_id, self_key) = match &target {
            TranscriptPickTarget::BindSession { workspace_id, session_uid, host } => {
                (workspace_id.clone(), Some(session_key(host, session_uid)))
            }
            TranscriptPickTarget::NewTerminalSession { workspace_id, .. } => (workspace_id.clone(), None),
        };
        if let Some(ws) = self.workspaces.iter().find(|w| w.id == workspace_id) {
            for cand in &mut candidates {
                cand.bound_to = ws
                    .sessions
                    .iter()
                    .find(|s| self_key.as_ref().is_none_or(|key| s.host_id == key.0)
                        && s.transcript_id.as_deref() == Some(cand.id.as_str()))
                    .map(|s| if self_key.as_ref().is_some_and(|key| key.0 == s.host_id && key.1 == s.uid) { String::new() } else { s.label.clone() });
            }
        }
        // Start on the row's current binding when rebinding, so Enter
        // without moving is a no-op rather than a surprise.
        let selected = self_key
            .and_then(|_| candidates.iter().position(|c| c.bound_to.as_deref() == Some("")))
            .unwrap_or(0);
        self.input_mode = InputMode::TranscriptPicker { candidates, selected, target };
    }

    /// A-e → Transcript → Enter: resolve the form's indices to stable
    /// ids and open the picker in bind mode.
    pub(super) fn open_transcript_picker_for_session(
        &mut self,
        ws_index: usize,
        session_index: usize,
    ) {
        let Some((workspace_id, session_uid, session_type, host)) = self
            .workspaces
            .get(ws_index)
            .and_then(|ws| {
                ws.sessions
                    .get(session_index)
                    .map(|ts| (ws.id.clone(), ts.uid.clone(), ts.session_type.clone(), ts.host_id.clone()))
            })
        else {
            self.set_status_msg("Session no longer in the sidebar");
            return;
        };
        if !matches!(session_type.as_str(), "claude" | "codex") {
            self.set_status_msg("Only claude / codex sessions have a transcript");
            return;
        }
        self.open_transcript_picker(TranscriptPickTarget::BindSession {
            workspace_id,
            session_uid,
            host,
        });
    }

    /// Rebind the row `session_uid` in `workspace_id` to transcript
    /// `id`: the manifest row (what A-R and a user-owned startup restore
    /// resume from) and, for a live daemon-attached session, the
    /// daemon's registry (what a daemon-side restore / `session.revive`
    /// resumes from, and what `read_session_output` reads).
    ///
    /// For a LIVE session this is a metadata repair, not a conversation
    /// switch — the agent keeps writing wherever it is, and a claude
    /// pane's Stop hook re-stamps the daemon with the real path on its
    /// next turn (which then flows back here via the manifest
    /// broadcast). To actually move the pane, run `/resume <id>` in it;
    /// the binding follows on its own. For a DEAD row the bind is the
    /// whole point: A-R revives it from the chosen conversation.
    pub(super) fn bind_session_transcript(
        &mut self,
        workspace_id: &str,
        host: &cm_daemon::host_id::HostId,
        session_uid: &str,
        id: &str,
    ) {
        let Some(wi) = self.workspaces.iter().position(|w| w.id == workspace_id) else {
            self.set_status_msg("Workspace no longer exists — not bound");
            return;
        };
        let Some(si) = self.workspaces[wi]
            .sessions
            .iter()
            .position(|s| s.uid == session_uid && &s.host_id == host)
        else {
            self.set_status_msg("Session no longer in the sidebar — not bound");
            return;
        };
        let short = short_id(id);
        {
            let ts = &mut self.workspaces[wi].sessions[si];
            if ts.transcript_id.as_deref() == Some(id) {
                self.set_status_msg(&format!("Already bound to {}\u{2026}", short));
                return;
            }
            if ts.transcript_id.is_some() {
                ts.rebind_transcript(Some(id.to_string()));
            } else {
                ts.transcript_id = Some(id.to_string());
            }
            ts.pending_jsonl_files = None;
        }
        self.save_session_manifest();
        self.needs_redraw = true;
        let (live, daemon_attached) = {
            let ts = &self.workspaces[wi].sessions[si];
            (!ts.session.exited, ts.session.daemon_session_uid.is_some())
        };
        if live && daemon_attached {
            let ws = &self.workspaces[wi];
            let ts = &ws.sessions[si];
            Self::push_transcript_path_to_daemon_if_attached(&self.host_pool, ts, ws);
        }
        if live {
            self.set_status_msg(&format!(
                "Bound to {}\u{2026} — run /resume {} in the pane to switch its conversation",
                short, id,
            ));
        } else {
            self.set_status_msg(&format!(
                "Bound to {}\u{2026} — A-R revives this session from it",
                short,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn write(path: &Path, lines: &[&str]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, lines.join("\n")).unwrap();
    }

    #[test]
    fn claude_candidates_come_from_the_encoded_project_dir_newest_first() {
        let home = tempfile::tempdir().unwrap();
        let wt = Path::new("/home/u/code/proj.x");
        let dir = home.path().join(".claude/projects/-home-u-code-proj-x");
        let old = dir.join("11111111-aaaa-bbbb-cccc-000000000001.jsonl");
        let new = dir.join("22222222-aaaa-bbbb-cccc-000000000002.jsonl");
        write(
            &old,
            &[
                r#"{"type":"user","isMeta":true,"message":{"content":"<command-name>/clear</command-name>"}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"x"}]}}"#,
                r#"{"type":"user","message":{"content":"fix the   flaky\nrestore test"}}"#,
            ],
        );
        write(&new, &[r#"{"type":"user","message":{"content":[{"type":"text","text":"hello there"}]}}"#]);
        // An empty file is a never-used session: not resumable.
        write(&dir.join("33333333-empty.jsonl"), &[]);
        let t0 = SystemTime::now() - Duration::from_secs(3600);
        filetime_set(&old, t0);
        filetime_set(&new, t0 + Duration::from_secs(60));

        let got = list_transcript_candidates_in(home.path(), wt, "claude");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, "22222222-aaaa-bbbb-cccc-000000000002");
        assert_eq!(got[0].preview, "hello there");
        assert_eq!(got[1].id, "11111111-aaaa-bbbb-cccc-000000000001");
        assert_eq!(got[1].preview, "fix the flaky restore test", "tag-led + tool_result turns are skipped");
        assert!(got.iter().all(|c| c.bound_to.is_none()));
        assert!(got.iter().all(|c| c.rotated_to.is_none()));

        // #24: the daemon's rotation lineage labels the superseded file.
        std::fs::create_dir_all(home.path().join(".cm")).unwrap();
        std::fs::write(
            home.path().join(".cm/daemon-resume-identities.json"),
            r#"{"records":{},"rotated":{"11111111-aaaa-bbbb-cccc-000000000001":"22222222-aaaa-bbbb-cccc-000000000002"}}"#,
        )
        .unwrap();
        let got = list_transcript_candidates_in(home.path(), wt, "claude");
        assert_eq!(got[1].rotated_to.as_deref(), Some("22222222-aaaa-bbbb-cccc-000000000002"));
        assert_eq!(got[0].rotated_to, None);
    }

    #[test]
    fn codex_candidates_filter_on_cwd_and_read_the_first_prompt() {
        let home = tempfile::tempdir().unwrap();
        let wt = Path::new("/home/u/code/proj");
        let day = home.path().join(".codex/sessions/2026/09/06");
        write(
            &day.join("rollout-2026-09-06T13-15-34-01a077ee-d12c-7611-a855-440c37783e88.jsonl"),
            &[
                r#"{"type":"session_meta","payload":{"id":"01a077ee-d12c-7611-a855-440c37783e88","cwd":"/home/u/code/proj"}}"#,
                r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>x</environment_context>"}]}}"#,
                r#"{"type":"event_msg","payload":{"type":"user_message","message":"forecast the path budget"}}"#,
            ],
        );
        write(
            &day.join("rollout-2026-09-06T14-00-00-01a07903-5604-76a2-8626-ecff6c64c2b8.jsonl"),
            &[r#"{"type":"session_meta","payload":{"id":"01a07903-5604-76a2-8626-ecff6c64c2b8","cwd":"/somewhere/else"}}"#],
        );
        let got = list_transcript_candidates_in(home.path(), wt, "codex");
        assert_eq!(got.len(), 1, "the other-cwd rollout is not offered");
        assert_eq!(got[0].id, "01a077ee-d12c-7611-a855-440c37783e88");
        assert_eq!(got[0].preview, "forecast the path budget");
    }

    #[test]
    fn bash_and_missing_dirs_yield_nothing() {
        let home = tempfile::tempdir().unwrap();
        let wt = Path::new("/nope");
        assert!(list_transcript_candidates_in(home.path(), wt, "bash").is_empty());
        assert!(list_transcript_candidates_in(home.path(), wt, "claude").is_empty());
        assert!(list_transcript_candidates_in(home.path(), wt, "codex").is_empty());
    }

    #[test]
    fn labels_are_compact() {
        let now = SystemTime::now();
        assert_eq!(age_label(now - Duration::from_secs(5), now), "now");
        assert_eq!(age_label(now - Duration::from_secs(120), now), "2m");
        assert_eq!(age_label(now - Duration::from_secs(7200), now), "2h");
        assert_eq!(age_label(now - Duration::from_secs(3 * 86_400), now), "3d");
        assert_eq!(size_label(512), "512B");
        assert_eq!(size_label(20 * 1024), "20K");
        assert_eq!(size_label(1_500_000), "1.4M");
        assert_eq!(short_id("01a077ee-d12c-7611-a855-440c37783e88"), "01a077ee");
        assert!(as_preview("   ").is_none());
        assert!(as_preview("<system-reminder>x</system-reminder>").is_none());
        let long = "x".repeat(200);
        assert_eq!(as_preview(&long).unwrap().chars().count(), PREVIEW_CHARS + 1);
    }

    fn filetime_set(path: &Path, t: SystemTime) {
        let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(t).unwrap();
    }
}
