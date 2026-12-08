//! Session-reattach machinery: deferred reattach queue, tunnel-death detection, reconnect retries.
//!
//! Named "remote" for its origin (the SSH-tunnel auto-reconnect flow), but
//! since DESIGN_SEAMLESS_RESTART phase 5 the same queue serves LOCAL
//! daemon-attached rows too: a local daemon re-exec drops every attach
//! socket with no `End` frame — the exact transport-EOF signature — and the
//! re-exec'd daemon adopts the sessions, so the recovery is identical
//! (⟳ + requeue + rebind in place). The only host-specific part is the
//! readiness probe: remote hosts wait on their tunnel; the local host's
//! socket path is always "live" (`UnixDirect`), so the reattach dial itself
//! is the probe — a refused connect during the restart gap classifies
//! `TransportDown` and retries on the normal cadence without burning the
//! give-up budget. Workflow participants and continuous sessions ride the
//! queue exactly as the remote flow always had them (stale workflow tags
//! are cleaned at reattach via `untag_stale_workflow`; no new special
//! cases). cm-redeploy's wholesale TUI kill still exists; deleting it is
//! phase 6, when `daemon.restart` lands and the script's contract changes.

use super::*;

/// Phase 4 startup-freeze fix: a remote manifest entry whose host uses a
/// transport whose dial can BLOCK (`ssh-unix` tunnel spawn ~3s / `tcp-tls`
/// connect), deferred out of `restore_sessions`' synchronous loop so the
/// first frame paints immediately. The raw entry is held here as the retry
/// worklist; an identical copy is preserved in `skipped_manifest_entries`
/// so a save during the deferral window round-trips it (no data loss). The
/// per-host `manifest.watch` consumer (its own thread) warms the tunnel and
/// `drain_deferred_remote_reattach` reattaches once it's connectable.
#[derive(Clone)]
pub(super) struct PendingRemoteReattach {
    request_id: u64,
    ws_id: String,
    pub(super) entry: cm_daemon::manifest::ManifestEntry,
    /// Remote auto-reconnect bound: consecutive failed reattach attempts made
    /// while the tunnel was UP. A transient post-respawn race (the forwarded
    /// socket exists but `session.attach`/`attach.open` lost the race) fails
    /// here even though the daemon session is alive, so — like the
    /// `manifest.watch` consumer — we keep retrying instead of giving up on
    /// the first failure. Only after [`REMOTE_REATTACH_MAX_ATTEMPTS`]
    /// sustained failures do we treat the session as genuinely gone. The
    /// restore-deferred (non-reconnecting) FRESH-attach path uses this bound
    /// too — a transient failure there re-queues with `attempts + 1` rather
    /// than dropping the entry (which stranded a live session until the next
    /// restart); on give-up the raw entry stays preserved in
    /// `skipped_manifest_entries`.
    attempts: u32,
    /// Wall-clock of the last reattach attempt, for throttling. The main loop
    /// can spin at ~1ms, so without this the bound would be exhausted in
    /// milliseconds; we retry at most once per
    /// [`REMOTE_REATTACH_RETRY_INTERVAL`] (mirrors manifest.watch's backoff
    /// cadence). `None` until the first attempt.
    last_attempt_at: Option<Instant>,
}

impl PendingRemoteReattach {
    /// Fresh worklist item — no reattach attempts yet.
    pub(super) fn new(ws_id: String, entry: cm_daemon::manifest::ManifestEntry) -> Self {
        static NEXT_REQUEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            request_id: NEXT_REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ws_id,
            entry,
            attempts: 0,
            last_attempt_at: None,
        }
    }

    /// Target workspace of this deferred reattach. The spent-workspace sweep
    /// uses it to exempt workspaces whose sessions are merely unreachable —
    /// pending here — from being reaped as sessionless.
    pub(super) fn ws_id(&self) -> &str {
        &self.ws_id
    }
}

/// Remote auto-reconnect: retry a dead attach at most this often. The main
/// loop ticks far faster (~1ms when idle), so this throttle is what spreads
/// the give-up bound below over a meaningful window — mirroring
/// manifest.watch's bounded-backoff cadence rather than hammering the RPC.
const REMOTE_REATTACH_RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Give up reconnecting (mark the slot exited) only after this many
/// CONSECUTIVE failed reattach attempts WITH THE TUNNEL UP — ~30s of
/// sustained failure at [`REMOTE_REATTACH_RETRY_INTERVAL`]. A transient
/// post-respawn race resolves well within this; a genuinely-gone daemon
/// session settles instead of spinning "⟳ reconnecting" forever.
const REMOTE_REATTACH_MAX_ATTEMPTS: u32 = 15;

/// Ceiling of the per-session reconnect backoff. On a congested link every
/// reattach replays the session's whole output ring, so a flat retry turned a
/// slow tunnel into a loop: an abandoned attach was retried with a fresh full
/// replay, which slowed the link further (32 attaches a minute, the same uid
/// 3-4 times, measured 2026-10-13).
const REMOTE_REATTACH_MAX_BACKOFF: Duration = Duration::from_secs(60);

/// A stream that stayed up this long before dying was healthy: its session
/// reattaches at once and its backoff resets. One that died sooner (abandoned
/// mid-replay, cut off as a slow viewer) counts as a strike.
const REMOTE_STREAM_STABLE_AFTER: Duration = Duration::from_secs(60);

/// The pane Owner is looking at never waits longer than this between attempts.
const REMOTE_REATTACH_FOCUSED_MAX_WAIT: Duration = Duration::from_secs(10);

/// Give up a scrollback load after this many failed attempts; the next
/// scroll up starts a new one.
const HISTORY_FETCH_ATTEMPTS: u32 = 3;

/// A scrollback load in progress (`App::load_deferred_history`).
#[derive(Default)]
pub(crate) struct HistoryFetch {
    failures: u32,
}

/// Per-uid reconnect history behind the backoff. In memory only.
#[derive(Default)]
pub(super) struct ReattachBackoff {
    /// Consecutive failed attaches and short-lived streams.
    strikes: u32,
    /// When the current stream attached; `None` before the first queued
    /// attach (a stream that predates this tracking counts as healthy).
    attached_at: Option<Instant>,
}

/// Wait before the next attempt after `strikes` consecutive failures: 2 s,
/// then doubling to [`REMOTE_REATTACH_MAX_BACKOFF`], plus up to 25% spread by
/// uid so sessions that failed together (one tunnel) don't retry together.
pub(super) fn reattach_backoff_delay(uid: &str, strikes: u32) -> Duration {
    if strikes == 0 {
        return REMOTE_REATTACH_RETRY_INTERVAL;
    }
    let base = REMOTE_REATTACH_RETRY_INTERVAL
        .saturating_mul(1 << strikes.min(5))
        .min(REMOTE_REATTACH_MAX_BACKOFF);
    let spread = uid
        .bytes()
        .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(u32::from(b)))
        % 26;
    base + base * spread / 100
}

impl App {
    /// Phase 4 (remote-session-execution): reattach a single REMOTE manifest
    /// entry to its live session on `entry.host_id`, ungated. Routes the
    /// attach RPCs through that host's socket via
    /// `try_attach_via_daemon_with_deps` (which dials
    /// `host_pool.for_host(&entry.host_id)`). Returns `Some(ts)` on a
    /// successful reattach; `None` on any failure (host unreachable, session
    /// gone) — the caller PRESERVES the raw entry rather than dropping it.
    /// NEVER spawns: remote re-spawn from restore is out of scope (it needs
    /// the Phase-3 create/add path), so a session that's gone is preserved
    /// for a later restart, not re-created locally with the wrong paths.
    ///
    /// The local restore path (`spawn_restored_session`) is deliberately
    /// untouched — only non-local entries reach this helper.
    pub(super) fn try_reattach_remote_session(
        &self,
        entry: &ManifestEntry,
        ws: &Workspace,
        (cols, rows): (u16, u16),
    ) -> Result<TerminalSession, crate::attach_worker::AttachFailureKind> {
        use crate::attach_worker::AttachFailureKind;
        // A reattach binds to an EXISTING daemon session by uid; an empty
        // uid (legacy entry) has nothing to attach to — treat as gone.
        if entry.uid.is_empty() {
            return Err(AttachFailureKind::SessionGone);
        }
        // The remote worktree path (the Phase-3 create/add stored it on the
        // workspace). Needed as the attach's working_dir. A missing path is a
        // setup/transient condition, not a gone session — keep retrying.
        let Some(wt) = ws.worktree_path.clone() else {
            return Err(AttachFailureKind::TransportDown);
        };

        let session = match try_attach_via_daemon_with_deps(
            &self.host_pool,
            &entry.uid,
            &ws.id,
            &wt,
            &entry.session_type,
            &entry.label,
            cols,
            rows,
            entry.task_id.as_deref(),
            entry.workflow_run_id.as_deref(),
            entry.workflow_role.as_deref(),
            &entry.host_id,
            // Transcript binding survived on the remote daemon; don't push a
            // (locally-computed, wrong-for-remote) path over it. The daemon's
            // existing binding is authoritative — same as the attached-restore
            // / adoption paths.
            None,
        ) {
            Ok(s) => s,
            Err(e) => {
                let kind = if crate::client_session::attach_failure_is_session_gone(&e) {
                    AttachFailureKind::SessionGone
                } else {
                    AttachFailureKind::TransportDown
                };
                eprintln!(
                    "cm-tui: remote reattach of session {} ({}) on host {} \
                     failed: {} ({:?}; entry preserved for next save)",
                    entry.uid,
                    entry.label,
                    entry.host_id.as_str(),
                    e,
                    kind,
                );
                return Err(kind);
            }
        };

        Ok(Self::build_remote_terminal_session(entry, session))
    }

    /// Build the `TerminalSession` slot for a remote reattach/adopt from its
    /// `ManifestEntry` + an already-opened attach `session`. Split out of
    /// `try_reattach_remote_session` so the OFF-THREAD attach worker can do the
    /// (blocking, tunnel-bound) attach while the MAIN thread does only this
    /// (cheap) slot build when the result comes back.
    pub(super) fn build_remote_terminal_session(
        entry: &ManifestEntry,
        session: crate::session::Session,
    ) -> TerminalSession {
        TerminalSession {
            org: entry.org.clone(),
            model: entry.model.clone(),
            model_source: entry.model_source.clone(),
            starting_model: entry.starting_model.clone().or_else(||entry.model.clone()),
            capacity_downgrade_owner_locked: entry.capacity_downgrade_owner_locked,
            effort: entry.effort.clone(),
            effort_source: entry.effort_source.clone(),
            color: entry.color.clone(),
            uid: entry.uid.clone(),
            label: entry.label.clone(),
            session_type: entry.session_type.clone(),
            session,
            status: SessionStatus::Running,
            idle_since: None,
            last_write_at: None,
            transcript_id: entry.transcript_id.clone(),
            generation: entry.generation,
            // Attached → no local spawn detection (mirrors the
            // `RestoreOutcome::Attached` case in spawn_restored_session).
            pending_jsonl_files: None,
            hidden: entry.hidden,
            idle_timeout_secs: entry.idle_timeout_secs,
            burst_threshold: entry.burst_threshold,
            pending_prompt: None,
            pending_clear: None,
            workflow_run_id: entry.workflow_run_id.clone(),
            workflow_role: entry.workflow_role.clone(),
            continuous_task_id: entry.continuous_task_id.clone(),
            last_delivery: None,
            task_id: entry.task_id.clone(),
            notify_on_idle: entry.notify_on_idle,
            global_perms: entry.global_perms,
            pending_enter: None,
            created_at: Instant::now(),
            managed_by_uid: entry.managed_by_uid.clone(),
            seeded_from_snapshot: entry.seeded_from_snapshot.clone(),
            preserved_last_exit: entry.last_exit.clone(),
            host_id: entry.host_id.clone(),
        }
    }

    /// Phase 4 startup-freeze fix: reattach remote sessions that
    /// `restore_sessions` deferred (their host's dial can block, so it was
    /// kept off the main thread). Called per tick from the main loop; a cheap
    /// no-op once the queue drains.
    ///
    /// For each queued entry we probe the host's tunnel WITHOUT spawning it
    /// (`HostPool::live_socket_path` — no `ensure_alive`); only once it's
    /// already connectable — the per-host `manifest.watch` consumer warmed it
    /// on its own thread — do we reattach, so the main thread never pays the
    /// ~3s tunnel-spawn wait. On a successful reattach the session moves from
    /// `skipped_manifest_entries` into its workspace and we persist the move.
    /// A session-gone failure drops the entry from the retry queue but LEAVES
    /// it preserved in `skipped_manifest_entries` (parity with the synchronous
    /// path's session-gone posture: no retry, no data loss). An entry whose
    /// tunnel never comes up simply stays queued (and preserved) — cheap to
    /// re-probe and never lost.
    /// Production dispatch phase of the deferred remote reattach: for each
    /// queued entry whose tunnel is ALREADY warm (non-blocking probe), hand the
    /// blocking attach to the off-thread `attach_worker` and move it to
    /// `attaching` (in-flight). Cold tunnels / missing workspaces stay queued;
    /// closed workspaces drop (their raw entry rides on disk). The ready
    /// sessions are bound by `drain_attach_results`.
    fn dispatch_deferred_remote_attaches(&mut self) {
        let now = Instant::now();
        let (cols, rows) = self.last_term_size;
        let active_run_ids: std::collections::HashSet<String> = self
            .workflow_runs
            .iter()
            .map(|r| r.run_id.clone())
            .collect();
        let mut pending = std::mem::take(&mut self.pending_remote_reattach);
        let focused = match &self.cursor {
            Cursor::Session(wi, si) => self.workspaces.get(*wi).and_then(|w| w.sessions.get(*si))
                .map(|s| session_key(&s.host_id, &s.uid)),
            _ => None,
        };
        pending.sort_by_key(|p| focused.as_ref() != Some(&session_key(&p.entry.host_id, &p.entry.uid)));
        let mut still_pending: Vec<PendingRemoteReattach> = Vec::new();
        // Count unfinished work ACROSS ticks, not just this tick's dispatches.
        // Remaining requests stay here so focus changes can reprioritize them.
        let mut in_flight = std::collections::HashMap::new();
        for p in self.attaching.values() {
            *in_flight.entry(p.entry.host_id.clone()).or_insert(0usize) += 1;
        }
        for p in pending {
            let key = session_key(&p.entry.host_id, &p.entry.uid);
            if self.attaching.contains_key(&key) {
                continue;
            }
            // NOTE: no `live_socket_path` gate here (removed in
            // `cm/fix-frozen-remote-session`). That non-blocking probe never
            // respawns a dead tunnel, and the only code that does
            // (`ensure_alive`) was reachable ONLY from the off-thread watch
            // consumers — so while the tunnel was down/respawning the drain
            // gated off and could not self-heal, waiting on a 30s-backed-off
            // consumer. Dispatching to the worker (which re-warms via
            // `for_host`) makes the reattach path itself rebuild the tunnel.
            let Some(ws_idx) = self.workspaces.iter().position(|w| w.id == p.ws_id) else {
                still_pending.push(p);
                continue;
            };
            if self.workspaces[ws_idx].is_closed {
                continue;
            }
            // Retry throttle: don't re-dispatch the SAME session faster than the
            // retry interval — applies to a reconnecting slot AND a
            // restore-deferred fresh attach (both carry `attempts` /
            // `last_attempt_at`), so a genuinely-gone session can't burn an
            // attach dispatch every tick. First attempt has `last_attempt_at`
            // None → not throttled.
            if let Some(last) = p.last_attempt_at {
                if now.duration_since(last) < self.reattach_retry_interval(&p.entry.host_id, &p.entry.uid) {
                    still_pending.push(p);
                    continue;
                }
            }
            let Some(worktree) = self.workspaces[ws_idx].worktree_path.clone() else {
                still_pending.push(p);
                continue;
            };
            if self.attaching.len() >= crate::attach_worker::ATTACH_WORKERS
                || in_flight.get(&p.entry.host_id).copied().unwrap_or(0)
                    >= crate::attach_worker::ATTACHES_PER_HOST
            {
                still_pending.push(p);
                continue;
            }
            let cleaned = untag_stale_workflow(&p.entry, &active_run_ids);
            let entry_for_attach = cleaned.unwrap_or_else(|| p.entry.clone());
            let req = crate::attach_worker::AttachRequest {
                request_id: p.request_id,
                ws_id: p.ws_id.clone(),
                entry: entry_for_attach,
                worktree,
                cols,
                rows,
                attempts: p.attempts,
                how: self.attach_how(&p.entry),
            };
            let dispatched = self
                .attach_worker
                .as_ref()
                .map(|w| w.request(req))
                .unwrap_or(false);
            if dispatched {
                *in_flight.entry(p.entry.host_id.clone()).or_insert(0) += 1;
                self.attaching.insert(key, p);
            } else {
                still_pending.push(p); // worker gone — retry next tick
            }
        }
        self.pending_remote_reattach = still_pending;
    }

    /// Bind the results the off-thread `attach_worker` produced. Called per
    /// main-loop tick (non-blocking `try_iter`). On success: rebind an existing
    /// (reconnecting) slot in place, or create a new slot. On failure: re-queue
    /// for retry, or — past the reconnect cap — mark the slot exited.
    pub fn drain_attach_results(&mut self) {
        self.apply_scroll_after_load();
        let results: Vec<crate::attach_worker::AttachResult> = match self.attach_worker.as_ref()
        {
            Some(w) => w.result_rx.try_iter().collect(),
            None => return,
        };
        if results.is_empty() {
            return;
        }
        let mut changed = false;
        for mut result in results {
            let key = session_key(&result.entry.host_id, &result.entry.uid);
            // Closing/reopening a pane can leave an old worker finishing after
            // a NEW request for the same UID. Never remove or bind that request.
            if !self
                .attaching
                .get(&key)
                .is_some_and(|p| p.request_id == result.request_id)
            {
                continue;
            }
            let queued = self.attaching.remove(&key);
            // Preferences may have arrived while the worker was attaching.
            // Keep its cleaned workflow tags, but bind the current preferences.
            if let Some(queued) = &queued {
                cm_daemon::resume_identity::Preferences::from_entry(&queued.entry)
                    .apply(&mut result.entry);
            }
            if !self
                .workspaces
                .iter()
                .any(|w| w.id == result.ws_id && !w.is_closed)
            {
                self.reconnecting_sessions.remove(&key);
                continue;
            }
            match result.session {
                Some(session) => {
                    // Record the tunnel generation this stream was dialed under
                    // (captured on the worker thread) so the stale-generation
                    // watchdog can re-queue it when the tunnel is later
                    // replaced. Fall back to a live read if the worker didn't
                    // supply one.
                    let gen = result.tunnel_generation.unwrap_or_else(|| {
                        self.host_pool.tunnel_generation(&result.entry.host_id)
                    });
                    self.attached_tunnel_generation
                        .insert(key.clone(), gen);
                    self.note_reattached(&result.entry.host_id, &result.entry.uid);
                    let full_ring = !session.history_deferred && !session.resumed;
                    // Bind by uid across ALL workspaces, not just `result.ws_id`.
                    // A daemon session is unique by uid, so if a slot for it
                    // already exists ANYWHERE (a reconnect, or a stray duplicate
                    // that split into another synthetic workspace), rebind that
                    // slot in place rather than pushing a second one.
                    let existing =
                        self.workspaces.iter().enumerate().find_map(|(wi, w)| {
                            w.sessions
                                .iter()
                                .position(|s| s.uid == result.entry.uid && s.host_id == result.entry.host_id)
                                .map(|si| (wi, si))
                        });
                    if session.resumed && existing.is_none() {
                        // It continues a pane's terminal that is gone.
                        continue;
                    }
                    if let Some((wi, si)) = existing {
                        // Reconnect: rebind the PTY in place, preserving slot
                        // metadata. Dropping the old dead `Session` only sends
                        // `Msg::Shutdown` — it does NOT kill the daemon session.
                        let slot = &mut self.workspaces[wi].sessions[si];
                        let mut session = session;
                        if session.resumed {
                            // Same terminal, same scrollback state.
                            session.history_deferred = slot.session.history_deferred;
                        }
                        slot.session = session;
                        slot.set_status(SessionStatus::Running);
                        self.reconnecting_sessions.remove(&key);
                        if !self.unknown_session_preferences.contains(&(result.entry.host_id.clone(), result.entry.uid.clone())) {
                            self.remove_skipped_session(&result.entry.host_id, &result.entry.uid);
                        }
                        self.history_fetch_bound(&result.entry.host_id, &result.entry.uid, full_ring);
                        changed = true;
                    } else if let Some(ws_idx) =
                        self.workspaces.iter().position(|w| w.id == result.ws_id)
                    {
                        let ts =
                            Self::build_remote_terminal_session(&result.entry, session);
                        self.workspaces[ws_idx].sessions.push(ts);
                        if !self.unknown_session_preferences.contains(&(result.entry.host_id.clone(), result.entry.uid.clone())) {
                            self.remove_skipped_session(&result.entry.host_id, &result.entry.uid);
                        }
                        changed = true;
                    }
                    // else: workspace vanished — drop the fresh session.
                }
                None => {
                    if let Some(mut p) = queued {
                        p.last_attempt_at = Some(Instant::now());
                        // Only a daemon-confirmed NotFound (SessionGone) burns
                        // the give-up budget. TransportDown (tunnel down /
                        // respawning, connect refused, RPC I/O timeout, any
                        // non-NotFound code) means the daemon session is almost
                        // certainly still alive — keep the slot reconnecting and
                        // retry indefinitely (the worker re-warms the tunnel on
                        // the next dispatch), so a deploy restart or tunnel churn
                        // never settles a live session to `exited`.
                        // A uid CM is bringing straight back (rotation /
                        // handoff) is in its gap, not gone.
                        let session_gone = matches!(
                            result.failure,
                            Some(crate::attach_worker::AttachFailureKind::SessionGone)
                        ) && !self.respawn_pending(&result.entry.host_id, &result.entry.uid);
                        if !session_gone {
                            self.note_reattach_failed(&result.entry.host_id, &result.entry.uid);
                            if self.history_fetch_failed(&result.entry.host_id, &result.entry.uid) {
                                self.pending_remote_reattach.push(p);
                            }
                            continue;
                        }
                        p.attempts = p.attempts.saturating_add(1);
                        let reconnecting =
                            self.reconnecting_sessions.contains(&key);
                        if p.attempts >= REMOTE_REATTACH_MAX_ATTEMPTS {
                            // Bound reached → stop retrying (both a reconnecting
                            // slot AND a restore-deferred fresh attach — pre-fix
                            // a fresh attach re-queued FOREVER, spinning on a
                            // genuinely-gone session). An agent-spawned entry is
                            // SETTLED (tombstoned, unpinned — see
                            // `settle_gone_agent_entry`). Otherwise a
                            // reconnecting slot settles to `exited`; a fresh entry
                            // has no slot — drop it from the queue, leaving the
                            // raw entry preserved in `skipped_manifest_entries`
                            // (rides on disk).
                            if self.settle_gone_agent_entry(&p.ws_id, &p.entry) {
                                self.clamp_cursor();
                            } else if reconnecting {
                                if let Some(ws_idx) =
                                    self.workspaces.iter().position(|w| w.id == p.ws_id)
                                {
                                    if let Some(idx) = self.workspaces[ws_idx]
                                        .sessions
                                        .iter()
                                        .position(|s| s.uid == p.entry.uid && s.host_id == p.entry.host_id)
                                    {
                                        self.workspaces[ws_idx].sessions[idx]
                                            .session
                                            .exited = true;
                                    }
                                }
                                self.reconnecting_sessions.remove(&key);
                            } else if !self.retire_gone_skipped_entry(&p.ws_id, &p.entry) {
                                eprintln!(
                                    "cm-tui: deferred remote reattach of session {} \
                                     on host {} gave up after {} attempts (session \
                                     gone; entry preserved in skipped)",
                                    p.entry.uid,
                                    p.entry.host_id.as_str(),
                                    p.attempts,
                                );
                            }
                            changed = true;
                        } else {
                            self.pending_remote_reattach.push(p);
                        }
                    }
                }
            }
        }
        if changed {
            self.needs_redraw = true;
            self.save_session_manifest();
        }
    }

    /// How to attach `entry`. Remote panes ask for the visible screen only;
    /// their scrollback loads when Owner scrolls up (`load_deferred_history`),
    /// and local attaches cost nothing and keep the whole ring. A pane that
    /// still has its terminal resumes it from where its stream stopped, so a
    /// brief drop costs only the bytes it missed.
    fn attach_how(&self, entry: &ManifestEntry) -> crate::client_session::AttachHow {
        let full = self.history_fetches.contains_key(&session_key(&entry.host_id, &entry.uid));
        let resume = (!full)
            .then(|| {
                self.workspaces
                    .iter()
                    .flat_map(|w| w.sessions.iter())
                    .find(|s| s.uid == entry.uid && s.host_id == entry.host_id)
                    .and_then(|s| s.session.resume_from())
            })
            .flatten();
        crate::client_session::AttachHow {
            screen: entry.host_id != cm_daemon::host_id::HostId::local() && !full,
            resume,
        }
    }

    /// How long `uid` waits between reattach attempts (see
    /// [`reattach_backoff_delay`]); the focused pane is capped lower.
    pub(super) fn reattach_retry_interval(&self, host: &cm_daemon::host_id::HostId, uid: &str) -> Duration {
        let strikes = self.reattach_backoff.get(&session_key(host, uid)).map_or(0, |b| b.strikes);
        let wait = reattach_backoff_delay(uid, strikes);
        let focused = match &self.cursor {
            Cursor::Session(wi, si) => self.workspaces.get(*wi).and_then(|w| w.sessions.get(*si))
                .is_some_and(|ts| &ts.host_id == host && ts.uid == uid),
            _ => false,
        };
        if focused {
            wait.min(REMOTE_REATTACH_FOCUSED_MAX_WAIT)
        } else {
            wait
        }
    }

    /// A reattach attempt failed without reaching the session.
    pub(super) fn note_reattach_failed(&mut self, host: &cm_daemon::host_id::HostId, uid: &str) {
        let b = self.reattach_backoff.entry(session_key(host, uid)).or_default();
        b.strikes = b.strikes.saturating_add(1);
    }

    /// A reattach produced a live stream.
    pub(super) fn note_reattached(&mut self, host: &cm_daemon::host_id::HostId, uid: &str) {
        // A live stream ends any rotation/handoff gap.
        self.respawning.remove(&session_key(host, uid));
        self.reattach_backoff.entry(session_key(host, uid)).or_default().attached_at =
            Some(Instant::now());
    }

    /// An attached stream died on its own (EOF, hangup, tunnel replaced).
    /// A short-lived stream is a strike; a long-lived one resets the backoff.
    pub(super) fn note_stream_lost(&mut self, host: &cm_daemon::host_id::HostId, uid: &str) {
        let b = self.reattach_backoff.entry(session_key(host, uid)).or_default();
        let healthy = b
            .attached_at
            .take()
            .map_or(true, |at| at.elapsed() >= REMOTE_STREAM_STABLE_AFTER);
        b.strikes = if healthy { 0 } else { b.strikes.saturating_add(1) };
    }

    /// Mark a daemon-attached session's slot `reconnecting` and enqueue it
    /// into the deferred-reattach flow (idempotent per uid). Host-agnostic
    /// since DESIGN_SEAMLESS_RESTART phase 5: LOCAL rows arrive here when the
    /// daemon re-execs (every attach socket EOFs with no `End` frame), remote
    /// rows on tunnel death — same recovery either way. Shared by the
    /// transport-EOF exit path (`drain_pty_events`) and the tunnel-generation
    /// watchdog (`requeue_stale_generation_remote_sessions`) so both route
    /// into the exact same machinery. `reason` is logged. Returns true if it
    /// NEWLY enqueued the uid (so the caller can set `needs_redraw`); false if
    /// the uid was already queued.
    pub(super) fn requeue_remote_reconnect(&mut self, wi: usize, si: usize, reason: &str) -> bool {
        let ws_id = self.workspaces[wi].id.clone();
        let entry = self.workspaces[wi].sessions[si].to_manifest_entry();
        let key = session_key(&entry.host_id, &entry.uid);
        self.reconnecting_sessions.insert(key.clone());
        // Drop the stale generation record — it's re-recorded on the next
        // successful attach. Without this the watchdog would re-fire for this
        // uid every tick until the reattach lands.
        self.attached_tunnel_generation.remove(&key);
        if self
            .pending_remote_reattach
            .iter()
            .any(|p| p.entry.uid == entry.uid && p.entry.host_id == entry.host_id)
            || self.attaching.contains_key(&key)
        {
            return false;
        }
        let strikes = self.reattach_backoff.get(&key).map_or(0, |b| b.strikes);
        eprintln!(
            "cm-tui: remote session {} ({}) on host {} lost its attach stream \
             ({}) — marking reconnecting and requeuing for reattach{}",
            entry.uid,
            entry.label,
            entry.host_id.as_str(),
            reason,
            if strikes > 0 {
                format!(" in {:?} (strike {strikes})", self.reattach_retry_interval(&entry.host_id, &entry.uid))
            } else {
                String::new()
            },
        );
        let mut pending = PendingRemoteReattach::new(ws_id, entry);
        if strikes > 0 {
            // Back off: the stream died soon after attaching.
            pending.last_attempt_at = Some(Instant::now());
        }
        self.pending_remote_reattach.push(pending);
        true
    }

    /// Catch an attach stream that's dead but that never produced a clean
    /// EOF — the half-open freeze (renders stale, normal indicator, dead to
    /// input; `transport_eof` never fires because there's no `read()==0`, and
    /// alacritty's EventLoop can spin on the fd's `POLLHUP`). Three
    /// triggers per attached remote session:
    ///
    ///   - **S5 socket HUP** — `session.attach_socket_hung_up()` polls the
    ///     dup'd attach fd for `POLLHUP`/`POLLERR`. This is direct + fast (<1
    ///     tick after the tunnel process dies) and is the same fd the spinning
    ///     EventLoop can't act on. On a hit we `request_shutdown` the EventLoop
    ///     to STOP the spin immediately, then re-queue.
    ///   - **S3 stale generation** — the session's dialed-under tunnel
    ///     generation is behind the host's current one (its tunnel was replaced
    ///     under it). Catches the case where the fd hasn't HUP'd yet but a
    ///     respawn already happened. SSH keepalives can trigger a respawn,
    ///     but do not prove application data is flowing.
    ///   - **Negotiated heartbeat** — no inbound bytes for 45 seconds after
    ///     the daemon has acknowledged its 10-second heartbeat.
    ///
    /// All re-queue through the same path a transport EOF takes. Un-recorded
    /// live sessions are baselined at the current generation (safety net for
    /// attach paths that don't record explicitly). Cheap: one non-blocking
    /// `poll`, one HashMap lookup and a short progress lock per session per tick.
    ///
    /// LOCAL daemon-attached rows get S5 and negotiated heartbeat probes
    /// (DESIGN_SEAMLESS_RESTART phase 5): a daemon re-exec closes every
    /// attach socket, and when alacritty's EventLoop spins on the `POLLHUP`
    /// instead of reading the EOF (the exact half-open shape S5 was built
    /// for — observed in the phase-5 e2e), this probe is what routes the
    /// row into the reconnect flow. S3 is tunnel machinery and doesn't
    /// apply (no tunnel; the local generation is always 0), so local uids
    /// stay out of the generation records entirely. Truly-local-PTY
    /// sessions have no `attach_hup_fd` and are never touched.
    pub fn requeue_stale_generation_remote_sessions(&mut self) {
        let local = cm_daemon::host_id::HostId::local();
        // (wi, si, reason). HUP wins the label over a heartbeat timeout or
        // stale tunnel generation.
        let mut dead: Vec<(usize, usize, &'static str)> = Vec::new();
        let mut baseline: Vec<(SessionKey, u64)> = Vec::new();
        for wi in 0..self.workspaces.len() {
            if self.workspaces[wi].is_closed {
                continue;
            }
            for si in 0..self.workspaces[wi].sessions.len() {
                let ts = &self.workspaces[wi].sessions[si];
                if ts.uid.is_empty() || ts.session.exited {
                    continue;
                }
                let is_local = ts.host_id == local;
                let uid = ts.uid.clone();
                let host = ts.host_id.clone();
                let key = session_key(&host, &uid);
                // S5: probe the attach socket for POLLHUP/POLLERR while we hold
                // the borrow (cheap non-blocking poll of the dup'd fd).
                let hung_up = ts.session.attach_socket_hung_up();
                let stalled = ts.session.attach_progress.as_ref().is_some_and(|p| {
                    p.lock().unwrap_or_else(|e| e.into_inner()).elapsed() >= std::time::Duration::from_secs(45)
                });
                // A session already in the reconnect flow is handled there.
                if self.reconnecting_sessions.contains(&key) {
                    continue;
                }
                // Local rows have no tunnel, so
                // no generation record and no S3 arm.
                if is_local {
                    if hung_up {
                        dead.push((wi, si, "socket hangup (POLLHUP)"));
                    } else if stalled {
                        dead.push((wi, si, "attach heartbeat timed out"));
                    }
                    continue;
                }
                let current = self.host_pool.tunnel_generation(&host);
                let stale_gen = matches!(
                    self.attached_tunnel_generation.get(&key),
                    Some(&recorded) if current > recorded,
                );
                if hung_up {
                    dead.push((wi, si, "socket hangup (POLLHUP)"));
                } else if stalled {
                    dead.push((wi, si, "attach heartbeat timed out"));
                } else if stale_gen {
                    dead.push((wi, si, "tunnel replaced (no EOF)"));
                } else if !self.attached_tunnel_generation.contains_key(&key) {
                    baseline.push((key, current));
                }
            }
        }
        for (key, gen) in baseline {
            self.attached_tunnel_generation.insert(key, gen);
        }
        let mut changed = false;
        for (wi, si, reason) in dead {
            let uid = self.workspaces[wi].sessions[si].uid.clone();
            let host = self.workspaces[wi].sessions[si].host_id.clone();
            if !self.reconnecting_sessions.contains(&session_key(&host, &uid)) {
                self.note_stream_lost(&host, &uid);
            }
            // S5: stop the spinning EventLoop NOW (it's burning a core on the
            // dead fd's POLLHUP) rather than waiting for the reattach to drop
            // it. request_shutdown leaves the slot intact for the rebind.
            self.workspaces[wi].sessions[si].session.request_shutdown();
            self.workspaces[wi].sessions[si].set_status(SessionStatus::Idle);
            if self.requeue_remote_reconnect(wi, si, reason) {
                changed = true;
            }
        }
        if changed {
            self.needs_redraw = true;
        }
    }

    pub fn drain_deferred_remote_reattach(&mut self) {
        if self.pending_remote_reattach.is_empty() {
            return;
        }
        // PRODUCTION: dispatch attaches to the off-thread worker so a slow
        // tunnel never blocks the main thread; the ready sessions are bound by
        // `drain_attach_results`. The inline body below is the SYNCHRONOUS
        // fallback used by tests (which build `App` with no `attach_worker`).
        if self.attach_worker.is_some() {
            self.dispatch_deferred_remote_attaches();
            return;
        }
        let now = Instant::now();
        let (cols, rows) = self.last_term_size;
        // Parity with the synchronous restore path: clear stale workflow tags
        // before reattach so a Detached/Done run isn't pushed to the remote
        // daemon. Recomputed here (vs. threaded from restore) so it reflects
        // the run set at reattach time.
        let active_run_ids: std::collections::HashSet<String> = self
            .workflow_runs
            .iter()
            .map(|r| r.run_id.clone())
            .collect();
        let pending = std::mem::take(&mut self.pending_remote_reattach);
        let mut still_pending: Vec<PendingRemoteReattach> = Vec::new();
        let mut reattached_any = false;
        // Throttle: at most ONE remote attach per drain call (per main-loop
        // tick). The attach itself is a synchronous ~1-2s round-trip over the
        // (possibly slow) tunnel, so a burst of pending sessions — e.g. a
        // continuous orchestrator plus its just-spawned agents all surfacing on
        // first connect — would freeze the UI for SECONDS if attached together.
        // One-per-tick keeps the app interactive (input is handled between
        // ticks); the rest stay queued and attach on subsequent ticks.
        let mut attached_one = false;
        for p in pending {
            let key = session_key(&p.entry.host_id, &p.entry.uid);
            // Non-blocking liveness probe. `live_socket_path` never calls
            // `ensure_alive`, so the MAIN thread can't trigger a tunnel spawn;
            // it returns `Some` only after the consumer thread brought the
            // tunnel up. Keep the entry queued until then.
            if self.host_pool.live_socket_path(&p.entry.host_id).is_none() {
                still_pending.push(p);
                continue;
            }
            let Some(ws_idx) =
                self.workspaces.iter().position(|w| w.id == p.ws_id)
            else {
                // Workspace not present (yet); keep retrying.
                still_pending.push(p);
                continue;
            };
            // The pending window can outlive a user CLOSING this workspace
            // (and is effectively unbounded while the remote host is down), so
            // the workspace may now be closed even though restore only queued
            // OPEN workspaces. Never resurrect a live session into a workspace
            // the user explicitly closed: drop the retry but LEAVE the raw
            // entry in `skipped_manifest_entries` — closed workspaces ride
            // their entries on disk (the save path serializes the closed
            // workspace's skipped entries), so this is no data loss.
            if self.workspaces[ws_idx].is_closed {
                continue;
            }
            // One attach per tick (see `attached_one` above) — defer the rest.
            if attached_one {
                still_pending.push(p);
                continue;
            }
            // A live slot with this uid already exists. Two cases:
            if let Some(existing_idx) = self.workspaces[ws_idx]
                .sessions
                .iter()
                .position(|s| s.uid == p.entry.uid && s.host_id == p.entry.host_id)
            {
                // Case A — RECONNECTING slot: its attach stream died
                // and `drain_pty_events` kept the slot + requeued it.
                // Rebind the PTY IN PLACE: swap the freshly-attached
                // live `Session` into the existing slot, preserving
                // all the user's slot metadata (label, transcript
                // binding, workflow tags, pending prompts). Dropping
                // the old dead-EventLoop `Session` just best-effort
                // sends `Msg::Shutdown` (see `impl Drop for Session`)
                // — it does NOT issue a daemon `kill_session`, so the
                // daemon-side PTY the fresh attach binds to is the
                // SAME still-running session. This is the seamless,
                // no-work-lost recovery.
                if self.reconnecting_sessions.contains(&key) {
                    // Throttle: the main loop ticks far faster (~1ms idle)
                    // than we should retry a network reattach. Skip — but KEEP
                    // queued + reconnecting — until the retry interval elapses
                    // since the last attempt.
                    if let Some(last) = p.last_attempt_at {
                        if now.duration_since(last)
                            < self.reattach_retry_interval(&p.entry.host_id, &p.entry.uid)
                        {
                            still_pending.push(p);
                            continue;
                        }
                    }
                    let cleaned = untag_stale_workflow(&p.entry, &active_run_ids);
                    let entry_for_attach = cleaned.as_ref().unwrap_or(&p.entry);
                    attached_one = true; // this tick's one attach (see throttle)
                    let outcome = {
                        let ws_ref = &self.workspaces[ws_idx];
                        self.try_reattach_remote_session(
                            entry_for_attach,
                            ws_ref,
                            (cols, rows),
                        )
                    };
                    match outcome {
                        Ok(fresh) => {
                            {
                                let slot = &mut self.workspaces[ws_idx]
                                    .sessions[existing_idx];
                                slot.session = fresh.session;
                                slot.set_status(SessionStatus::Running);
                            }
                            self.reconnecting_sessions.remove(&key);
                            self.attached_tunnel_generation.insert(
                                key.clone(),
                                self.host_pool.tunnel_generation(&p.entry.host_id),
                            );
                            self.note_reattached(&p.entry.host_id, &p.entry.uid);
                            reattached_any = true;
                            eprintln!(
                                "cm-tui: remote session {} ({}) on host {} \
                                 reattached after transport recovery (attempt {})",
                                p.entry.uid,
                                p.entry.label,
                                p.entry.host_id.as_str(),
                                p.attempts + 1,
                            );
                        }
                        Err(crate::attach_worker::AttachFailureKind::TransportDown) => {
                            // Transport hiccup (tunnel down/respawning, connect
                            // refused, RPC I/O timeout) — the daemon session is
                            // almost certainly still alive. Keep the slot
                            // reconnecting and retry WITHOUT burning the give-up
                            // budget, so a deploy restart / tunnel churn never
                            // settles a live session to `exited`. Giving up here
                            // would reintroduce the freeze.
                            eprintln!(
                                "cm-tui: reattach for remote session {} ({}) on \
                                 host {} failed (transport down) — keeping \
                                 reconnecting, will retry",
                                p.entry.uid,
                                p.entry.label,
                                p.entry.host_id.as_str(),
                            );
                            self.note_reattach_failed(&p.entry.host_id, &p.entry.uid);
                            still_pending.push(PendingRemoteReattach {
                                last_attempt_at: Some(now),
                                ..p
                            });
                        }
                        Err(crate::attach_worker::AttachFailureKind::SessionGone)
                            if self.respawn_pending(&p.entry.host_id, &p.entry.uid) =>
                        {
                            // CM is bringing it straight back: keep trying.
                            still_pending.push(PendingRemoteReattach {
                                last_attempt_at: Some(now),
                                ..p
                            });
                        }
                        Err(crate::attach_worker::AttachFailureKind::SessionGone) => {
                            // The daemon reached us and reported NotFound — the
                            // session is genuinely gone. Count toward the cap;
                            // at the cap settle the slot to `exited` (revivable
                            // via A-r).
                            let attempts = p.attempts + 1;
                            if attempts >= REMOTE_REATTACH_MAX_ATTEMPTS {
                                if self.settle_gone_agent_entry(&p.ws_id, &p.entry) {
                                    self.clamp_cursor();
                                    reattached_any = true;
                                    continue;
                                }
                                {
                                    let slot = &mut self.workspaces[ws_idx]
                                        .sessions[existing_idx];
                                    slot.session.exited = true;
                                }
                                self.reconnecting_sessions.remove(&key);
                                reattached_any = true;
                                eprintln!(
                                    "cm-tui: reconnecting remote session {} ({}) \
                                     on host {} gone after {} attempts — marking \
                                     exited",
                                    p.entry.uid,
                                    p.entry.label,
                                    p.entry.host_id.as_str(),
                                    attempts,
                                );
                            } else {
                                still_pending.push(PendingRemoteReattach {
                                    attempts,
                                    last_attempt_at: Some(now),
                                    ..p
                                });
                            }
                        }
                    }
                    continue;
                }
                // Case B — already surfaced by another path (e.g. the
                // manifest.watch adoption). Don't double-add; just
                // retire the preserved copy.
                if !self.unknown_session_preferences.contains(&(p.entry.host_id.clone(), p.entry.uid.clone())) {
                    self.remove_skipped_session(&p.entry.host_id, &p.entry.uid);
                }
                continue;
            }
            // Retry throttle (parity with Case A + the off-thread dispatcher):
            // don't re-attempt a restore-deferred fresh attach faster than the
            // interval — keep it queued. First attempt has `last_attempt_at`
            // None → not throttled.
            if let Some(last) = p.last_attempt_at {
                if now.duration_since(last) < REMOTE_REATTACH_RETRY_INTERVAL {
                    still_pending.push(p);
                    continue;
                }
            }
            let cleaned = untag_stale_workflow(&p.entry, &active_run_ids);
            let entry_for_attach = cleaned.as_ref().unwrap_or(&p.entry);
            // The tunnel is warm (gated above), so `for_host` inside the helper
            // resolves the socket without a spawn wait. Two simultaneous
            // immutable borrows of `self` (the helper + the `&Workspace` arg)
            // are fine; the owned `Option<TerminalSession>` outlives them.
            attached_one = true; // this tick's one attach (see throttle)
            let outcome = {
                let ws_ref = &self.workspaces[ws_idx];
                self.try_reattach_remote_session(entry_for_attach, ws_ref, (cols, rows))
            };
            match outcome {
                Ok(ts) => {
                    self.workspaces[ws_idx].sessions.push(ts);
                    self.note_reattached(&p.entry.host_id, &p.entry.uid);
                    if !self.unknown_session_preferences.contains(&(p.entry.host_id.clone(), p.entry.uid.clone())) {
                        self.remove_skipped_session(&p.entry.host_id, &p.entry.uid);
                    }
                    self.attached_tunnel_generation.insert(
                        key.clone(),
                        self.host_pool.tunnel_generation(&p.entry.host_id),
                    );
                    reattached_any = true;
                }
                Err(crate::attach_worker::AttachFailureKind::TransportDown) => {
                    // Transport hiccup (tunnel down/respawning, connect refused,
                    // RPC I/O timeout) — the daemon session is almost certainly
                    // alive. Keep retrying WITHOUT burning the give-up budget so
                    // an offline/churning host never strands a live restore-
                    // deferred session; the raw entry stays in
                    // `skipped_manifest_entries` meanwhile.
                    still_pending.push(PendingRemoteReattach {
                        last_attempt_at: Some(now),
                        ..p
                    });
                }
                Err(crate::attach_worker::AttachFailureKind::SessionGone)
                    if self.respawn_pending(&p.entry.host_id, &p.entry.uid) =>
                {
                    still_pending.push(PendingRemoteReattach {
                        last_attempt_at: Some(now),
                        ..p
                    });
                }
                Err(crate::attach_worker::AttachFailureKind::SessionGone) => {
                    // The daemon reported NotFound — genuinely gone. Count toward
                    // the cap; at the cap drop the queue entry (the raw entry is
                    // preserved in `skipped_manifest_entries`, rides on disk).
                    let attempts = p.attempts + 1;
                    if attempts >= REMOTE_REATTACH_MAX_ATTEMPTS {
                        if self.settle_gone_agent_entry(&p.ws_id, &p.entry) {
                            self.clamp_cursor();
                            reattached_any = true;
                            continue;
                        }
                        if self.retire_gone_skipped_entry(&p.ws_id, &p.entry) {
                            reattached_any = true;
                            continue;
                        }
                        eprintln!(
                            "cm-tui: deferred remote reattach of session {} ({}) \
                             on host {} gave up after {} attempts (session gone; \
                             entry preserved for next save)",
                            p.entry.uid,
                            p.entry.label,
                            p.entry.host_id.as_str(),
                            attempts,
                        );
                    } else {
                        still_pending.push(PendingRemoteReattach {
                            attempts,
                            last_attempt_at: Some(now),
                            ..p
                        });
                    }
                }
            }
        }
        self.pending_remote_reattach = still_pending;
        if reattached_any {
            self.needs_redraw = true;
            // Persist the skipped → live move so a restart before the next
            // natural save doesn't re-defer a session that's now attached.
            self.save_session_manifest();
        }
    }

    /// Drop the preserved copy of a manifest entry (matched by host and uid) from
    /// `skipped_manifest_entries[ws_id]`, removing the workspace bucket if it
    /// empties. Used by `drain_deferred_remote_reattach` once an entry is
    /// reattached into live state, so the save path doesn't double-write it
    /// (once from `ws.sessions`, once from the skipped list).
    /// A daemon-confirmed-gone entry at the give-up cap. For an
    /// AGENT-SPAWNED, non-workflow entry the daemon's `NotFound` is the
    /// final word (its owner killed it; the 5s adopt poll would re-adopt
    /// it if it ever came back), so settle it: tombstone it onto its
    /// workspace (any live slot removed, `read_session_output` still
    /// served), drop it from `skipped_manifest_entries`, and forget its
    /// reconnect bookkeeping. That unpins the `agent: <label>` marker
    /// from `reap_spent_workspaces`'s attach-pending exemption — pre-fix
    /// a given-up entry stayed "preserved in skipped" forever, so every
    /// killed momentum-detective worker left an EMPTY `agent: detective-*`
    /// header on the sidebar after a TUI restart (the daemon had long
    /// dropped it; nothing could ever reattach). Also settle scheduler-owned
    /// incarnations and saved exits of Done tasks: these can lack managed_by.
    /// Other user-owned entries are retired to a closed session by
    /// `retire_gone_skipped_entry`; workflow entries keep the preserve
    /// behavior.
    /// Returns true when the entry was settled.
    fn push_entry_tombstone(ws: &mut Workspace, entry: &cm_daemon::manifest::ManifestEntry) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        ws.tombstones.retain(|t| t.uid != entry.uid || t.entry.as_ref()
            .is_none_or(|saved| saved.host_id != entry.host_id));
        ws.tombstones.push(cm_daemon::manifest::SessionTombstone {
            entry: Some(entry.clone()),
            uid: entry.uid.clone(),
            managed_by_uid: entry.managed_by_uid.clone(),
            label: entry.label.clone(),
            session_type: entry.session_type.clone(),
            task_id: entry.task_id.clone(),
            last_transcript_id: entry.transcript_id.clone(),
            worktree_path: ws.worktree_path.clone(),
            generation: entry.generation,
            exited_at: entry.last_exit.as_ref().map_or(now, |exit| exit.exited_at),
        });
    }

    /// A restore-deferred entry (no pane) that a reachable daemon has
    /// answered NotFound for through the whole give-up budget. Before
    /// 2026-10-16 it stayed in `skipped_manifest_entries` and gave up again
    /// on every TUI start: 13 such entries cost ~200 attach RPCs per start
    /// and most of the log. Retire it to a closed session in its workspace
    /// instead — A-O still restores it. Workflow entries keep the preserve
    /// behavior (the workflow engine owns them).
    fn retire_gone_skipped_entry(
        &mut self,
        ws_id: &str,
        entry: &cm_daemon::manifest::ManifestEntry,
    ) -> bool {
        if entry.workflow_run_id.is_some() {
            return false;
        }
        let Some(ws_idx) = self.workspaces.iter().position(|w| w.id == ws_id) else {
            return false;
        };
        if self.workspaces[ws_idx].sessions.iter().any(|s| s.uid == entry.uid && s.host_id == entry.host_id) {
            return false;
        }
        Self::push_entry_tombstone(&mut self.workspaces[ws_idx], entry);
        self.remove_skipped_entry(ws_id, &entry.host_id, &entry.uid);
        eprintln!(
            "cm-tui: session {} ({}) on host {} is gone on the daemon — retired to a \
             closed session (A-O restores it)",
            entry.uid,
            entry.label,
            entry.host_id.as_str(),
        );
        true
    }

    fn settle_gone_agent_entry(
        &mut self,
        ws_id: &str,
        entry: &cm_daemon::manifest::ManifestEntry,
    ) -> bool {
        let completed_exit = entry.last_exit.is_some()
            && entry.task_id.as_ref().is_some_and(|id| self.sidebar_done_task_ids.contains(id));
        if entry.workflow_run_id.is_some()
            || (entry.managed_by_uid.is_none()
                && entry.continuous_task_id.is_none()
                && !completed_exit)
        {
            return false;
        }
        let Some(ws_idx) = self.workspaces.iter().position(|w| w.id == ws_id) else {
            return false;
        };
        let uid = entry.uid.clone();
        let had_slot = self.workspaces[ws_idx]
            .sessions
            .iter()
            .any(|s| s.uid == uid && s.host_id == entry.host_id);
        if had_slot {
            // Live (reconnecting) slot: the shared removal helper tombstones
            // from the slot itself and clears reconnect state.
            let target = uid.clone();
            self.tombstone_and_remove(ws_idx, |ts| ts.uid == target && ts.host_id == entry.host_id);
        } else {
            Self::push_entry_tombstone(&mut self.workspaces[ws_idx], entry);
        }
        self.remove_skipped_entry(ws_id, &entry.host_id, &uid);
        self.forget_reconnect_state_for_host(&entry.host_id, &uid);
        eprintln!(
            "cm-tui: session {} ({}) on host {} is gone on the \
             daemon — tombstoned",
            uid,
            entry.label,
            entry.host_id.as_str(),
        );
        // Kill-time close of the marker (the give-up entry was the last
        // thing pinning it; the caller drops the pending item, and this
        // entry is already out of `skipped_manifest_entries`).
        self.close_agent_marker_if_empty(ws_idx);
        // The incremental task feed may now be quiet for hours. Once a full
        // planning snapshot has arrived, settling the final deferred entry
        // must release spent workspaces without waiting for another task edit.
        if !self.sidebar_task_parents.is_empty() {
            self.reap_spent_workspaces();
        }
        true
    }

    pub(super) fn remove_skipped_entry(&mut self, ws_id: &str, host: &cm_daemon::host_id::HostId, uid: &str) {
        if let Some(v) = self.skipped_manifest_entries.get_mut(ws_id) {
            v.retain(|e| e.uid != uid || &e.host_id != host);
            if v.is_empty() {
                self.skipped_manifest_entries.remove(ws_id);
            }
        }
    }

    /// An adoption may move a session to a different workspace. Remove the
    /// original saved copy only after binding, and only on its own host.
    pub(super) fn remove_skipped_session(&mut self, host: &cm_daemon::host_id::HostId, uid: &str) {
        self.skipped_manifest_entries.retain(|_, entries| {
            entries.retain(|e| e.uid != uid || &e.host_id != host);
            !entries.is_empty()
        });
    }

    /// Cancel only this host's request and reconnect state. Late results from
    /// a cancelled request cannot replace a newer request.
    pub(crate) fn forget_reconnect_state_for_host(&mut self, host: &cm_daemon::host_id::HostId, uid: &str) {
        let key = session_key(host, uid);
        self.pending_remote_reattach.retain(|p| p.entry.uid != uid || &p.entry.host_id != host);
        self.attaching.remove(&key);
        self.reconnecting_sessions.remove(&key);
        self.attached_tunnel_generation.remove(&key);
        self.reattach_backoff.remove(&key);
        self.history_fetches.remove(&key);
        self.scroll_after_load.remove(&key);
    }

    /// Owner scrolled up in a pane that attached screen-first, which holds no
    /// scrollback yet: attach it again with the full output ring. This is
    /// not a reconnect: the pane keeps its live stream (no ⟳) until the new
    /// one binds in place.
    pub(super) fn load_deferred_history(&mut self) {
        let Some(ts) = self.active_session_mut() else { return };
        if !ts.session.history_deferred || ts.session.exited {
            return;
        }
        let key = session_key(&ts.host_id, &ts.uid);
        let loading = self.history_fetches.contains_key(&key);
        let queued = self.pending_remote_reattach.iter().any(|p|
            p.entry.host_id == key.0 && p.entry.uid == key.1)
            || self.attaching.contains_key(&key);
        if loading && queued {
            return; // still on its way
        }
        self.history_fetches.entry(key.clone()).or_default();
        // A pending attach picks up the full ring when it is dispatched; one
        // already in flight was dispatched without it, and its result
        // re-queues the load (`history_fetch_bound`).
        if !queued {
            self.reattach_backoff.remove(&key);
            self.queue_history_fetch(&key);
        }
        self.set_status_msg("Loading scrollback…");
        self.needs_redraw = true;
    }

    /// Queue an attach for `uid`'s pane unless one is already queued or in
    /// flight. Unlike `requeue_remote_reconnect` the pane is not marked
    /// reconnecting: its stream is fine.
    fn queue_history_fetch(&mut self, key: &SessionKey) {
        if self.pending_remote_reattach.iter().any(|p| p.entry.host_id == key.0 && p.entry.uid == key.1)
            || self.attaching.contains_key(key)
        {
            return;
        }
        let slot = self.workspaces.iter().filter(|w| !w.is_closed).find_map(|w| {
            w.sessions
                .iter()
                .find(|s| s.host_id == key.0 && s.uid == key.1 && !s.session.exited)
                .map(|s| (w.id.clone(), s.to_manifest_entry()))
        });
        match slot {
            Some((ws_id, entry)) => {
                self.pending_remote_reattach.push(PendingRemoteReattach::new(ws_id, entry));
            }
            None => {
                self.history_fetches.remove(key);
            }
        }
    }

    /// An attach for `uid` bound. With a scrollback load pending, a full ring
    /// completes it; any other attach (a reconnect dispatched before Owner
    /// scrolled) leaves the pane without history, so the load is queued again.
    fn history_fetch_bound(&mut self, host: &cm_daemon::host_id::HostId, uid: &str, full_ring: bool) {
        let key = session_key(host, uid);
        if !self.history_fetches.contains_key(&key) {
            return;
        }
        if full_ring {
            self.history_fetches.remove(&key);
            self.scroll_after_load.insert(key, Instant::now());
            self.set_status_msg("Scrollback loaded");
        } else {
            self.queue_history_fetch(&key);
        }
    }

    /// An attach for `uid` failed without reaching the session. Returns
    /// whether to retry it. A pane whose stream is fine stops after
    /// [`HISTORY_FETCH_ATTEMPTS`]; a reconnecting pane keeps retrying as a
    /// reconnect, without the ring.
    fn history_fetch_failed(&mut self, host: &cm_daemon::host_id::HostId, uid: &str) -> bool {
        let key = session_key(host, uid);
        let reconnecting = self.reconnecting_sessions.contains(&key);
        let Some(fetch) = self.history_fetches.get_mut(&key) else { return true };
        fetch.failures += 1;
        let failures = fetch.failures;
        if failures < HISTORY_FETCH_ATTEMPTS {
            self.set_status_msg(&format!("Scrollback load failed — retrying ({failures})"));
            return true;
        }
        self.history_fetches.remove(&key);
        self.set_status_msg("Scrollback load failed — scroll up again or press A-r to retry");
        reconnecting
    }

    /// Scroll panes whose scrollback just loaded up a page once their replay
    /// has been read. Called every tick; gives up after 15 s.
    pub(super) fn apply_scroll_after_load(&mut self) {
        use alacritty_terminal::grid::Dimensions as _;
        if self.scroll_after_load.is_empty() {
            return;
        }
        let pending: Vec<(SessionKey, Instant)> =
            self.scroll_after_load.iter().map(|(u, t)| (u.clone(), *t)).collect();
        for (key, at) in pending {
            let ready = self.workspaces.iter().flat_map(|w| w.sessions.iter()).find(|s| s.host_id == key.0 && s.uid == key.1).map(|s| {
                let read = s.session.stream.as_ref().map_or_else(
                    || s.session.term.lock().grid().history_size() > 0,
                    |c| c.replay_done.load(std::sync::atomic::Ordering::SeqCst),
                );
                (read, s)
            });
            match ready {
                Some((true, ts)) => {
                    ts.session.term.lock().scroll_display(alacritty_terminal::grid::Scroll::PageUp);
                    self.scroll_after_load.remove(&key);
                    self.needs_redraw = true;
                }
                Some((false, _)) if at.elapsed() < Duration::from_secs(15) => {}
                _ => {
                    self.scroll_after_load.remove(&key);
                }
            }
        }
    }

    /// A daemon respawned `uid` at the same identity on `host` (its
    /// `Added` diff arrived) while this viewer's slot for it shows exited:
    /// the daemon's own restart, e.g. a transcript rotation (#24). Reattach
    /// the slot in place, as a reconnect would. A restart this viewer is
    /// driving (A-R) reattaches by itself and is left alone. Returns whether
    /// a reattach was queued.
    /// How long a uid CM stopped to bring back counts as respawning.
    pub(crate) const RESPAWN_GRACE: Duration = Duration::from_secs(600);

    /// Whether `uid` is in a rotation/handoff gap (see `App::respawning`).
    pub(crate) fn respawn_pending(&self, host: &cm_daemon::host_id::HostId, uid: &str) -> bool {
        self.respawning.get(&session_key(host, uid)).is_some_and(|at| at.elapsed() < Self::RESPAWN_GRACE)
    }

    /// A rotation or handoff stopped `uid` and brings it straight back: keep
    /// the slot (not exited, not revive-failed) and queue its reattach, which
    /// keeps retrying through the gap (`respawn_pending`).
    pub(crate) fn expect_respawn(&mut self, host: &cm_daemon::host_id::HostId, uid: &str) -> bool {
        if self.restart_in_flight(host, uid) {
            return false;
        }
        let found = self.workspaces.iter().enumerate().find_map(|(wi, w)| {
            if w.is_closed {
                return None;
            }
            w.sessions.iter().position(|s| s.uid == uid && &s.host_id == host).map(|si| (wi, si))
        });
        let Some((wi, si)) = found else { return false };
        self.revive_failed.remove(&session_key(host, uid));
        {
            let ts = &mut self.workspaces[wi].sessions[si];
            ts.session.exited = false;
            ts.set_status(SessionStatus::Idle);
        }
        self.reattach_backoff.remove(&session_key(host, uid));
        self.needs_redraw = true;
        self.requeue_remote_reconnect(wi, si, "CM is restarting it (transcript rotation / handoff)")
    }

    pub(crate) fn reattach_respawned(&mut self, host: &cm_daemon::host_id::HostId, uid: &str) -> bool {
        if self.restart_in_flight(host, uid)
            || self.attaching.contains_key(&session_key(host, uid))
            || self.pending_remote_reattach.iter().any(|p| p.entry.uid == uid && &p.entry.host_id == host)
        {
            return false;
        }
        let found = self.workspaces.iter_mut().find_map(|w| {
            if w.is_closed {
                return None;
            }
            let ws_id = w.id.clone();
            w.sessions
                .iter_mut()
                .find(|s| s.uid == uid && &s.host_id == host && s.session.exited)
                .map(|ts| {
                    ts.session.exited = false;
                    (ws_id, ts.to_manifest_entry())
                })
        });
        let Some((ws_id, entry)) = found else { return false };
        self.reconnecting_sessions.insert(session_key(host, uid));
        self.pending_remote_reattach.push(PendingRemoteReattach::new(ws_id, entry));
        self.needs_redraw = true;
        true
    }

    /// Manual "reconnect now" lever, invoked by `A-r` (refresh). The auto-
    /// reattach already recovers a remote session whose attach stream died
    /// (transport EOF → reconnecting → retry → rebind once the daemon/tunnel
    /// returns). This adds two operator overrides on top:
    ///
    ///   1. **Accelerate** in-flight reconnects — clear each queued entry's
    ///      retry throttle + reset its attempt budget, so the next drain tries
    ///      immediately and keeps trying (rather than waiting out the 2s
    ///      interval or having a partly-spent budget).
    ///   2. **Revive** remote sessions that already gave up (settled to
    ///      `exited` after the sustained-failure cap). With daemon-side session
    ///      durability the daemon may have RESTORED the session since it
    ///      settled — so clear the slot's `exited` flag, mark it reconnecting,
    ///      and requeue. A genuinely-gone session simply re-settles to exited.
    ///   3. **Force-reconnect the FOCUSED remote session** (S4), whatever state
    ///      it's in. Steps 1-2 only cover sessions already in the reconnect flow
    ///      (pending) or that gave up (exited). A session whose attach stream
    ///      died HALF-OPEN — no clean EOF and its tunnel generation not yet
    ///      bumped (so the S3 watchdog hasn't caught it) — is NEITHER, so A-r
    ///      couldn't clear it before (the reported "A-r doesn't clear a frozen
    ///      remote pane" gap). This is SURGICAL: only the one session the user
    ///      is looking at is torn down + re-queued, so A-r-as-refresh never
    ///      blips other (healthy) remote panes — unlike a blanket reconnect-all,
    ///      which is what left "all remote sessions unresponsive" before.
    ///      `cursor_session_uid` resolves the focus in the main sidebar.
    ///
    /// Returns the number of sessions nudged (for the status line). No-op for
    /// local sessions (they have no remote daemon to reattach to).
    pub(super) fn nudge_remote_reconnects(&mut self) -> usize {
        // (1) Un-throttle + refresh the budget on every queued reconnect.
        for p in self.pending_remote_reattach.iter_mut() {
            p.last_attempt_at = None;
            p.attempts = 0;
            self.reattach_backoff.remove(&session_key(&p.entry.host_id, &p.entry.uid));
        }
        let accelerated = self.pending_remote_reattach.len();

        // (2) Revive exited remote sessions. An exited session is never in
        // `reconnecting_sessions` (the cap path removes it), so no membership
        // check is needed. Clear `exited` in place, then requeue below.
        let local = cm_daemon::host_id::HostId::local();
        let mut revived: Vec<(String, ManifestEntry)> = Vec::new();
        for wi in 0..self.workspaces.len() {
            if self.workspaces[wi].is_closed {
                continue;
            }
            let ws_id = self.workspaces[wi].id.clone();
            for si in 0..self.workspaces[wi].sessions.len() {
                let ts = &mut self.workspaces[wi].sessions[si];
                if ts.host_id != local && ts.session.exited && !ts.uid.is_empty() {
                    ts.session.exited = false;
                    revived.push((ws_id.clone(), ts.to_manifest_entry()));
                }
            }
        }
        for (ws_id, entry) in &revived {
            self.reconnecting_sessions.insert(session_key(&entry.host_id, &entry.uid));
            if !self
                .pending_remote_reattach
                .iter()
                .any(|p| p.entry.uid == entry.uid && p.entry.host_id == entry.host_id)
                && !self.attaching.contains_key(&session_key(&entry.host_id, &entry.uid))
            {
                self.pending_remote_reattach
                    .push(PendingRemoteReattach::new(ws_id.clone(), entry.clone()));
            }
        }
        if !revived.is_empty() {
            self.needs_redraw = true;
        }

        // (3) Force-reconnect the FOCUSED remote session (see doc comment).
        // Only fires when the focus resolves to a remote session that isn't
        // ALREADY in the reconnect flow (steps 1-2 / the S3 watchdog handle
        // those) — i.e. the attached-but-dead half-open case A-r couldn't clear.
        let mut forced = 0usize;
        if let Cursor::Session(wi, si) = self.cursor.clone() {
            let focused = self.workspaces.get(wi).filter(|w| !w.is_closed)
                .and_then(|w| w.sessions.get(si))
                .filter(|s| s.host_id != local)
                .map(|s| session_key(&s.host_id, &s.uid));
            if let Some(key) = focused {
                if !self.reconnecting_sessions.contains(&key) {
                    // Clear a genuine exit + drop it out of the Running sort,
                    // then route through the shared reconnect helper (which
                    // marks it reconnecting, clears its stale generation record,
                    // and enqueues the rebind).
                    self.workspaces[wi].sessions[si].session.exited = false;
                    self.workspaces[wi].sessions[si].set_status(SessionStatus::Idle);
                    self.reattach_backoff.remove(&key);
                    if self.requeue_remote_reconnect(wi, si, "A-r force reconnect") {
                        forced = 1;
                        self.needs_redraw = true;
                    }
                }
            }
        }

        accelerated + revived.len() + forced
    }

    /// Re-arm the deferred-reattach worklist for ONE workspace: accelerate any
    /// of its entries already queued in `pending_remote_reattach`, and re-queue
    /// any non-local entry that's stranded in `skipped_manifest_entries`
    /// (a deferred reattach that failed and was dropped from the retry queue,
    /// e.g. a transient post-restart attach race). Returns how many entries are
    /// now armed.
    ///
    /// Drives the `A-a`-on-an-empty-remote-workspace path: rather than spawning
    /// a junk local session, A-a asks the deferred-reattach machinery to
    /// reconnect the daemon-owned remote session for this workspace.
    pub(super) fn rearm_remote_reattach_for_workspace(&mut self, ws_id: &str) -> usize {
        let local = cm_daemon::host_id::HostId::local();
        let mut armed = 0usize;
        // (1) Accelerate entries already queued for THIS workspace.
        for p in self
            .pending_remote_reattach
            .iter_mut()
            .filter(|p| p.ws_id == ws_id)
        {
            p.last_attempt_at = None;
            p.attempts = 0;
            self.reattach_backoff.remove(&session_key(&p.entry.host_id, &p.entry.uid));
            armed += 1;
        }
        // (2) Re-queue stranded skipped entries (preserved on disk but no
        //     longer being retried). Skip locals and any uid already pending.
        if let Some(entries) = self.skipped_manifest_entries.get(ws_id).cloned() {
            for entry in entries {
                if entry.host_id == local || entry.uid.is_empty() {
                    continue;
                }
                let already = self
                    .pending_remote_reattach
                    .iter()
                    .any(|p| p.entry.uid == entry.uid && p.entry.host_id == entry.host_id);
                if !already {
                    self.pending_remote_reattach
                        .push(PendingRemoteReattach::new(ws_id.to_string(), entry));
                    armed += 1;
                }
            }
        }
        if armed > 0 {
            self.needs_redraw = true;
        }
        armed
    }
}

/// Regression for the remote-attach auto-reconnect fix: when an
/// ATTACHED remote session's I/O stream dies (the SSH tunnel drops on
/// a connectivity blip) the daemon-side PTY + workflow keep running,
/// so the TUI must NOT tear the session slot down. Pre-fix
/// `drain_terminal_events` marked the slot `exited` on the synthesized
/// child-exit — the freeze the user had to restart out of. Post-fix
/// the latched `transport_eof` flag routes the session into the
/// reconnect path: the slot is kept, marked reconnecting, and requeued
/// into `pending_remote_reattach` so `drain_deferred_remote_reattach`
/// rebinds the PTY to the still-alive daemon session once the tunnel
/// returns.
#[cfg(test)]
mod remote_reconnect_tests {
    // Existing single-session fixtures can derive their host from the row or
    // queued request; collision tests below use explicit host keys instead.
    fn test_key(app: &App, uid: &str) -> SessionKey {
        let host = app.workspaces.iter().flat_map(|w| &w.sessions)
            .find(|s| s.uid == uid).map(|s| &s.host_id)
            .or_else(|| app.pending_remote_reattach.iter().find(|p| p.entry.uid == uid).map(|p| &p.entry.host_id))
            .or_else(|| app.skipped_manifest_entries.values().flatten().find(|e| e.uid == uid).map(|e| &e.host_id))
            .expect("test fixture must name the session host");
        session_key(host, uid)
    }

    #[test]
    fn review_nudge_reconnects_each_exited_host_with_same_uid() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let a=manager_host(); let b=cm_daemon::host_id::HostId::new("other");
        let (mut first,_,_)=session_with_injected_exit("same",a.clone(),false);
        let (mut second,_,_)=session_with_injected_exit("same",b.clone(),false);
        first.session.exited=true; second.session.exited=true;
        let mut ws_a=workspace_with(first); ws_a.id="ws-a".into();
        let mut ws_b=workspace_with(second); ws_b.id="ws-b".into();
        app.workspaces=vec![ws_a,ws_b]; app.cursor=Cursor::Workspace(0);
        let nudged=app.nudge_remote_reconnects();
        let queued:Vec<_>=app.pending_remote_reattach.iter().map(|p|(p.entry.host_id.clone(),p.entry.uid.clone())).collect();
        let states:Vec<_>=app.workspaces.iter().map(|w|w.sessions[0].session.exited).collect();
        println!("nudged={nudged}, queued={queued:?}, exited={states:?}");
        match old_home {Some(h)=>std::env::set_var("HOME",h),None=>std::env::remove_var("HOME")}
        assert_eq!(nudged,2);
        assert!(queued.contains(&(a,"same".into())));
        assert!(queued.contains(&(b,"same".into())), "both revived hosts require independent attach requests");
    }

    #[test]
    fn review_nudge_forces_the_focused_host_with_same_uid() {
        let _guard=crate::test_support::home_lock();
        let home=tempfile::tempdir().unwrap(); let old_home=std::env::var_os("HOME"); std::env::set_var("HOME",home.path());
        let mut app=app_with_manager_host(&home.path().join("daemon.sock"));
        let a=manager_host(); let b=cm_daemon::host_id::HostId::new("other");
        let (first,_,_)=session_with_injected_exit("same",a.clone(),false);
        let (second,_,_)=session_with_injected_exit("same",b.clone(),false);
        let mut ws_a=workspace_with(first); ws_a.id="ws-a".into();
        let mut ws_b=workspace_with(second); ws_b.id="ws-b".into();
        app.workspaces=vec![ws_a,ws_b]; app.cursor=Cursor::Session(1,0);
        assert_eq!(app.nudge_remote_reconnects(),1);
        let actual=app.pending_remote_reattach[0].entry.host_id.clone();
        println!("focused host={b}, queued host={actual}");
        match old_home {Some(h)=>std::env::set_var("HOME",h),None=>std::env::remove_var("HOME")}
        assert_eq!(actual,b, "manual reconnect must target the focused host");
    }

    #[test]
    fn review_revive_does_not_drop_other_hosts_queued_attach() {
        let _guard=crate::test_support::home_lock();
        let home=tempfile::tempdir().unwrap(); let old_home=std::env::var_os("HOME"); std::env::set_var("HOME",home.path());
        let mut app=app_with_manager_host(&home.path().join("daemon.sock"));
        let a=manager_host(); let b=cm_daemon::host_id::HostId::new("other");
        let (first,_,_)=session_with_injected_exit("same",a.clone(),false);
        let mut entry=first.to_manifest_entry(); entry.host_id=b.clone();
        let mut ws=workspace_with(first); ws.worktree_path=Some(home.path().to_path_buf());
        app.workspaces.push(ws); app.cursor=Cursor::Session(0,0);
        app.pending_remote_reattach.push(PendingRemoteReattach::new("ws-other".into(),entry));
        app.respawning.insert(session_key(&a, "same"),Instant::now());
        app.revive_active_session();
        let queued=app.pending_remote_reattach.iter().any(|p|p.entry.uid=="same" && p.entry.host_id==b);
        println!("other host queued after A-R: {queued}");
        match old_home {Some(h)=>std::env::set_var("HOME",h),None=>std::env::remove_var("HOME")}
        assert!(queued, "reviving one host must not cancel another host's attach");
    }
    #[test]
    fn review_gone_result_only_exits_its_own_host() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, _requests, results) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let a = manager_host();
        let b = cm_daemon::host_id::HostId::new("other");
        let (first, _, _) = session_with_injected_exit("same", a, false);
        let (second, _, _) = session_with_injected_exit("same", b.clone(), false);
        let entry = second.to_manifest_entry();
        let mut ws = workspace_with(first);
        ws.sessions.push(second);
        let mut pending = PendingRemoteReattach::new(ws.id.clone(), entry.clone());
        pending.attempts = REMOTE_REATTACH_MAX_ATTEMPTS - 1;
        let request_id = pending.request_id;
        app.attaching.insert(session_key(&entry.host_id, &entry.uid), pending);
        app.reconnecting_sessions.insert(session_key(&entry.host_id, &entry.uid));
        let ws_id = ws.id.clone();
        app.workspaces = vec![ws];
        results.send(crate::attach_worker::AttachResult {
            request_id, ws_id, entry, attempts: REMOTE_REATTACH_MAX_ATTEMPTS - 1,
            session: None, failure: Some(crate::attach_worker::AttachFailureKind::SessionGone),
            tunnel_generation: None,
        }).unwrap();
        app.drain_attach_results();
        let exited: Vec<_> = app.workspaces[0].sessions.iter().map(|s| s.session.exited).collect();
        println!("A/B exited = {exited:?}");
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
        assert_eq!(exited, vec![false, true], "gone result must only mark host B exited");
    }

    #[test]
    fn watch_queues_other_host_while_same_uid_is_in_flight() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, _, _) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let (row, _, _) = session_with_injected_exit("same", manager_host(), false);
        let mut ws = workspace_with(row);
        let entry_a = ws.sessions.remove(0).to_manifest_entry();
        app.attaching.insert(session_key(&entry_a.host_id, "same"), PendingRemoteReattach::new(ws.id.clone(), entry_a));
        app.workspaces.push(ws);
        app.sessions_restored = true;
        let host_b = cm_daemon::host_id::HostId::new("other");
        let entry = serde_json::json!({"workspace_id":"ws-remote", "session_type":"codex", "task_id":"task-b"});
        app.adopt_daemon_workflow_participant_on_host(&host_b, "same", &entry);
        app.adopt_daemon_workflow_participant_on_host(&host_b, "same", &entry);
        assert_eq!(app.pending_remote_reattach.iter().filter(|p| p.entry.uid == "same" && p.entry.host_id == host_b).count(), 1);
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
    }

    #[test]
    fn poll_adopts_other_hosts_taskless_same_uid_after_its_own_grace() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, _, _) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let (row, _, _) = session_with_injected_exit("same", manager_host(), false);
        let mut ws = workspace_with(row);
        ws.worktree_path = Some(home.path().to_path_buf());
        app.workspaces.push(ws);
        app.sessions_restored = true;
        let host_b = cm_daemon::host_id::HostId::new("other");
        let summary = crate::client_session::parse_daemon_session_summary(&serde_json::json!({
            "session_uid":"same", "workspace_id":"ws-remote", "type":"codex"
        })).unwrap();
        app.remote_session_lists.insert(host_b.clone(), vec![summary]);
        app.taskless_seen.entry(host_b.clone()).or_default().insert("same".into(), Instant::now() - Duration::from_secs(31));
        app.adopt_cached_via_deferred_reattach(&cm_daemon::host_id::HostId::local());
        assert!(app.pending_remote_reattach.iter().any(|p| p.entry.uid == "same" && p.entry.host_id == host_b));
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
    }

    #[test]
    fn closing_one_host_preserves_other_hosts_in_flight_attach() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let host_a = manager_host();
        let host_b = cm_daemon::host_id::HostId::new("other");
        let (row, _, _) = session_with_injected_exit("same", host_a.clone(), false);
        let mut pending_b = row.to_manifest_entry();
        pending_b.host_id = host_b.clone();
        let flight = PendingRemoteReattach::new("ws-remote".into(), pending_b);
        let request_id = flight.request_id;
        app.attaching.insert(session_key(&host_b, "same"), flight);
        app.workspaces.push(workspace_with(row));
        app.cursor = Cursor::Session(0, 0);
        app.close_active_session();
        assert!(app.attaching.get(&session_key(&host_b, "same")).is_some_and(|p|
            p.entry.host_id == host_b && p.request_id == request_id));
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
    }

    #[test]
    fn review_poll_keeps_saved_other_host_same_uid_visible() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, _, _) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let (existing, _, _) = session_with_injected_exit("same", manager_host(), false);
        let mut ws = workspace_with(existing);
        ws.worktree_path = Some(home.path().to_path_buf());
        let other = cm_daemon::host_id::HostId::new("other");
        let mut saved = ws.sessions[0].to_manifest_entry();
        saved.host_id = other.clone();
        app.skipped_manifest_entries.insert(ws.id.clone(), vec![saved]);
        app.workspaces.push(ws); app.sessions_restored = true;
        let row = crate::client_session::parse_daemon_session_summary(&serde_json::json!({
            "session_uid":"same", "workspace_id":"ws-remote", "type":"codex", "task_id":"task-b"
        })).unwrap();
        app.remote_session_lists.insert(other.clone(), vec![row]);
        app.adopt_cached_via_deferred_reattach(&cm_daemon::host_id::HostId::local());
        assert!(app.pending_remote_reattach.iter().any(|p| p.entry.uid == "same" && p.entry.host_id == other),
            "a same-uid row on a different host must not suppress saved-session adoption");
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
    }

    #[test]
    fn review_watch_keeps_other_host_same_uid_visible() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, _, _) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let (existing, _, _) = session_with_injected_exit("same", manager_host(), false);
        app.workspaces.push(workspace_with(existing)); app.sessions_restored = true;
        let other = cm_daemon::host_id::HostId::new("other");
        let entry = serde_json::json!({"workspace_id":"ws-remote", "session_type":"codex", "task_id":"task-b"});
        app.adopt_daemon_workflow_participant_on_host(&other, "same", &entry);
        assert!(app.pending_remote_reattach.iter().any(|p| p.entry.uid == "same" && p.entry.host_id == other),
            "a same-uid row on a different host must not suppress watch adoption");
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
    }

    #[test]
    fn review_uid_only_forget_cancels_other_hosts_saved_attach() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (existing, _, _) = session_with_injected_exit("same", manager_host(), false);
        let mut saved = existing.to_manifest_entry();
        saved.host_id = cm_daemon::host_id::HostId::new("other");
        app.pending_remote_reattach.push(PendingRemoteReattach::new("ws-remote".into(), saved));
        app.forget_reconnect_state_for_host(&manager_host(), "same");
        assert_eq!(app.pending_remote_reattach.len(), 1, "resuming one host must not cancel another host's saved attach");
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
    }


    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn local_adoption_uses_cached_poll_without_blocking_the_ui() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let socket = home.path().join("stalled-daemon.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut app = app_with_manager_host(&socket);
        let (worker, _requests, _results) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        app.sessions_restored = true;
        let summary = crate::client_session::parse_daemon_session_summary(&serde_json::json!({
            "session_uid": "cached-local", "type": "claude", "label": "cached local",
            "managed_by_uid": "parent", "worktree_path": home.path(),
            "viewer_preferences": cm_daemon::resume_identity::Preferences { uid: "cached-local".into(), ..Default::default() },
        }))
        .unwrap();
        app.remote_session_lists
            .insert(cm_daemon::host_id::HostId::local(), vec![summary]);
        let started = Instant::now();
        app.maybe_adopt_daemon_sessions();
        assert!(started.elapsed() < Duration::from_millis(200));
        assert!(
            matches!(listener.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "UI adoption must not dial even a local daemon"
        );
        assert!(app
            .pending_remote_reattach
            .iter()
            .any(|p| p.entry.uid == "cached-local"));
        match old_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn attach_queue_prioritizes_focus_and_bounds_work_across_ticks() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, requests, _results) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let (ts, _tx, _) = session_with_injected_exit("focused", manager_host(), false);
        let mut ws = workspace_with(ts);
        ws.worktree_path = Some(home.path().to_path_buf());
        for i in 0..70 {
            let mut entry = ws.sessions[0].to_manifest_entry();
            entry.uid = format!("background-{i}");
            app.pending_remote_reattach
                .push(PendingRemoteReattach::new(ws.id.clone(), entry));
        }
        app.pending_remote_reattach.push(PendingRemoteReattach::new(
            ws.id.clone(),
            ws.sessions[0].to_manifest_entry(),
        ));
        app.workspaces = vec![ws];
        app.cursor = Cursor::Session(0, 0);
        for _ in 0..100 {
            app.dispatch_deferred_remote_attaches();
        }
        let sent: Vec<_> = requests.try_iter().collect();
        assert_eq!(sent.len(), crate::attach_worker::ATTACHES_PER_HOST);
        assert_eq!(sent[0].entry.uid, "focused");
        assert_eq!(app.pending_remote_reattach.len(), 69);
        // Switching focus before the next completion reprioritizes remaining work.
        app.workspaces[0].sessions[0].uid = "background-69".into();
        app.attaching.remove(&session_key(&sent[0].entry.host_id, &sent[0].entry.uid));
        app.dispatch_deferred_remote_attaches();
        assert_eq!(requests.try_recv().unwrap().entry.uid, "background-69");
        match old_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn cancelled_attach_result_cannot_replace_a_new_request_or_reopen_workspace() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, _requests, results) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let (ts, _tx, _) = session_with_injected_exit("cancelled", manager_host(), false);
        let ws = workspace_with(ts);
        let entry = ws.sessions[0].to_manifest_entry();
        let old = PendingRemoteReattach::new(ws.id.clone(), entry.clone());
        let old_id = old.request_id;
        app.attaching.insert(session_key(&entry.host_id, &entry.uid), old);
        app.workspaces = vec![ws];
        app.forget_reconnect_state_for_host(&entry.host_id, &entry.uid);
        let fresh = PendingRemoteReattach::new("ws-remote".into(), entry.clone());
        let fresh_id = fresh.request_id;
        app.attaching.insert(session_key(&entry.host_id, &entry.uid), fresh);
        results
            .send(crate::attach_worker::AttachResult {
                request_id: old_id,
                ws_id: "ws-remote".into(),
                entry: entry.clone(),
                attempts: 0,
                session: None,
                failure: Some(crate::attach_worker::AttachFailureKind::TransportDown),
                tunnel_generation: None,
            })
            .unwrap();
        app.drain_attach_results();
        assert_eq!(app.attaching[&session_key(&entry.host_id, &entry.uid)].request_id, fresh_id);
        assert!(app.pending_remote_reattach.is_empty());

        app.workspaces[0].is_closed = true;
        let (returned, _tx, _) = session_with_injected_exit("returned", manager_host(), false);
        results
            .send(crate::attach_worker::AttachResult {
                request_id: fresh_id,
                ws_id: "ws-remote".into(),
                entry,
                attempts: 0,
                session: Some(returned.session),
                failure: None,
                tunnel_generation: Some(0),
            })
            .unwrap();
        app.workspaces[0].sessions.clear();
        app.drain_attach_results();
        assert!(app.workspaces[0].sessions.is_empty());
        assert!(app.attaching.is_empty());
        match old_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    fn manager_host() -> cm_daemon::host_id::HostId {
        cm_daemon::host_id::HostId::new("manager")
    }

    /// `App::new` with an injected 2-host pool: local (unix) +
    /// "manager" (ssh-unix, tunnel transport). The manager tunnel is
    /// never warmed (no real ssh), so `live_socket_path("manager")` is
    /// `None` throughout — exactly the "internet still down" window.
    fn app_with_manager_host(local_sock: &std::path::Path) -> App {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        let hosts = crate::hosts::HostsConfig {
            hosts: vec![
                crate::hosts::HostConfig {
                    id: cm_daemon::host_id::HostId::local(),
                    transport: crate::hosts::HostTransport::Unix {
                        socket: local_sock.to_path_buf(),
                    },
                    default: true,
                    operator_token: None,
                    operator_token_file: None,
                },
                crate::hosts::HostConfig {
                    id: manager_host(),
                    transport: crate::hosts::HostTransport::SshUnix {
                        ssh_host: "cm-test-nonexistent-host".into(),
                        ssh_user: None,
                        remote_socket: PathBuf::from("/remote/daemon.sock"),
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
        app.hosts = hosts;
        app
    }

    /// A live `TerminalSession` whose attach stream just died. A real
    /// local `Session` gives us a valid term/sender; we then REPLACE
    /// its event channel (so the child-exit is deterministic — no
    /// dependence on `/bin/true`'s real exit timing) and, when
    /// `transport_eof` is set, latch the `daemon_transport_eof` flag
    /// the attach reader would have set on a bare socket EOF.
    fn session_with_injected_exit(
        uid: &str,
        host: cm_daemon::host_id::HostId,
        transport_eof: bool,
    ) -> (
        TerminalSession,
        std::sync::mpsc::Sender<TermEvent>,
        Option<Arc<AtomicBool>>,
    ) {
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
        let (tx, rx) = std::sync::mpsc::channel();
        session.event_rx = rx;
        let teof = if transport_eof {
            let f = Arc::new(AtomicBool::new(true));
            session.daemon_transport_eof = Some(f.clone());
            Some(f)
        } else {
            None
        };
        let ts = wrap_terminal_session(uid, host, session);
        (ts, tx, teof)
    }

    #[test]
    fn resumed_entry_hydrates_all_durable_session_metadata_on_each_host() {
        for host in [cm_daemon::host_id::HostId::local(), cm_daemon::host_id::HostId::new("sessions")] {
            let (old, _, _) = session_with_injected_exit("ts-abc-0", host.clone(), false);
            let mut entry = old.to_manifest_entry();
            entry.label = "Winners".into(); entry.transcript_id = Some("conversation".into());
            entry.task_id = Some("original-task".into()); entry.managed_by_uid = Some("ts-parent-0".into());
            entry.hidden = true; entry.notify_on_idle = true; entry.global_perms = true;
            entry.color = Some("green".into()); entry.idle_timeout_secs = 17;
            entry.burst_threshold = 19; entry.generation = 42;
            entry.seeded_from_snapshot = Some("seed".into());
            // doc/org-model.md §12: the viewer round-trips the org object
            // (unknown keys included), apart from the transcript generation.
            entry.org = serde_json::json!({"member_id": "m-7", "occupancy_generation": 11, "later": {"x": 1}})
                .as_object()
                .cloned();
            let restored = App::build_remote_terminal_session(&entry, old.session);
            assert_eq!(serde_json::to_value(restored.to_manifest_entry()).unwrap(), serde_json::to_value(&entry).unwrap());
        }
    }

    /// Wrap an already-built `Session` in a `TerminalSession` slot with
    /// neutral metadata. Shared by `session_with_injected_exit` (injected
    /// event channel) and the phase-5 e2e (a REAL daemon-attached
    /// `Session::new_attached` session).
    fn wrap_terminal_session(
        uid: &str,
        host: cm_daemon::host_id::HostId,
        session: crate::session::Session,
    ) -> TerminalSession {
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
            status: SessionStatus::Running,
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
            host_id: host,
        }
    }

    fn workspace_with(ts: TerminalSession) -> Workspace {
        Workspace {
            org: None,
            color: None,
            pinned: false,
            id: "ws-remote".into(),
            name: "remote".into(),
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
        }
    }

    #[test]
    fn reconnect_adopts_preserved_display_settings_from_skipped_manifest_entry() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, requests, results) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let host = manager_host();
        let (old, _, _) = session_with_injected_exit("accented", host.clone(), false);
        let mut ws = workspace_with(old);
        ws.color = Some("blue".into());
        ws.worktree_path = Some(home.path().to_path_buf());
        let mut saved = ws.sessions.remove(0).to_manifest_entry();
        saved.color = Some("orange".into());
        saved.hidden = true;
        saved.seeded_from_snapshot = Some("seed-123".into());
        app.skipped_manifest_entries.insert(ws.id.clone(), vec![saved]);
        app.workspaces.push(ws);
        app.sessions_restored = true;

        // A watch diff rediscovers the unreachable entry, whose daemon
        // summary does not include viewer display settings.
        app.apply_manifest_diff_from_host(host.clone(), cm_daemon::manifest::ManifestDiff::Added {
            uid: "accented".into(),
            entry: serde_json::json!({"workspace_id": "ws-remote", "label": "worker", "session_type": "codex"}),
        });
        app.dispatch_deferred_remote_attaches();
        let request = requests.try_recv().unwrap();
        assert_eq!(request.entry.color.as_deref(), Some("orange"));
        let (attached, _, _) = session_with_injected_exit("accented", host, false);
        results.send(crate::attach_worker::AttachResult {
            request_id: request.request_id, ws_id: request.ws_id, entry: request.entry,
            attempts: 0, session: Some(attached.session), failure: None, tunnel_generation: Some(0),
        }).unwrap();
        app.drain_attach_results();
        assert_eq!(app.workspaces[0].color.as_deref(), Some("blue"));
        assert_eq!(app.workspaces[0].sessions[0].color.as_deref(), Some("orange"));
        assert!(app.workspaces[0].sessions[0].hidden);
        assert_eq!(app.workspaces[0].sessions[0].seeded_from_snapshot.as_deref(), Some("seed-123"));
        assert!(!app.skipped_manifest_entries.contains_key("ws-remote"));
        match old_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn review_gone_cleanup_retains_other_host_same_uid() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let host = manager_host();
        let (old, _, _) = session_with_injected_exit("same", host.clone(), false);
        let mut ws = workspace_with(old);
        let entry = ws.sessions.remove(0).to_manifest_entry();
        let mut other = entry.clone();
        other.host_id = cm_daemon::host_id::HostId::new("other");
        let ws_id = ws.id.clone();
        app.skipped_manifest_entries.insert(ws_id.clone(), vec![entry.clone(), other]);
        app.workspaces.push(ws);
        assert!(app.retire_gone_skipped_entry(&ws_id, &entry));
        assert!(app.skipped_manifest_entries.get(&ws_id).is_some_and(|items|
            items.iter().any(|e| e.uid == "same" && e.host_id.as_str() == "other")),
            "a NotFound from one daemon must not delete the other host's saved row");
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
    }

    #[test]
    fn same_uid_on_two_hosts_attaches_without_discarding_either_saved_entry() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, requests, results) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let first_host = manager_host();
        let second_host = cm_daemon::host_id::HostId::new("other");
        let (first, _, _) = session_with_injected_exit("same", first_host.clone(), false);
        let mut ws = workspace_with(first);
        ws.worktree_path = Some(home.path().to_path_buf());
        let first_entry = ws.sessions.remove(0).to_manifest_entry();
        let mut second_entry = first_entry.clone(); second_entry.host_id = second_host.clone();
        app.skipped_manifest_entries.insert(ws.id.clone(), vec![first_entry.clone(), second_entry.clone()]);
        app.pending_remote_reattach.push(PendingRemoteReattach::new(ws.id.clone(), first_entry));
        app.pending_remote_reattach.push(PendingRemoteReattach::new(ws.id.clone(), second_entry));
        app.workspaces.push(ws);
        app.sessions_restored = true;
        app.dispatch_deferred_remote_attaches();
        let first_request = requests.try_recv().unwrap();
        let second_request = requests.try_recv().unwrap();
        assert!(app.pending_remote_reattach.is_empty());
        assert_eq!(app.attaching.len(), 2, "both hosts can attach independently");
        let (attached, _, _) = session_with_injected_exit("same", first_host.clone(), false);
        results.send(crate::attach_worker::AttachResult {
            request_id: first_request.request_id, ws_id: first_request.ws_id, entry: first_request.entry,
            attempts: 0, session: Some(attached.session), failure: None, tunnel_generation: Some(0),
        }).unwrap();
        app.drain_attach_results();
        assert_eq!(app.skipped_manifest_entries["ws-remote"][0].host_id, second_host);
        let (attached, _, _) = session_with_injected_exit("same", second_host.clone(), false);
        results.send(crate::attach_worker::AttachResult {
            request_id: second_request.request_id, ws_id: second_request.ws_id, entry: second_request.entry,
            attempts: 0, session: Some(attached.session), failure: None, tunnel_generation: Some(0),
        }).unwrap();
        app.drain_attach_results();
        let hosts: HashSet<_> = app.workspaces[0].sessions.iter().map(|s| s.host_id.clone()).collect();
        assert_eq!(hosts, HashSet::from([first_host, second_host]));
        assert!(!app.skipped_manifest_entries.contains_key("ws-remote"));
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
    }

    #[test]
    fn restore_conflicting_saved_preferences_cannot_write_until_edited() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        std::fs::create_dir_all(home.path().join(".cm")).unwrap();
        let entry = |color: &str| serde_json::json!({
            "uid":"conflict", "label":"conflict", "session_type":"codex", "host_id":"manager", "color":color
        });
        let manifest: cm_daemon::manifest::Manifest = serde_json::from_value(serde_json::json!({
            "workspaces": {
                "a":{"id":"a", "name":"a", "worktree_path":home.path(), "sessions":[entry("orange")]},
                "b":{"id":"b", "name":"b", "worktree_path":home.path(), "sessions":[entry("green")]}
            }, "bindings":{}
        })).unwrap();
        std::fs::write(home.path().join(".cm/tui-sessions.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, requests, results) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        app.maybe_restore_sessions();
        let host = manager_host();
        let key = (host.clone(), "conflict".to_string());
        assert!(app.unknown_session_preferences.contains(&key));
        assert!(app.conflicted_session_preferences.contains(&key));
        assert_eq!(app.pending_remote_reattach.len(), 1);
        app.dispatch_deferred_remote_attaches();
        let request = requests.try_recv().unwrap();
        let prefs = cm_daemon::resume_identity::Preferences {
            uid: "conflict".into(), color: Some("orange".into()), ..Default::default()
        };
        let update = || cm_daemon::manifest::ManifestDiff::Updated {
            uid: "conflict".into(), entry: serde_json::json!({"viewer_preferences":prefs.clone()}),
        };
        app.apply_manifest_diff_from_host(host.clone(), update());
        assert!(app.conflicted_session_preferences.contains(&key), "a daemon poll cannot decide a local conflict");
        let (attached, _, _) = session_with_injected_exit("conflict", host.clone(), false);
        results.send(crate::attach_worker::AttachResult {
            request_id: request.request_id, ws_id: request.ws_id, entry: request.entry,
            attempts: 0, session: Some(attached.session), failure: None, tunnel_generation: Some(0),
        }).unwrap();
        app.drain_attach_results();
        assert!(app.tui_sessions_to_push()[&host].iter().find(|r| r.uid == "conflict").unwrap().preferences.is_none());
        let snapshot = app.session_manifest_snapshot();
        assert!(snapshot.conflicted_session_preferences.contains(&("manager".into(), "conflict".into())));
        std::fs::write(home.path().join(".cm/tui-sessions.json"), serde_json::to_vec(&snapshot).unwrap()).unwrap();
        let restarted = app_with_manager_host(&home.path().join("daemon.sock"));
        assert!(restarted.conflicted_session_preferences.contains(&key), "conflict must survive another restart");
        let wi = app.workspaces.iter().position(|w| w.sessions.iter().any(|s| s.uid == "conflict")).unwrap();
        app.apply_submit_action(SubmitAction::SaveSessionSettings {
            ws_index: wi, session_index: 0, name: "conflict".into(), idle_timeout: 0,
            burst_threshold: 0, hidden: false, notify_on_idle: false, global_perms: false,
            color: Some("blue".into()), member_section: None,
        });
        assert!(!app.conflicted_session_preferences.contains(&key));
        assert_eq!(app.tui_sessions_to_push()[&host].iter().find(|r| r.uid == "conflict").unwrap()
            .preferences.as_ref().unwrap().color.as_deref(), Some("blue"));
        app.apply_manifest_diff_from_host(host.clone(), update());
        assert_eq!(app.workspaces[wi].sessions[0].color.as_deref(), Some("blue"));
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
    }


    #[test]
    fn review_saved_preferences_follow_continuous_retarget() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, requests, results) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let host = manager_host();
        let (mut previous, _, _) = session_with_injected_exit("previous", host.clone(), false);
        previous.continuous_task_id = Some("ct-1".into());
        let mut prior_ws = workspace_with(previous);
        prior_ws.id = "ws-prior".into();
        prior_ws.worktree_path = Some(home.path().to_path_buf());
        let (lost, _, _) = session_with_injected_exit("lost", host.clone(), false);
        let mut saved = lost.to_manifest_entry();
        saved.color = Some("orange".into());
        saved.seeded_from_snapshot = Some("seed".into());
        saved.continuous_task_id = Some("ct-1".into());
        let mut saved_ws = workspace_with(lost);
        saved_ws.id = "ws-saved".into();
        saved_ws.worktree_path = Some(home.path().to_path_buf());
        saved_ws.sessions.clear();
        app.skipped_manifest_entries.insert(saved_ws.id.clone(), vec![saved]);
        app.workspaces.push(prior_ws);
        app.workspaces.push(saved_ws);
        app.sessions_restored = true;
        let summary = crate::client_session::parse_daemon_session_summary(&serde_json::json!({
            "session_uid":"lost", "workspace_id":"ws-saved", "type":"codex", "continuous_task_id":"ct-1"
        })).unwrap();
        app.remote_session_lists.insert(host.clone(), vec![summary]);
        app.adopt_cached_via_deferred_reattach(&cm_daemon::host_id::HostId::local());
        assert_eq!(app.pending_remote_reattach.len(), 1);
        assert_eq!(app.pending_remote_reattach[0].ws_id, "ws-prior");
        assert!(!app.unknown_session_preferences.contains(&(host.clone(), "lost".into())));
        app.dispatch_deferred_remote_attaches();
        let request = requests.try_recv().unwrap();
        let (attached, _, _) = session_with_injected_exit("lost", host.clone(), false);
        results.send(crate::attach_worker::AttachResult {
            request_id: request.request_id, ws_id: request.ws_id, entry: request.entry,
            attempts: 0, session: Some(attached.session), failure: None, tunnel_generation: Some(0),
        }).unwrap();
        app.drain_attach_results();
        let push = app.tui_sessions_to_push();
        let preferences = push[&host].iter().find(|r| r.uid == "lost").unwrap().preferences.as_ref().unwrap();
        assert_eq!(preferences.color.as_deref(), Some("orange"), "push must not replace saved color with default");
        assert_eq!(preferences.seeded_from_snapshot.as_deref(), Some("seed"));
        assert!(!app.skipped_manifest_entries.contains_key("ws-saved"), "retargeted saved copy must not survive as a duplicate");
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
    }

    #[test]
    fn conflicting_saved_copies_suppress_writes_until_user_edit() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, requests, results) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let host = manager_host();
        let (old, _, _) = session_with_injected_exit("conflict", host.clone(), false);
        let mut ws = workspace_with(old);
        ws.worktree_path = Some(home.path().to_path_buf());
        let mut one = ws.sessions.remove(0).to_manifest_entry();
        one.color = Some("orange".into());
        let mut two = one.clone(); two.color = Some("green".into());
        app.skipped_manifest_entries.insert("saved-a".into(), vec![one]);
        app.skipped_manifest_entries.insert("saved-b".into(), vec![two]);
        app.workspaces.push(ws);
        app.sessions_restored = true;
        let preferences = cm_daemon::resume_identity::Preferences {
            uid: "conflict".into(), color: Some("orange".into()), ..Default::default()
        };
        let diff = || cm_daemon::manifest::ManifestDiff::Added {
            uid: "conflict".into(), entry: serde_json::json!({"workspace_id":"ws-remote",
                "session_type":"codex", "viewer_preferences":preferences.clone()}),
        };
        app.apply_manifest_diff_from_host(host.clone(), diff());
        app.dispatch_deferred_remote_attaches();
        let request = requests.try_recv().unwrap();
        let (attached, _, _) = session_with_injected_exit("conflict", host.clone(), false);
        results.send(crate::attach_worker::AttachResult {
            request_id: request.request_id, ws_id: request.ws_id, entry: request.entry,
            attempts: 0, session: Some(attached.session), failure: None, tunnel_generation: Some(0),
        }).unwrap();
        app.drain_attach_results();
        assert!(app.unknown_session_preferences.contains(&(host.clone(), "conflict".into())));
        assert!(app.tui_sessions_to_push()[&host][0].preferences.is_none());
        app.apply_manifest_diff_from_host(host.clone(), diff());
        assert!(app.tui_sessions_to_push()[&host][0].preferences.is_none(), "a poll must not pick a local conflict");
        app.apply_submit_action(SubmitAction::SaveSessionSettings {
            ws_index: 0, session_index: 0, name: "conflict".into(), idle_timeout: 0,
            burst_threshold: 0, hidden: false, notify_on_idle: false, global_perms: false,
            color: Some("blue".into()), member_section: None,
        });
        assert_eq!(app.tui_sessions_to_push()[&host][0].preferences.as_ref().unwrap().color.as_deref(), Some("blue"));
        assert!(app.skipped_manifest_entries.is_empty(), "explicit edit replaces stale saved copies");
        match old_home { Some(h) => std::env::set_var("HOME", h), None => std::env::remove_var("HOME") }
    }


    #[test]
    fn partial_watch_adopts_visible_row_without_writing_unknown_preferences() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, requests, results) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let host = manager_host();
        let (old, _, _) = session_with_injected_exit("other", host.clone(), false);
        let mut ws = workspace_with(old);
        ws.sessions.clear();
        ws.worktree_path = Some(home.path().to_path_buf());
        app.workspaces.push(ws);
        app.sessions_restored = true;

        let event = serde_json::json!({"workspace_id": "ws-remote", "label": "worker",
            "session_type": "codex", "task_id": "task-1"});
        for diff in [
            cm_daemon::manifest::ManifestDiff::Added { uid: "accented".into(), entry: event.clone() },
            cm_daemon::manifest::ManifestDiff::Updated { uid: "accented".into(), entry: event.clone() },
        ] { app.apply_manifest_diff_from_host(host.clone(), diff); }
        assert_eq!(app.pending_remote_reattach.len(), 1);
        assert!(app.unknown_session_preferences.contains(&(host.clone(), "accented".into())));
        app.dispatch_deferred_remote_attaches();
        let request = requests.try_recv().unwrap();
        let (attached, _, _) = session_with_injected_exit("accented", host.clone(), false);
        results.send(crate::attach_worker::AttachResult {
            request_id: request.request_id, ws_id: request.ws_id, entry: request.entry,
            attempts: 0, session: Some(attached.session), failure: None, tunnel_generation: Some(0),
        }).unwrap();
        app.drain_attach_results();
        assert_eq!(app.workspaces[0].sessions.len(), 1, "unknown preferences must not hide the row");
        assert_eq!(app.workspaces[0].sessions[0].color, None);
        let push = app.tui_sessions_to_push();
        let row = push[&host].iter().find(|r| r.uid == "accented").unwrap();
        assert!(row.preferences.is_none(), "unknown defaults must not be sent to the daemon");

        // A restart must not make the stored defaults appear authoritative.
        let manifest = app.session_manifest_snapshot();
        assert!(manifest.unknown_session_preferences.contains(&(host.as_str().into(), "accented".into())));
        std::fs::create_dir_all(home.path().join(".cm")).unwrap();
        std::fs::write(home.path().join(".cm/tui-sessions.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
        let mut restarted = app_with_manager_host(&home.path().join("daemon.sock"));
        assert!(restarted.unknown_session_preferences.contains(&(host.clone(), "accented".into())));
        let (restored, _, _) = session_with_injected_exit("accented", host.clone(), false);
        restarted.workspaces.push(workspace_with(restored));
        assert!(restarted.tui_sessions_to_push()[&host][0].preferences.is_none(),
            "a viewer restart must not write persisted defaults");

        let parse = |color: Option<&str>| {
            let mut row = serde_json::json!({"session_uid": "accented", "workspace_id": "ws-remote",
                "label": "worker", "type": "codex", "task_id": "task-1"});
            if let Some(color) = color {
                row["color"] = serde_json::json!(color);
                row["viewer_preferences"] = serde_json::to_value(cm_daemon::resume_identity::Preferences {
                    uid: "accented".into(), color: Some(color.into()), hidden: true,
                    seeded_from_snapshot: Some("seed-daemon".into()), ..Default::default()
                }).unwrap();
            }
            crate::client_session::parse_daemon_session_summary(&row).unwrap()
        };
        app.remote_session_lists.insert(host.clone(), vec![parse(None)]);
        app.adopt_cached_via_deferred_reattach(&cm_daemon::host_id::HostId::local());
        assert!(app.pending_remote_reattach.is_empty(), "already attached, no duplicate");
        assert!(app.tui_sessions_to_push()[&host][0].preferences.is_none());

        let poll_only = crate::client_session::parse_daemon_session_summary(&serde_json::json!({
            "session_uid":"poll-only", "workspace_id":"ws-remote", "task_id":"task-2", "type":"codex"
        })).unwrap();
        app.remote_session_lists.insert(host.clone(), vec![poll_only]);
        app.adopt_cached_via_deferred_reattach(&cm_daemon::host_id::HostId::local());
        app.dispatch_deferred_remote_attaches();
        let request = requests.try_recv().unwrap();
        let (attached, _, _) = session_with_injected_exit("poll-only", host.clone(), false);
        results.send(crate::attach_worker::AttachResult {
            request_id: request.request_id, ws_id: request.ws_id, entry: request.entry,
            attempts: 0, session: Some(attached.session), failure: None, tunnel_generation: Some(0),
        }).unwrap();
        app.drain_attach_results();
        assert!(app.workspaces[0].sessions.iter().any(|s| s.uid == "poll-only"));
        assert!(app.tui_sessions_to_push()[&host].iter().find(|r| r.uid == "poll-only").unwrap().preferences.is_none());

        let partial = serde_json::json!({"session_uid":"accented", "task_id":"task-1", "workspace_id":"ws-remote",
            "viewer_preferences":{"uid":"accented", "hidden":false, "idle_timeout_secs":0,
                "burst_threshold":0, "notify_on_idle":false, "color":"orange"}});
        app.remote_session_lists.insert(host.clone(), vec![crate::client_session::parse_daemon_session_summary(&partial).unwrap()]);
        app.adopt_cached_via_deferred_reattach(&cm_daemon::host_id::HostId::local());
        assert!(app.tui_sessions_to_push()[&host][0].preferences.is_none(), "a missing seed remains unknown");

        app.remote_session_lists.insert(host.clone(), vec![parse(Some("orange"))]);
        app.adopt_cached_via_deferred_reattach(&cm_daemon::host_id::HostId::local());
        assert!(!app.unknown_session_preferences.contains(&(host.clone(), "accented".into())));
        assert_eq!(app.workspaces[0].sessions[0].to_manifest_entry().color.as_deref(), Some("orange"));
        assert!(app.workspaces[0].sessions[0].hidden);
        assert_eq!(app.workspaces[0].sessions[0].seeded_from_snapshot.as_deref(), Some("seed-daemon"));
        assert_eq!(app.tui_sessions_to_push()[&host][0].preferences.as_ref().unwrap().color.as_deref(), Some("orange"));

        // A complete new-daemon Added may attach immediately, with all of its
        // saved preferences rather than defaults that a later push could save.
        let preferences = cm_daemon::resume_identity::Preferences {
            uid: "added".into(), color: Some("green".into()), hidden: true,
            seeded_from_snapshot: Some("seed-added".into()), ..Default::default()
        };
        app.apply_manifest_diff_from_host(manager_host(), cm_daemon::manifest::ManifestDiff::Added {
            uid: "added".into(), entry: serde_json::json!({"workspace_id":"ws-remote",
                "session_type":"codex", "color":"green", "viewer_preferences":preferences}),
        });
        app.dispatch_deferred_remote_attaches();
        let request = requests.try_recv().unwrap();
        assert_eq!(request.entry.color.as_deref(), Some("green"));
        assert!(request.entry.hidden);
        assert_eq!(request.entry.seeded_from_snapshot.as_deref(), Some("seed-added"));
        match old_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn watch_adoption_waits_for_manifest_restore() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, _, _) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let (old, _, _) = session_with_injected_exit("other", manager_host(), false);
        let mut ws = workspace_with(old);
        ws.sessions.clear();
        app.workspaces.push(ws);
        app.sessions_restored = false;
        app.apply_manifest_diff_from_host(manager_host(), cm_daemon::manifest::ManifestDiff::Added {
            uid: "early".into(), entry: serde_json::json!({"workspace_id":"ws-remote", "session_type":"codex",
                "viewer_preferences":cm_daemon::resume_identity::Preferences { uid:"early".into(), ..Default::default() }}),
        });
        assert!(app.pending_remote_reattach.is_empty(), "restore the local manifest before adopting watch events");
        match old_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    #[test]
    fn unknown_preferences_reconcile_in_flight_and_user_edit_wins() {
        let _guard = crate::test_support::home_lock();
        let home = tempfile::tempdir().unwrap();
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", home.path());
        let mut app = app_with_manager_host(&home.path().join("daemon.sock"));
        let (worker, requests, results) = crate::attach_worker::AttachWorker::for_test();
        app.attach_worker = Some(worker);
        let host = manager_host();
        let (old, _, _) = session_with_injected_exit("other", host.clone(), false);
        let mut ws = workspace_with(old);
        ws.sessions.clear();
        ws.worktree_path = Some(home.path().to_path_buf());
        app.workspaces.push(ws);
        app.sessions_restored = true;
        let diff = |uid: &str, prefs: Option<cm_daemon::resume_identity::Preferences>| {
            let mut entry = serde_json::json!({"workspace_id":"ws-remote", "session_type":"codex", "label":uid});
            if let Some(prefs) = prefs { entry["viewer_preferences"] = serde_json::to_value(prefs).unwrap(); }
            cm_daemon::manifest::ManifestDiff::Updated { uid: uid.into(), entry }
        };
        let daemon_prefs = |uid: &str| cm_daemon::resume_identity::Preferences {
            uid: uid.into(), color: Some("orange".into()), seeded_from_snapshot: Some("seed".into()),
            ..Default::default()
        };

        app.apply_manifest_diff_from_host(host.clone(), diff("inflight", None));
        app.dispatch_deferred_remote_attaches();
        let req = requests.try_recv().unwrap();
        app.apply_manifest_diff_from_host(host.clone(), diff("inflight", Some(daemon_prefs("inflight"))));
        let (attached, _, _) = session_with_injected_exit("inflight", host.clone(), false);
        results.send(crate::attach_worker::AttachResult {
            request_id: req.request_id, ws_id: req.ws_id, entry: req.entry,
            attempts: 0, session: Some(attached.session), failure: None, tunnel_generation: Some(0),
        }).unwrap();
        app.drain_attach_results();
        assert_eq!(app.workspaces[0].sessions[0].color.as_deref(), Some("orange"));
        assert_eq!(app.workspaces[0].sessions[0].seeded_from_snapshot.as_deref(), Some("seed"));

        app.apply_manifest_diff_from_host(host.clone(), diff("edited", None));
        app.dispatch_deferred_remote_attaches();
        let req = requests.try_recv().unwrap();
        let (attached, _, _) = session_with_injected_exit("edited", host.clone(), false);
        results.send(crate::attach_worker::AttachResult {
            request_id: req.request_id, ws_id: req.ws_id, entry: req.entry,
            attempts: 0, session: Some(attached.session), failure: None, tunnel_generation: Some(0),
        }).unwrap();
        app.drain_attach_results();
        assert!(app.tui_sessions_to_push()[&host].iter().find(|r| r.uid == "edited").unwrap().preferences.is_none());
        app.apply_submit_action(SubmitAction::SaveSessionSettings {
            ws_index: 0, session_index: 1, name: "edited".into(), idle_timeout: 0,
            burst_threshold: 0, hidden: false, notify_on_idle: false, global_perms: false,
            color: Some("blue".into()), member_section: None,
        });
        assert!(!app.unknown_session_preferences.contains(&(host.clone(), "edited".into())));
        assert_eq!(app.tui_sessions_to_push()[&host].iter().find(|r| r.uid == "edited").unwrap()
            .preferences.as_ref().unwrap().color.as_deref(), Some("blue"));
        app.apply_manifest_diff_from_host(host.clone(), diff("edited", Some(daemon_prefs("edited"))));
        assert_eq!(app.workspaces[0].sessions[1].color.as_deref(), Some("blue"), "explicit edit wins");

        app.apply_manifest_diff_from_host(host.clone(), diff("closed", None));
        app.dispatch_deferred_remote_attaches();
        let req = requests.try_recv().unwrap();
        let (attached, _, _) = session_with_injected_exit("closed", host.clone(), false);
        results.send(crate::attach_worker::AttachResult {
            request_id: req.request_id, ws_id: req.ws_id, entry: req.entry,
            attempts: 0, session: Some(attached.session), failure: None, tunnel_generation: Some(0),
        }).unwrap();
        app.drain_attach_results();
        app.tombstone_and_remove(0, |s| s.uid == "closed");
        assert!(app.tui_sessions_to_push()[&host].iter().find(|r| r.uid == "closed").unwrap()
            .preferences.is_none(), "closing an unknown row must not push its defaults");
        match old_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
    }

    /// THE freeze→recovery regression. RED without the fix (the
    /// detection branch in `drain_terminal_events`): the slot would be
    /// marked `exited` and never requeued. GREEN with it: the slot is
    /// preserved, flagged reconnecting, and queued for reattach.
    #[test]
    fn transport_death_on_attached_remote_session_reconnects_instead_of_freezing() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let local_sock = cm_dir.join("daemon.sock");
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&local_sock);
        let (ts, tx, teof) =
            session_with_injected_exit("uid-remote", manager_host(), true);
        let teof = teof.expect("remote session has a transport_eof flag");
        app.workspaces.push(workspace_with(ts));
        // sessions_restored=false → any internal manifest save no-ops
        // (no disk writes); we assert in-memory state only.
        app.sessions_restored = false;

        // The attach stream died: the reader synthesized a child exit
        // (no End frame). Deliver it through the session's event
        // channel exactly as alacritty's EventLoop would.
        tx.send(TermEvent::Exit).expect("send exit");

        app.drain_terminal_events();

        // 1) The slot is NOT torn down — this is the freeze fix.
        let live = &app.workspaces[0].sessions[0];
        assert!(
            !live.session.exited,
            "a transport EOF on a remote attach must NOT mark the slot exited \
             — the daemon-side PTY is still alive",
        );
        // 2) Flagged reconnecting (drives the ⟳ sidebar indicator).
        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-remote")),
            "the session must be marked reconnecting",
        );
        // 3) Requeued into the existing deferred-reattach flow.
        assert_eq!(app.pending_remote_reattach.len(), 1);
        assert_eq!(app.pending_remote_reattach[0].entry.uid, "uid-remote");
        assert_eq!(
            app.pending_remote_reattach[0].entry.host_id,
            manager_host(),
        );
        // 4) The transport-EOF flag was consumed (read-and-clear).
        assert!(
            !teof.load(Ordering::SeqCst),
            "the transport_eof flag is cleared once consumed",
        );

        // --- recovery window: tunnel still down ---------------------
        // The per-host manifest.watch consumer hasn't warmed the
        // tunnel yet (no real ssh), so the reattach drain must PRESERVE
        // the reconnecting slot, never drop it.
        app.drain_deferred_remote_reattach();
        assert_eq!(
            app.pending_remote_reattach.len(),
            1,
            "while the tunnel is down the entry stays queued for retry",
        );
        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-remote")),
            "still reconnecting until the tunnel returns",
        );
        assert_eq!(
            app.workspaces[0].sessions.len(),
            1,
            "the session slot is preserved across the reconnect window",
        );
        assert!(
            !app.workspaces[0].sessions[0].session.exited,
            "the preserved slot is not exited",
        );

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// DESIGN_SEAMLESS_RESTART phase 5 — the LOCAL twin of the freeze
    /// regression above: a daemon re-exec drops every attach socket with no
    /// `End` frame, and the daemon adopts the sessions. A LOCAL
    /// daemon-attached row observing that transport EOF must take the SAME
    /// reconnect path as a remote one — ⟳ (reconnecting) + queued for
    /// reattach, NOT marked exited. RED before phase 5: the `is_remote`
    /// gate in `drain_terminal_events` marked every attached local session
    /// exited on a re-exec even though the daemon had adopted them all.
    ///
    /// Also covers the daemon-down gap: the local host's socket path is
    /// always "live" (`UnixDirect`), so the drain's reattach attempt IS the
    /// probe — with nothing listening it fails as `TransportDown`, stays
    /// queued, and must NOT burn the (session-gone-only) give-up budget.
    #[test]
    fn transport_death_on_attached_local_session_reconnects_instead_of_exiting() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        // Local host socket = cm_dir/daemon.sock — NOTHING listens there
        // (the daemon is mid-restart from this test's perspective).
        let (mut app, _ghost) = app_with_ghost_unix_host(&cm_dir);
        let local = cm_daemon::host_id::HostId::local();
        let (ts, tx, teof) =
            session_with_injected_exit("uid-local-teof", local.clone(), true);
        let teof = teof.expect("daemon-attached local session has the flag");
        let mut ws = workspace_with(ts);
        // A worktree_path so the reattach attempt proceeds to the (failing)
        // dial rather than short-circuiting on a missing path.
        ws.worktree_path = Some(home.join("wt"));
        app.workspaces.push(ws);
        app.sessions_restored = false;

        // The attach stream died at the re-exec: bare EOF, no End frame.
        tx.send(TermEvent::Exit).expect("send exit");
        app.drain_terminal_events();

        // 1) The slot is NOT torn down — the daemon adopted the session.
        assert!(
            !app.workspaces[0].sessions[0].session.exited,
            "a transport EOF on a LOCAL daemon-attached session must NOT mark \
             the slot exited — the re-exec'd daemon adopted the PTY child",
        );
        // 2) Flagged reconnecting (drives the ⟳ sidebar indicator) — the row
        //    must never look healthy while its transport is dead.
        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-local-teof")),
            "the local session must be marked reconnecting (⟳)",
        );
        // 3) Requeued into the SAME deferred-reattach flow as remote rows.
        assert_eq!(app.pending_remote_reattach.len(), 1);
        assert_eq!(app.pending_remote_reattach[0].entry.uid, "uid-local-teof");
        assert_eq!(app.pending_remote_reattach[0].entry.host_id, local);
        // 4) The flag was consumed (read-and-clear).
        assert!(!teof.load(Ordering::SeqCst));

        // --- restart gap: daemon not accepting yet -----------------------
        // Unlike a remote host (whose un-warmed tunnel gates the attempt
        // off), the local drain attempts immediately and the dial fails
        // (connect refused → TransportDown). The entry must stay queued and
        // reconnecting with the give-up budget untouched.
        app.drain_deferred_remote_reattach();
        assert_eq!(
            app.pending_remote_reattach.len(),
            1,
            "while the daemon is down the entry stays queued for retry",
        );
        assert_eq!(
            app.pending_remote_reattach[0].attempts, 0,
            "a TransportDown failure during the restart gap must not burn \
             the give-up budget — only a daemon-confirmed NotFound counts",
        );
        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-local-teof")),
            "still ⟳ until the daemon comes back",
        );
        assert!(!app.workspaces[0].sessions[0].session.exited);

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// Regression pin for the OTHER half of the phase-5 signal: a genuine
    /// daemon-side child exit arrives as a structured `End` frame, so the
    /// reader never latches `transport_eof` — and a LOCAL daemon-attached
    /// session (flag present but FALSE) must tear down exactly as today:
    /// exited, no ⟳, no requeue. This is the distinction that makes the
    /// EOF-without-End signature trustworthy; losing it would resurrect
    /// genuinely-dead sessions as eternal reconnectors.
    #[test]
    fn local_end_frame_exit_still_marks_exited() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let (mut app, _ghost) = app_with_ghost_unix_host(&home.join(".cm"));
        let local = cm_daemon::host_id::HostId::local();
        // Daemon-attached shape (the Arc EXISTS) but the exit came through a
        // structured End frame, so the flag was never latched.
        let (mut ts, tx, _none) =
            session_with_injected_exit("uid-local-end", local, false);
        ts.session.daemon_transport_eof =
            Some(Arc::new(AtomicBool::new(false)));
        app.workspaces.push(workspace_with(ts));
        app.sessions_restored = false;

        tx.send(TermEvent::Exit).expect("send exit");
        app.drain_terminal_events();

        assert!(
            app.workspaces[0].sessions[0].session.exited,
            "an End-frame exit (transport_eof=false) on a local daemon-\
             attached session must mark the slot exited as before",
        );
        assert!(
            app.reconnecting_sessions.is_empty(),
            "a genuine exit never enters the reconnect flow",
        );
        assert!(
            app.pending_remote_reattach.is_empty(),
            "a genuine exit is never requeued for reattach",
        );

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// Legacy continuous orchestrators and managed workers remain visible in
    /// the ordinary main sidebar; plain sessions remain visible too.
    #[test]
    fn legacy_continuous_members_stay_in_main_sidebar() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&home.join(".cm/daemon.sock"));
        app.workspaces.clear();

        let mk = |uid: &str, cont: Option<&str>, mgr: Option<&str>, label: &str| {
            let (mut ts, _tx, _teof) = session_with_injected_exit(
                uid,
                cm_daemon::host_id::HostId::local(),
                false,
            );
            ts.continuous_task_id = cont.map(String::from);
            ts.managed_by_uid = mgr.map(String::from);
            ts.label = label.into();
            ts
        };
        // One workspace: Z-orchestrator + its 2 subtasks (out of label order),
        // a plain session, and an A-orchestrator (no subtasks).
        let mut ws = workspace_with(mk("orch-z", Some("ct-z"), None, "Z orch"));
        ws.sessions.push(mk("sub-b", None, Some("orch-z"), "BUG-2"));
        ws.sessions.push(mk("sub-a", None, Some("orch-z"), "BUG-1"));
        ws.sessions.push(mk("plain", None, None, "plain worker"));
        ws.sessions.push(mk("orch-a", Some("ct-a"), None, "A orch"));
        app.workspaces.push(ws);

        let items = app.visual_items();
        for si in 0..5 {
            assert!(items.iter().any(|item| matches!(item, VisualItem::Session(0, i) if *i == si)));
        }
        let members = app.continuous_members();
        assert!(members.contains(&(0, 0)) && members.contains(&(0, 1))
            && members.contains(&(0, 2)) && members.contains(&(0, 4)));
        assert!(!members.contains(&(0, 3)), "plain sessions are not legacy members");

        match orig {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// Respawn-robust visibility: a subtask whose `managed_by_uid` points at a
    /// PRIOR orchestrator instance (now gone — the orchestrator respawned with a
    /// new uid) still matches the live orchestrator via the TASK tree
    /// (`parent_task_id == orchestrator.task_id`). This is the BUG-007/008 case
    /// the user hit: only the current instance's child (BUG-009) nested before.
    #[test]
    fn legacy_orphaned_worker_stays_in_main_sidebar_via_task_parent() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&home.join(".cm/daemon.sock"));
        app.workspaces.clear();

        let mk = |uid: &str,
                  cont: Option<&str>,
                  mgr: Option<&str>,
                  task: Option<&str>,
                  label: &str| {
            let (mut ts, _tx, _teof) =
                session_with_injected_exit(uid, manager_host(), false);
            ts.continuous_task_id = cont.map(String::from);
            ts.managed_by_uid = mgr.map(String::from);
            ts.task_id = task.map(String::from);
            ts.label = label.into();
            ts
        };
        let mk_task = |tid: &str, parent: Option<&str>| TaskEntry {
            task_id: Some(tid.into()),
            name: tid.into(),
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
            parent_task_id: parent.map(String::from),
            worktree_mode: WorktreeMode::Inherit,
            metadata: None,
        };

        // Orchestrator (uid orch-NEW, task "orch-task"). Its subtask was spawned
        // by the PRIOR instance "orch-OLD" (not present) — managed_by points at
        // the dead uid, but the subtask's task parent is the orchestrator's task.
        let mut ws = workspace_with(mk("orch-NEW", Some("ct"), None, Some("orch-task"), "Orchestrator"));
        ws.sessions.push(mk("sub-orphan", None, Some("orch-OLD"), Some("sub-task"), "BUG-007"));
        app.workspaces.push(ws);
        app.tasks.push(mk_task("orch-task", None));
        app.tasks.push(mk_task("sub-task", Some("orch-task")));

        let items = app.visual_items();
        assert!(items.iter().any(|item| matches!(item, VisualItem::Session(0, 0))));
        assert!(items.iter().any(|item| matches!(item, VisualItem::Session(0, 1))));
        assert!(
            app.continuous_members().contains(&(0, 1)),
            "the orphaned subtask must retain legacy membership matching",
        );

        match orig {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    #[test]
    fn legacy_sessionless_descendants_stay_reachable_in_main_sidebar() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app_with_manager_host(&tmp.path().join("daemon.sock"));
        app.workspaces.clear();
        let (mut orch, _, _) = session_with_injected_exit("orch-new", manager_host(), false);
        orch.continuous_task_id = Some("ct".into());
        // Missing task_id is the restored/adopted-row incident shape.
        orch.task_id = None;
        let mut parent = workspace_with(orch);
        parent.id = "orch-ws".into(); parent.host_id = manager_host();
        app.workspaces.push(parent);
        let task = |id: &str, ws: Option<&str>, parent: Option<&str>, continuous: bool| TaskEntry {
            task_id: Some(id.into()), name: id.into(), api_status: TaskStatus::Running,
            repo_url: None, prompt: None, wip_branch: None, session_id: None, blocked_at: None,
            is_cloud: true, is_continuous: continuous, workspace_id: ws.map(String::from), project: None,
            parent_task_id: parent.map(String::from), worktree_mode: WorktreeMode::Inherit, metadata: None,
        };
        app.tasks.push(task("orch-task", Some("orch-ws"), None, true));
        app.tasks.push(task("middle", None, Some("orch-task"), false));
        app.tasks.push(task("unfinished", Some("empty-ws"), Some("middle"), false));
        let (dummy, _, _) = session_with_injected_exit("dummy", manager_host(), false);
        let mut empty = workspace_with(dummy);
        empty.host_id = manager_host();
        empty.id = "empty-ws".into(); empty.name = "unfinished scraper".into(); empty.sessions.clear();
        app.workspaces.push(empty);
        assert!(app.visual_items_status().iter().any(|v| matches!(v, VisualItem::WorkspaceHeader(1))));
        assert!(app.task_view_visible_workspaces(&app.continuous_members()).contains(&1));
        app.sidebar_filter = Some("unfinished".into());
        assert!(app.visual_items().iter().any(|item| matches!(item, VisualItem::WorkspaceHeader(1))));
        app.sidebar_filter = None;
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(180, 40)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let rendered: String = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
        assert!(rendered.contains("unfinished scraper"), "sessionless workspace must render in the main sidebar");
        let summary = crate::client_session::DaemonSessionSummary {
            color: None,
            viewer_preferences: Some(cm_daemon::resume_identity::Preferences {
                uid: "orch-new".into(), ..Default::default()
            }),
            transcript_bytes: None,
            org: None,
            model: None,
            model_source: None,
            starting_model: None,
            capacity_downgrade_owner_locked: false,
            effort: None,
            effort_source: None,
            session_uid: "orch-new".into(), label: "orchestrator".into(), session_type: "codex".into(),
            managed_by_uid: None, workspace_id: Some("orch-ws".into()), task_id: Some("orch-task".into()),
            workflow_run_id: None, workflow_role: None, worktree_path: None,
            continuous_task_id: Some("ct".into()), cols: None, rows: None, global_perms: false,
        };
        app.remote_session_lists.insert(cm_daemon::host_id::HostId::local(), vec![summary.clone()]);
        app.converge_session_ownership();
        assert!(app.workspaces[0].sessions[0].task_id.is_none(), "host scope applies to cached ownership");
        app.remote_session_lists.insert(manager_host(), vec![summary]);
        app.converge_session_ownership();
        assert_eq!(app.workspaces[0].sessions[0].task_id.as_deref(), Some("orch-task"));
        assert_eq!(app.workspaces[0].sessions[0].uid, "orch-new", "repair must retain identity");
        // Shared/unrelated work must not disappear from main.
        app.tasks.push(task("unrelated", Some("empty-ws"), None, false));
        assert!(app.continuous_empty_workspace_owners().is_empty());
        assert!(app.task_view_visible_workspaces(&app.continuous_members()).contains(&1));
        app.tasks.pop();
        app.workspaces[1].host_id = cm_daemon::host_id::HostId::local();
        assert!(app.continuous_empty_workspace_owners().is_empty(), "different hosts don't inherit ownership");
        app.workspaces[1].host_id = manager_host();
        app.workspaces[1].is_closed = true;
        assert!(!app.visual_items().iter().any(|item| matches!(item, VisualItem::WorkspaceHeader(1))));
    }

    /// Same-task workers (the momentum-detective shape) remain in the main
    /// sidebar. Matching still recognizes prior-instance `managed_by_uid`,
    /// while a user session on the same task remains ordinary.
    #[test]
    fn legacy_same_task_workers_stay_in_main_sidebar_across_respawn() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&home.join(".cm/daemon.sock"));
        app.workspaces.clear();

        let mk = |uid: &str,
                  cont: Option<&str>,
                  mgr: Option<&str>,
                  task: Option<&str>,
                  label: &str| {
            let (mut ts, _tx, _teof) =
                session_with_injected_exit(uid, manager_host(), false);
            ts.continuous_task_id = cont.map(String::from);
            ts.managed_by_uid = mgr.map(String::from);
            ts.task_id = task.map(String::from);
            ts.label = label.into();
            ts
        };
        let mut ws = workspace_with(mk(
            "orch-NEW",
            Some("momentum-detective"),
            None,
            Some("orch-task"),
            "Momentum Detective Orchestrator",
        ));
        ws.sessions.push(mk("w-old", None, Some("orch-OLD"), Some("orch-task"), "detective-0915b19b"));
        ws.sessions.push(mk("w-new", None, Some("orch-NEW"), Some("orch-task"), "detective-6b7c40cc"));
        ws.sessions.push(mk("user-bash", None, None, Some("orch-task"), "operator shell"));
        app.workspaces.push(ws);
        app.tasks.push(TaskEntry {
            task_id: Some("orch-task".into()),
            name: "orch-task".into(),
            api_status: TaskStatus::Running,
            repo_url: None,
            prompt: None,
            wip_branch: None,
            session_id: None,
            blocked_at: None,
            is_cloud: false,
            is_continuous: true,
            workspace_id: None,
            project: None,
            parent_task_id: None,
            worktree_mode: WorktreeMode::Inherit,
            metadata: None,
        });

        let owner_ws = app.workspaces[0].id.clone();
        app.workspaces[0].sessions[0].task_id = None;
        app.tasks.iter_mut().find(|t| t.is_continuous).unwrap().workspace_id = Some(owner_ws);
        let items = app.visual_items();
        for si in 0..4 {
            assert!(items.iter().any(|item| matches!(item, VisualItem::Session(0, i) if *i == si)));
        }
        let members = app.continuous_members();
        assert!(members.contains(&(0, 1)) && members.contains(&(0, 2)));
        assert!(
            !members.contains(&(0, 3)),
            "a user-created session on the orchestrator's task stays in the main sidebar",
        );

        match orig {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// A replaced orchestrator leaves an exit record carrying
    /// `continuous_task_id`; all rows remain visible in the main sidebar and
    /// matching still avoids duplicate membership.
    #[test]
    fn legacy_replaced_orchestrator_rows_stay_visible_once() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&home.join(".cm/daemon.sock"));
        app.workspaces.clear();
        let mk = |uid: &str, cont: Option<&str>, mgr: Option<&str>, task: Option<&str>, label: &str, exited: bool| {
            let (mut ts, _tx, _teof) = session_with_injected_exit(uid, manager_host(), false);
            ts.session.exited = exited;
            ts.continuous_task_id = cont.map(String::from);
            ts.managed_by_uid = mgr.map(String::from);
            ts.task_id = task.map(String::from);
            ts.label = label.into();
            ts
        };
        // Old (exited) orchestrator first in the manifest, then the live one.
        let mut ws = workspace_with(mk("ts-old-orch", Some("health-alert-triage"), None, Some("parent"), "health-alert-triage-orchestrator", true));
        ws.sessions.push(mk("ts-new-orch", Some("health-alert-triage"), None, Some("parent"), "health-alert-triage-orchestrator", false));
        // Worker spawned by the OLD instance on a planning child of the parent.
        ws.sessions.push(mk("ts-fire", None, Some("ts-old-orch"), Some("child-fire"), "fire-909741f0", false));
        app.workspaces.push(ws);
        for (id, parent) in [("parent", None), ("child-fire", Some("parent"))] {
            app.tasks.push(TaskEntry {
                task_id: Some(id.into()),
                name: id.into(),
                api_status: TaskStatus::Running,
                repo_url: None,
                prompt: None,
                wip_branch: None,
                session_id: None,
                blocked_at: None,
                is_cloud: false,
                is_continuous: parent.is_none(),
                workspace_id: None,
                project: None,
                parent_task_id: parent.map(String::from),
                worktree_mode: WorktreeMode::Inherit,
                metadata: None,
            });
        }
        let items = app.visual_items();
        for si in 0..3 {
            assert!(items.iter().any(|item| matches!(item, VisualItem::Session(0, i) if *i == si)));
        }
        let members = app.continuous_members();
        assert!(members.contains(&(0, 0)) && members.contains(&(0, 1))
            && members.contains(&(0, 2)));

        match orig {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// Dispatch-pending (○) wiring: `session_dispatch_pending` resolves the
    /// poller cache by (host, continuous_task_id) and applies the
    /// planning-liveness filter — the PERF-083 / PERF-088 exemplar from the
    /// 2026-07-18 gap: an issue with no subtask stays pending; one whose
    /// subtask maps to a live planning task drops; a report cached under a
    /// DIFFERENT host never bleeds onto this host's orchestrator row.
    #[test]
    fn session_dispatch_pending_keys_by_host_and_filters_live_subtasks() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&home.join(".cm/daemon.sock"));
        app.workspaces.clear();

        let (mut orch, _tx, _teof) =
            session_with_injected_exit("orch", manager_host(), false);
        orch.continuous_task_id = Some("perf-triage".into());
        orch.label = "Perf Triage Orchestrator".into();
        app.workspaces.push(workspace_with(orch));

        let issue = |id: &str, subtask: Option<&str>| {
            cm_daemon::continuous::dispatch_pending::PendingIssue {
                issue_id: id.into(),
                title: None,
                directive_date: "2026-07-18".into(),
                subtask_task_id: subtask.map(String::from),
            }
        };
        // The live subtask planning row that suppresses PERF-088.
        app.tasks.push(TaskEntry {
            task_id: Some("94e3b1aa".into()),
            name: "perf-088-investigate".into(),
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
        let report: std::collections::HashMap<_, _> = [(
            "perf-triage".to_string(),
            vec![issue("PERF-088", Some("94e3b1aa")), issue("PERF-083", None)],
        )]
        .into();

        // Cached under the WRONG host → nothing renders for this session.
        app.continuous_dispatch_pending
            .insert(cm_daemon::host_id::HostId::local(), report.clone());
        let ts = &app.workspaces[0].sessions[0];
        assert!(
            app.session_dispatch_pending(ts).is_empty(),
            "a local-host report must not light a manager-host orchestrator",
        );

        // Cached under the session's host → PERF-083 only.
        app.continuous_dispatch_pending
            .insert(manager_host(), report);
        let ts = &app.workspaces[0].sessions[0];
        let pending = app.session_dispatch_pending(ts);
        assert_eq!(
            pending.iter().map(|i| i.issue_id.as_str()).collect::<Vec<_>>(),
            vec!["PERF-083"],
            "live-subtask PERF-088 must be filtered; subtask-less PERF-083 stays",
        );

        match orig {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// A subtask with multiple sessions remains visible with its managed
    /// worker membership intact after the dedicated grouping is retired.
    #[test]
    fn legacy_extra_worker_sessions_stay_in_main_sidebar() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&home.join(".cm/daemon.sock"));
        app.workspaces.clear();

        let mk = |uid: &str,
                  cont: Option<&str>,
                  mgr: Option<&str>,
                  task: Option<&str>,
                  stype: &str,
                  label: &str| {
            let (mut ts, _tx, _teof) =
                session_with_injected_exit(uid, manager_host(), false);
            ts.continuous_task_id = cont.map(String::from);
            ts.managed_by_uid = mgr.map(String::from);
            ts.task_id = task.map(String::from);
            ts.session_type = stype.into();
            ts.label = label.into();
            ts
        };
        let mk_task = |tid: &str, parent: Option<&str>| TaskEntry {
            task_id: Some(tid.into()),
            name: tid.into(),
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
            parent_task_id: parent.map(String::from),
            worktree_mode: WorktreeMode::Inherit,
            metadata: None,
        };

        // Orchestrator + two subtasks; the FIRST subtask (BUG-8) has BOTH its
        // agent AND a bash session the operator added to the same task.
        let mut ws = workspace_with(mk(
            "orch",
            Some("ct"),
            None,
            Some("orch-task"),
            "claude",
            "Orchestrator",
        ));
        ws.sessions
            .push(mk("agent-8", None, Some("orch"), Some("task-8"), "claude", "BUG-8"));
        ws.sessions
            .push(mk("bash-8", None, None, Some("task-8"), "bash", "bash"));
        ws.sessions
            .push(mk("agent-9", None, Some("orch"), Some("task-9"), "claude", "BUG-9"));
        app.workspaces.push(ws);
        app.tasks.push(mk_task("orch-task", None));
        app.tasks.push(mk_task("task-8", Some("orch-task")));
        app.tasks.push(mk_task("task-9", Some("orch-task")));

        let items = app.visual_items();
        for si in 0..4 {
            assert!(items.iter().any(|item| matches!(item, VisualItem::Session(0, i) if *i == si)));
        }
        let members = app.continuous_members();
        assert!(members.contains(&(0, 0)) && members.contains(&(0, 1))
            && members.contains(&(0, 2)) && members.contains(&(0, 3)));

        match orig {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// Legacy continuous sessions render in the ordinary main sidebar. The
    /// compatibility toggle does not move or hide them.
    #[test]
    fn legacy_sessions_stay_in_main_sidebar_for_old_toggle_values() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&home.join(".cm/daemon.sock"));
        app.workspaces.clear();
        let (mut orch, _t, _e) = session_with_injected_exit(
            "orch",
            cm_daemon::host_id::HostId::local(),
            false,
        );
        orch.continuous_task_id = Some("ct".into());
        orch.label = "orch".into();
        let mut ws = workspace_with(orch);
        let (mut plain, _t2, _e2) = session_with_injected_exit(
            "plain",
            cm_daemon::host_id::HostId::local(),
            false,
        );
        plain.label = "plain".into();
        ws.sessions.push(plain);
        app.workspaces.push(ws);

        // Both old toggle values leave all sessions in the main sidebar.
        for on in [false, true] {
            app.continuous_column_on = on;
            let main = app.visual_items();
            assert!(
                !main.iter().any(|v| matches!(v, VisualItem::ContinuousHeader)),
                "column_on={on}: main sidebar must never carry a ContinuousHeader",
            );
            assert!(
                main.iter().any(|v| matches!(v, VisualItem::Session(0, 0))),
                "column_on={on}: the orchestrator belongs in the main sidebar",
            );
            assert!(
                main.iter().any(|v| matches!(v, VisualItem::Session(0, 1))),
                "column_on={on}: the plain session must stay in the main sidebar",
            );
        }

        match orig {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// The retired lateral navigation is a compatibility no-op.
    #[test]
    fn retired_column_navigation_is_a_no_op() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app_with_manager_host(&tmp.path().join("daemon.sock"));
        app.workspaces.clear();
        let (mut orch, _t, _e) = session_with_injected_exit(
            "orch", cm_daemon::host_id::HostId::local(), false,
        );
        orch.continuous_task_id = Some("ct".into());
        let mut ws = workspace_with(orch);
        let (mut sub, _t2, _e2) = session_with_injected_exit(
            "sub", cm_daemon::host_id::HostId::local(), false,
        );
        sub.managed_by_uid = Some("orch".into());
        ws.sessions.push(sub);
        app.workspaces.push(ws);
        app.continuous_column_on = true;
        app.cursor = Cursor::Workspace(0);
        app.cursor_column = SidebarColumn::Main;
        app.step_column(1);
        assert_eq!(app.cursor_column, SidebarColumn::Main);
        assert_eq!(app.cursor, Cursor::Workspace(0));
        assert_eq!(app.visual_items().iter().filter(|v| matches!(v, VisualItem::Session(..))).count(), 2);
    }

    /// Reported bug: `A-a` on an EMPTY workspace whose host is REMOTE spawned a
    /// fresh LOCAL claude (in `$HOME`, since the remote worktree path doesn't
    /// exist locally) — orphaning the real daemon-owned session. `attach_active`
    /// hardcoded `spawn_host = local`. Fix: it derives the host from the
    /// WORKSPACE and, for a remote workspace, re-arms the deferred-reattach
    /// worklist (picking up an entry stranded in `skipped_manifest_entries`)
    /// instead of spawning anything local.
    #[test]
    fn attach_active_on_empty_remote_workspace_rearms_reattach_not_local_spawn() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&home.join(".cm/daemon.sock"));
        app.workspaces.clear();

        // An empty `manager` workspace whose remote session ended up stranded
        // in `skipped_manifest_entries` (the bug-001 ghost-row shape: the
        // restore-time reattach failed and the entry was dropped from the
        // retry queue, leaving the workspace with no live session).
        let (seed, _t, _e) =
            session_with_injected_exit("seed", manager_host(), false);
        let mut ws = workspace_with(seed);
        ws.id = "ws-mgr".into();
        ws.host_id = manager_host();
        ws.worktree_path = Some(std::path::PathBuf::from("/remote/only/wt"));
        ws.sessions.clear();
        app.workspaces.push(ws);

        let (ghost_ts, _t2, _e2) =
            session_with_injected_exit("uid-ghost", manager_host(), false);
        let entry = ghost_ts.to_manifest_entry();
        assert_eq!(entry.uid, "uid-ghost");
        assert_eq!(entry.host_id, manager_host());
        app.skipped_manifest_entries
            .insert("ws-mgr".into(), vec![entry]);

        // Focus the empty remote workspace and attach.
        app.cursor = Cursor::Workspace(0);
        let before_pending = app.pending_remote_reattach.len();
        app.attach_active();

        // NO local session was spawned into the workspace.
        assert!(
            app.workspaces[0].sessions.is_empty(),
            "A-a on a remote workspace MUST NOT spawn a local session",
        );
        // The stranded remote entry was re-armed for reattach.
        assert_eq!(
            app.pending_remote_reattach.len(),
            before_pending + 1,
            "the stranded skipped entry must be re-queued for deferred reattach",
        );
        assert!(
            app.pending_remote_reattach
                .iter()
                .any(|p| p.entry.uid == "uid-ghost"),
            "the re-armed entry must be the stranded ghost uid",
        );
        // Status tells the operator we're reconnecting the REMOTE session.
        let (msg, _) = app.status_msg.clone().expect("status message set");
        assert!(
            msg.contains("Reconnecting") && msg.contains("manager"),
            "status must say it's reconnecting the remote session: {}",
            msg,
        );

        match orig {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// #24: a rotation respawns a remote session at the same uid; the
    /// `Added` diff rebinds the exited slot in place. A slot already being
    /// reattached, or on another host, is left alone.
    #[test]
    fn a_respawned_remote_uid_reattaches_its_exited_slot() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let local_sock = home.join(".cm/daemon.sock");
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }
        let mut app = app_with_manager_host(&local_sock);
        let (mut rotated, _tx, _teof) = session_with_injected_exit("uid-rot", manager_host(), false);
        rotated.session.exited = true;
        app.workspaces.push(workspace_with(rotated));

        assert!(!app.reattach_respawned(&cm_daemon::host_id::HostId::local(), "uid-rot"), "wrong host");
        assert!(app.reattach_respawned(&manager_host(), "uid-rot"));
        assert!(!app.workspaces[0].sessions[0].session.exited);
        assert!(app.reconnecting_sessions.contains(&test_key(&app, "uid-rot")));
        assert_eq!(app.pending_remote_reattach.iter().filter(|p| p.entry.uid == "uid-rot").count(), 1);
        // A second diff while the reattach is queued does not queue twice.
        app.workspaces[0].sessions[0].session.exited = true;
        assert!(!app.reattach_respawned(&manager_host(), "uid-rot"));
        assert_eq!(app.pending_remote_reattach.iter().filter(|p| p.entry.uid == "uid-rot").count(), 1);
        // A live slot (never exited) needs nothing.
        assert!(!app.reattach_respawned(&manager_host(), "uid-other"));

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// S4: the `A-r` "reconnect now" lever (`nudge_remote_reconnects`). It
    /// REVIVES a remote session that gave up (settled to `exited` — the daemon
    /// may have restored it since), ACCELERATES an in-flight reconnect (clears
    /// the throttle + resets the attempt budget), and leaves LOCAL sessions
    /// alone (they have no remote daemon to reattach to).
    #[test]
    fn ar_nudge_revives_exited_remote_accelerates_pending_ignores_local() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let local_sock = home.join(".cm/daemon.sock");
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&local_sock);
        app.sessions_restored = false;

        // (a) A remote session that GAVE UP (settled to exited).
        let (mut gaveup, _g_tx, _g_teof) =
            session_with_injected_exit("uid-gaveup", manager_host(), false);
        gaveup.session.exited = true;
        app.workspaces.push(workspace_with(gaveup));

        // (b) A LOCAL exited session — must be left alone.
        let (mut local_ts, _l_tx, _l_teof) = session_with_injected_exit(
            "uid-local",
            cm_daemon::host_id::HostId::local(),
            false,
        );
        local_ts.session.exited = true;
        app.workspaces[0].sessions.push(local_ts);

        // (c) An in-flight reconnect with a SPENT budget + recent attempt.
        let (recon, _r_tx, _r_teof) =
            session_with_injected_exit("uid-recon", manager_host(), false);
        let recon_entry = recon.to_manifest_entry();
        app.workspaces[0].sessions.push(recon);
        { let key = test_key(&app, "uid-recon"); app.reconnecting_sessions.insert(key) };
        let mut spent = PendingRemoteReattach::new("ws-remote".into(), recon_entry);
        spent.attempts = 10;
        spent.last_attempt_at = Some(Instant::now());
        app.pending_remote_reattach.push(spent);

        let nudged = app.nudge_remote_reconnects();
        assert!(nudged >= 2, "revived + accelerated counted");

        // (a) revived: exited cleared, reconnecting, queued.
        let g = app.workspaces[0]
            .sessions
            .iter()
            .find(|s| s.uid == "uid-gaveup")
            .unwrap();
        assert!(!g.session.exited, "exited cleared so the reconnect can rebind");
        assert!(app.reconnecting_sessions.contains(&test_key(&app, "uid-gaveup")));
        assert!(app
            .pending_remote_reattach
            .iter()
            .any(|p| p.entry.uid == "uid-gaveup"));

        // (b) local untouched.
        let l = app.workspaces[0]
            .sessions
            .iter()
            .find(|s| s.uid == "uid-local")
            .unwrap();
        assert!(l.session.exited, "local sessions are never reattached");
        assert!(!app.reconnecting_sessions.contains(&test_key(&app, "uid-local")));

        // (c) accelerated: throttle cleared + budget reset.
        let pr = app
            .pending_remote_reattach
            .iter()
            .find(|p| p.entry.uid == "uid-recon")
            .unwrap();
        assert_eq!(pr.attempts, 0, "A-r reset the attempt budget");
        assert!(pr.last_attempt_at.is_none(), "A-r cleared the retry throttle");

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    // --- S4: A-r force-reconnects the FOCUSED remote session ---------------

    /// THE S4 fix: A-r force-reconnects the focused remote session even when
    /// it's in the attached-but-dead LIMBO state (not exited, not reconnecting,
    /// not queued) that steps 1-2 miss — the "A-r doesn't clear a frozen remote
    /// pane" gap.
    #[test]
    fn a_r_force_reconnects_focused_limbo_remote_session() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&home.join(".cm/daemon.sock"));
        app.sessions_restored = false;
        // Attached-but-dead: not exited, not reconnecting, not queued.
        let (ts, _tx, _teof) = session_with_injected_exit("uid-limbo", manager_host(), false);
        app.workspaces.push(workspace_with(ts));
        app.cursor = Cursor::Session(0, 0); // focus it
        assert!(!app.reconnecting_sessions.contains(&test_key(&app, "uid-limbo")));

        let n = app.nudge_remote_reconnects();

        assert!(n >= 1, "the forced reconnect is counted");
        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-limbo")),
            "A-r must force-reconnect the focused limbo remote session",
        );
        assert!(
            app.pending_remote_reattach
                .iter()
                .any(|p| p.entry.uid == "uid-limbo"),
            "and enqueue it for rebind",
        );

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// Surgical: an UNFOCUSED healthy remote session is NOT torn down by A-r —
    /// only the focused one. This is what avoids the "A-r made all remote
    /// sessions unresponsive" blanket-blip behavior.
    #[test]
    fn a_r_force_reconnect_leaves_unfocused_remote_session_alone() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&home.join(".cm/daemon.sock"));
        app.sessions_restored = false;
        let (a, _a_tx, _a_teof) = session_with_injected_exit("uid-a", manager_host(), false);
        app.workspaces.push(workspace_with(a));
        let (b, _b_tx, _b_teof) = session_with_injected_exit("uid-b", manager_host(), false);
        app.workspaces[0].sessions.push(b);
        app.cursor = Cursor::Session(0, 0); // focus uid-a only

        app.nudge_remote_reconnects();

        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-a")),
            "focused remote session is force-reconnected",
        );
        assert!(
            !app.reconnecting_sessions.contains(&test_key(&app, "uid-b")),
            "an UNFOCUSED healthy remote session must be left alone (no blanket blip)",
        );
        assert!(
            !app.pending_remote_reattach
                .iter()
                .any(|p| p.entry.uid == "uid-b"),
        );

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// A focused LOCAL session is never force-reconnected (no remote daemon to
    /// reattach to).
    #[test]
    fn a_r_focused_local_session_not_reconnected() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&home.join(".cm/daemon.sock"));
        app.sessions_restored = false;
        let (ts, _tx, _teof) = session_with_injected_exit(
            "uid-local",
            cm_daemon::host_id::HostId::local(),
            false,
        );
        app.workspaces.push(workspace_with(ts));
        app.cursor = Cursor::Session(0, 0);

        app.nudge_remote_reconnects();

        assert!(!app.reconnecting_sessions.contains(&test_key(&app, "uid-local")));
        assert!(app.pending_remote_reattach.is_empty());

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// TRULY-LOCAL-PTY sessions (built via `Session::new` — the gcloud
    /// backtest watch pane, the bash fallback) are completely unaffected:
    /// a child exit marks them exited as before — no reconnect, no requeue.
    /// They carry no `daemon_transport_eof` Arc (`None`), so the
    /// transport-death branch can never fire. (Daemon-attached LOCAL rows
    /// DO carry the Arc since DESIGN_SEAMLESS_RESTART phase 5 — see
    /// `transport_death_on_attached_local_session_reconnects_instead_of_exiting`.)
    #[test]
    fn local_session_exit_is_unaffected_by_reconnect_path() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".cm")).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        let (ts, tx, teof) = session_with_injected_exit(
            "uid-local",
            cm_daemon::host_id::HostId::local(),
            false,
        );
        assert!(
            teof.is_none(),
            "truly-local-PTY sessions carry no transport_eof flag",
        );
        app.workspaces.push(workspace_with(ts));
        app.sessions_restored = false;

        tx.send(TermEvent::Exit).expect("send exit");
        app.drain_terminal_events();

        let live = &app.workspaces[0].sessions[0];
        assert!(
            live.session.exited,
            "a local child exit still marks the slot exited",
        );
        assert!(
            app.reconnecting_sessions.is_empty(),
            "local sessions never enter the reconnect path",
        );
        assert!(
            app.pending_remote_reattach.is_empty(),
            "local sessions are never requeued for remote reattach",
        );

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// "No lost work" guarantee: a queued workflow prompt must NOT be
    /// consumed (delivered against the dead EventLoop) while the remote
    /// session's attach stream is down — it stays queued for the post-rebind
    /// flush. Covers BOTH the in-tick path (the stream dies this drain) and
    /// the snapshot path (already reconnecting from a prior tick). RED without
    /// the pending-write gate: `deliver_pending_write` would `take()` the
    /// ready prompt and lose it.
    #[test]
    fn queued_prompt_survives_while_remote_session_reconnecting() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let local_sock = cm_dir.join("daemon.sock");
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&local_sock);
        // Remote session with a workflow prompt queued and unconditionally
        // READY (hard_deadline in the past), so the ONLY thing that can stop
        // its delivery is the reconnect gate.
        let (mut ts, tx, _teof) =
            session_with_injected_exit("uid-remote", manager_host(), true);
        ts.pending_prompt = Some(PendingWrite {
            text: "review the unstaged diff".into(),
            submit: true,
            earliest_deliver_at: Instant::now() - Duration::from_secs(1),
            require_quiet: Duration::from_millis(0),
            hard_deadline: Instant::now() - Duration::from_millis(1),
        });
        app.workspaces.push(workspace_with(ts));
        app.sessions_restored = false;

        // Sanity: the prompt really is ready — without the gate it WOULD be
        // delivered/consumed this tick.
        assert!(
            App::ready_for_write(
                &app.workspaces[0].sessions[0].session,
                app.workspaces[0].sessions[0].pending_prompt.as_ref().unwrap(),
                Instant::now(),
            ),
            "prompt must be ready so the test actually exercises the gate",
        );

        // --- in-tick path: the stream dies THIS drain ---------------
        tx.send(TermEvent::Exit).expect("send exit");
        app.drain_terminal_events();

        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-remote")),
            "session entered reconnecting state",
        );
        assert!(
            app.workspaces[0].sessions[0].pending_prompt.is_some(),
            "a queued prompt must NOT be consumed in the same tick the stream \
             dies — it would be silently lost against the dead EventLoop",
        );

        // --- snapshot path: still reconnecting next tick ------------
        app.drain_terminal_events();
        assert!(
            app.workspaces[0].sessions[0].pending_prompt.is_some(),
            "the prompt must keep surviving on subsequent reconnecting ticks \
             (seeded from the reconnecting snapshot), not just the first",
        );

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// Closing a session during the offline window must cancel its reconnect
    /// bookkeeping so `drain_deferred_remote_reattach` can't resurrect it once
    /// the tunnel returns. RED without the `forget_reconnect_state` call on the
    /// close path: the queued reattach work item survives the close and would
    /// re-create the session the user explicitly removed.
    #[test]
    fn closing_a_reconnecting_session_prevents_resurrection() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let local_sock = cm_dir.join("daemon.sock");
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let mut app = app_with_manager_host(&local_sock);
        let (ts, _tx, _teof) =
            session_with_injected_exit("uid-remote", manager_host(), false);
        app.workspaces.push(workspace_with(ts));
        // Reconnecting state: marked + queued for reattach (what
        // drain_pty_events would have set up when the stream died).
        { let key = test_key(&app, "uid-remote"); app.reconnecting_sessions.insert(key) };
        app.pending_remote_reattach.push(PendingRemoteReattach::new(
            "ws-remote".to_string(),
            app.workspaces[0].sessions[0].to_manifest_entry(),
        ));
        app.sessions_restored = false;

        // User closes the session during the offline window.
        app.cursor = Cursor::Session(0, 0);
        app.close_active_session();

        // Both reconnect collections are cleared by the close.
        assert!(
            app.reconnecting_sessions.is_empty(),
            "the reconnecting marker must be cleared on close",
        );
        assert!(
            app.pending_remote_reattach.is_empty(),
            "the queued reattach work item must be cancelled on close",
        );
        assert!(
            app.workspaces[0].sessions.is_empty(),
            "the session slot is removed",
        );

        // The deferred drain has nothing to act on — no resurrection.
        app.drain_deferred_remote_reattach();
        assert!(
            app.workspaces[0].sessions.is_empty(),
            "a session closed while offline must NOT be resurrected on reconnect",
        );
        assert!(
            app.pending_remote_reattach.is_empty(),
            "still nothing queued after the drain",
        );

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// App + a REMOTE host on a Unix transport whose socket doesn't exist.
    /// `live_socket_path` for a UnixDirect handle is ALWAYS `Some` (it's
    /// "always bound"), so the deferred-reattach drain treats the tunnel as UP
    /// and ATTEMPTS the reattach — but the attach RPCs then fail (no daemon
    /// behind the socket). That's the transient-failure-with-tunnel-up shape
    /// the bounded retry must survive, without any real ssh.
    fn app_with_ghost_unix_host(
        cm_dir: &std::path::Path,
    ) -> (App, cm_daemon::host_id::HostId) {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        let ghost = cm_daemon::host_id::HostId::new("ghost");
        let hosts = crate::hosts::HostsConfig {
            hosts: vec![
                crate::hosts::HostConfig {
                    id: cm_daemon::host_id::HostId::local(),
                    transport: crate::hosts::HostTransport::Unix {
                        socket: cm_dir.join("daemon.sock"),
                    },
                    default: true,
                    operator_token: None,
                    operator_token_file: None,
                },
                crate::hosts::HostConfig {
                    id: ghost.clone(),
                    transport: crate::hosts::HostTransport::Unix {
                        socket: cm_dir.join("ghost-nonexistent.sock"),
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
        (app, ghost)
    }

    /// Like [`app_with_ghost_unix_host`] but the ghost host points at a
    /// specific (caller-provided) socket — used with `spawn_inproc_daemon` so
    /// an attach reaches a LIVE daemon and gets a genuine `NotFound`
    /// (classified `SessionGone`) rather than a dead-socket connect error
    /// (classified `TransportDown`).
    fn app_with_daemon_host(
        cm_dir: &std::path::Path,
        daemon_sock: &std::path::Path,
    ) -> (App, cm_daemon::host_id::HostId) {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        let ghost = cm_daemon::host_id::HostId::new("ghost");
        let hosts = crate::hosts::HostsConfig {
            hosts: vec![
                crate::hosts::HostConfig {
                    id: cm_daemon::host_id::HostId::local(),
                    transport: crate::hosts::HostTransport::Unix {
                        socket: cm_dir.join("daemon.sock"),
                    },
                    default: true,
                    operator_token: None,
                    operator_token_file: None,
                },
                crate::hosts::HostConfig {
                    id: ghost.clone(),
                    transport: crate::hosts::HostTransport::Unix {
                        socket: daemon_sock.to_path_buf(),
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
        (app, ghost)
    }

    /// A reconnecting remote session whose tunnel is UP but whose reattach
    /// attempt fails (no daemon) must KEEP retrying — not be flipped to exited
    /// on the first failure. `live_socket_path()` only proves the forwarded
    /// socket exists; the attach RPCs can still lose a transient race right
    /// after a tunnel respawn while the daemon session is alive. RED without
    /// the bounded-retry change: a single `None` marks the slot exited.
    #[test]
    fn transient_reattach_failure_keeps_retrying_not_immediately_exited() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let (mut app, ghost) = app_with_ghost_unix_host(&cm_dir);
        // Sanity: the drain WILL attempt (tunnel reported up).
        assert!(
            app.host_pool.live_socket_path(&ghost).is_some(),
            "a UnixDirect host always reports a live socket path",
        );

        let (ts, _tx, _teof) =
            session_with_injected_exit("uid-remote", ghost.clone(), false);
        let mut ws = workspace_with(ts);
        // A worktree_path so try_reattach proceeds to the (failing) dial
        // rather than short-circuiting on a missing path.
        ws.worktree_path = Some(home.join("wt"));
        app.workspaces.push(ws);
        { let key = test_key(&app, "uid-remote"); app.reconnecting_sessions.insert(key) };
        app.pending_remote_reattach.push(PendingRemoteReattach::new(
            "ws-remote".to_string(),
            app.workspaces[0].sessions[0].to_manifest_entry(),
        ));
        app.sessions_restored = false;

        // One drain tick: the reattach fails, but it's the FIRST failure.
        app.drain_deferred_remote_reattach();

        assert!(
            !app.workspaces[0].sessions[0].session.exited,
            "a transient reattach failure must NOT immediately mark the slot \
             exited — the daemon session may still be alive (post-respawn \
             race); this is the freeze the bounded retry prevents",
        );
        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-remote")),
            "the session stays reconnecting and keeps retrying",
        );
        assert_eq!(
            app.pending_remote_reattach.len(),
            1,
            "the reattach work item stays queued for the next attempt",
        );
        assert_eq!(
            app.pending_remote_reattach[0].attempts, 0,
            "a TRANSPORT-DOWN failure (dead socket) must NOT burn the give-up \
             budget — the daemon session is presumed alive, so it retries \
             indefinitely (cm/fix-frozen-remote-session); only a daemon-\
             confirmed NotFound counts toward the cap",
        );

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// A transport-down reattach NEVER settles to exited, no matter how long the
    /// outage lasts — the daemon session is presumed alive, so the slot stays
    /// reconnecting until the transport recovers. This is the core of the
    /// frozen-remote-session fix: a deploy restart / tunnel churn that keeps the
    /// forwarded socket un-dialable must not tear a live session down.
    #[test]
    fn transport_down_reattach_never_settles_to_exited() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let (mut app, ghost) = app_with_ghost_unix_host(&cm_dir);
        let (ts, _tx, _teof) =
            session_with_injected_exit("uid-remote", ghost.clone(), false);
        let mut ws = workspace_with(ts);
        ws.worktree_path = Some(home.join("wt"));
        app.workspaces.push(ws);
        { let key = test_key(&app, "uid-remote"); app.reconnecting_sessions.insert(key) };
        // Pre-load WAY past the old give-up bound to prove there is no cap for
        // transport-down failures.
        let mut item = PendingRemoteReattach::new(
            "ws-remote".to_string(),
            app.workspaces[0].sessions[0].to_manifest_entry(),
        );
        item.attempts = REMOTE_REATTACH_MAX_ATTEMPTS + 50;
        app.pending_remote_reattach.push(item);
        app.sessions_restored = false;

        app.drain_deferred_remote_reattach();

        assert!(
            !app.workspaces[0].sessions[0].session.exited,
            "a transport-down failure never marks the slot exited, even far past \
             the (session-gone-only) give-up bound",
        );
        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-remote")),
            "the slot stays reconnecting through a sustained transport outage",
        );
        assert_eq!(
            app.pending_remote_reattach.len(),
            1,
            "the work item stays queued to retry once the transport recovers",
        );

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    // --- S5: socket-HUP watchdog (spinning-reader / CPU fix) ---------------

    /// THE S5 fix: an attached remote session whose attach socket has HUNG UP
    /// (peer closed → `POLLHUP`) is re-queued for reconnect AND its EventLoop is
    /// shut down — even when the tunnel generation is CURRENT (the fd HUP'd
    /// before any respawn). RED before S5: alacritty spins on the `POLLHUP` at
    /// 100% CPU and the session freezes.
    #[test]
    fn hung_up_attach_socket_requeues_remote_session() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let (mut app, ghost) = app_with_ghost_unix_host(&cm_dir);

        let (mut ts, _tx, _teof) = session_with_injected_exit("uid-hup", ghost.clone(), false);
        // Make the attach fd look hung-up: a connected pair whose peer we drop
        // → the kept end reports POLLHUP on poll.
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(b);
        ts.session.attach_hup_fd = Some(std::os::fd::OwnedFd::from(a));
        app.workspaces.push(workspace_with(ts));
        // Generation is CURRENT — so the HUP (not staleness) is the trigger.
        { let key = test_key(&app, "uid-hup"); app.attached_tunnel_generation.insert(key, 1) };
        app.host_pool.set_tunnel_generation_for_test(&ghost, 1);

        app.requeue_stale_generation_remote_sessions();

        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-hup")),
            "a hung-up attach socket must be re-queued even at the current gen",
        );
        assert!(
            app.pending_remote_reattach
                .iter()
                .any(|p| p.entry.uid == "uid-hup"),
        );
        assert!(
            !app.attached_tunnel_generation.contains_key(&test_key(&app, "uid-hup")),
            "the generation record is cleared on requeue",
        );
    }

    /// DESIGN_SEAMLESS_RESTART phase 5: the S5 HUP probe covers LOCAL
    /// daemon-attached rows too. A daemon re-exec closes every attach
    /// socket; when alacritty's EventLoop spins on the `POLLHUP` instead of
    /// reading the EOF (so `transport_eof` never latches — the half-open
    /// shape), the watchdog must route the local row into the reconnect
    /// flow instead of leaving it frozen. RED before phase 5: locals were
    /// skipped wholesale.
    #[test]
    fn hung_up_attach_socket_requeues_local_session_too() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let (mut app, _ghost) = app_with_ghost_unix_host(&cm_dir);
        let local = cm_daemon::host_id::HostId::local();

        let (mut ts, _tx, _teof) =
            session_with_injected_exit("uid-local-hup", local.clone(), false);
        // Make the attach fd look hung-up: a connected pair whose peer we
        // drop → the kept end reports POLLHUP on poll (the re-exec closing
        // the daemon side of the attach socket).
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(b);
        ts.session.attach_hup_fd = Some(std::os::fd::OwnedFd::from(a));
        app.workspaces.push(workspace_with(ts));

        app.requeue_stale_generation_remote_sessions();

        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-local-hup")),
            "a hung-up LOCAL attach socket must be re-queued (⟳), not frozen",
        );
        assert!(
            app.pending_remote_reattach
                .iter()
                .any(|p| p.entry.uid == "uid-local-hup"),
        );
        assert!(
            !app.workspaces[0].sessions[0].session.exited,
            "the slot is preserved for the rebind",
        );
        // Locals stay out of the tunnel-generation records (no tunnel).
        assert!(
            !app.attached_tunnel_generation.contains_key(&test_key(&app, "uid-local-hup")),
        );
    }

    /// A HEALTHY (still-connected) LOCAL attach socket is left alone by the
    /// watchdog — the phase-5 extension must not blip working local rows.
    #[test]
    fn healthy_local_attach_socket_not_requeued_by_hup_watchdog() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let (mut app, _ghost) = app_with_ghost_unix_host(&cm_dir);
        let local = cm_daemon::host_id::HostId::local();

        let (mut ts, _tx, _teof) =
            session_with_injected_exit("uid-local-ok", local, false);
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        ts.session.attach_hup_fd = Some(std::os::fd::OwnedFd::from(a));
        app.workspaces.push(workspace_with(ts));

        app.requeue_stale_generation_remote_sessions();

        assert!(!app.reconnecting_sessions.contains(&test_key(&app, "uid-local-ok")));
        assert!(app.pending_remote_reattach.is_empty());
        drop(b); // keep the peer alive across the poll above
    }

    /// A HEALTHY (still-connected) attach socket is NOT requeued by the HUP
    /// watchdog — no false teardown of a working remote session.
    #[test]
    fn healthy_attach_socket_not_requeued_by_hup_watchdog() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let (mut app, ghost) = app_with_ghost_unix_host(&cm_dir);

        let (mut ts, _tx, _teof) = session_with_injected_exit("uid-ok", ghost.clone(), false);
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        ts.session.attach_hup_fd = Some(std::os::fd::OwnedFd::from(a));
        app.workspaces.push(workspace_with(ts));
        { let key = test_key(&app, "uid-ok"); app.attached_tunnel_generation.insert(key, 1) };
        app.host_pool.set_tunnel_generation_for_test(&ghost, 1);

        app.requeue_stale_generation_remote_sessions();

        assert!(
            !app.reconnecting_sessions.contains(&test_key(&app, "uid-ok")),
            "a connected attach socket must NOT be torn down",
        );
        assert!(app.pending_remote_reattach.is_empty());
        drop(b); // keep the peer alive across the poll above
    }

    #[test]
    fn heartbeat_timeout_requeues_open_stream_once_but_legacy_and_fresh_stay() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let (mut app, ghost) = app_with_ghost_unix_host(&cm_dir);
        let mut peers = Vec::new();
        for (uid, age) in [("stalled", Some(46)), ("fresh", Some(0)), ("legacy", None)] {
            let (mut ts, _tx, _teof) = session_with_injected_exit(uid, ghost.clone(), false);
            let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
            ts.session.attach_hup_fd = Some(std::os::fd::OwnedFd::from(a));
            ts.session.attach_progress = age.map(|seconds| Arc::new(std::sync::Mutex::new(
                Instant::now() - Duration::from_secs(seconds))));
            let mut workspace = workspace_with(ts);
            workspace.id = format!("ws-{uid}");
            app.workspaces.push(workspace);
            { let key = test_key(&app, uid); app.attached_tunnel_generation.insert(key, 1) };
            peers.push(b);
        }
        app.host_pool.set_tunnel_generation_for_test(&ghost, 1);
        app.requeue_stale_generation_remote_sessions();
        app.requeue_stale_generation_remote_sessions();
        assert!(app.reconnecting_sessions.contains(&test_key(&app, "stalled")));
        assert!(!app.reconnecting_sessions.contains(&test_key(&app, "fresh")));
        assert!(!app.reconnecting_sessions.contains(&test_key(&app, "legacy")));
        assert_eq!(app.pending_remote_reattach.iter().filter(|p| p.entry.uid == "stalled").count(), 1);
        drop(peers);
    }

    // --- S3: stale-tunnel-generation watchdog (half-open freeze) -----------

    /// THE S3 fix: an attached remote session whose recorded tunnel generation
    /// is behind the host's current one — its tunnel was replaced (died) with
    /// NO clean EOF, so `transport_eof` never fired — is re-queued for
    /// reconnect. RED before S3: the session sits frozen (stale render, normal
    /// indicator, dead to input) forever.
    #[test]
    fn stale_tunnel_generation_requeues_remote_session() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let (mut app, ghost) = app_with_ghost_unix_host(&cm_dir);

        let (ts, _tx, _teof) = session_with_injected_exit("uid-r", ghost.clone(), false);
        app.workspaces.push(workspace_with(ts));
        // Attached under generation 1...
        { let key = test_key(&app, "uid-r"); app.attached_tunnel_generation.insert(key, 1) };
        // ...but the host's tunnel has since respawned (generation 2).
        app.host_pool.set_tunnel_generation_for_test(&ghost, 2);
        assert!(!app.reconnecting_sessions.contains(&test_key(&app, "uid-r")));

        app.requeue_stale_generation_remote_sessions();

        assert!(
            app.reconnecting_sessions.contains(&test_key(&app, "uid-r")),
            "a stale-generation remote session must be marked reconnecting",
        );
        assert_eq!(
            app.pending_remote_reattach.len(),
            1,
            "and re-queued into the deferred-reattach flow",
        );
        assert_eq!(app.pending_remote_reattach[0].entry.uid, "uid-r");
        assert!(
            !app.attached_tunnel_generation.contains_key(&test_key(&app, "uid-r")),
            "the stale record is cleared until the next successful attach \
             (else the watchdog would re-fire every tick)",
        );
    }

    /// A remote session recorded at the CURRENT generation is left alone.
    #[test]
    fn current_tunnel_generation_not_requeued() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let (mut app, ghost) = app_with_ghost_unix_host(&cm_dir);
        let (ts, _tx, _teof) = session_with_injected_exit("uid-r", ghost.clone(), false);
        app.workspaces.push(workspace_with(ts));
        { let key = test_key(&app, "uid-r"); app.attached_tunnel_generation.insert(key, 3) };
        app.host_pool.set_tunnel_generation_for_test(&ghost, 3);

        app.requeue_stale_generation_remote_sessions();

        assert!(
            !app.reconnecting_sessions.contains(&test_key(&app, "uid-r")),
            "a session on the current generation must NOT be requeued",
        );
        assert!(app.pending_remote_reattach.is_empty());
        assert_eq!(app.attached_tunnel_generation.get(&test_key(&app, "uid-r")), Some(&3));
    }

    /// An attached remote session with NO recorded generation is baselined at
    /// the current generation (safety net for attach paths that don't record
    /// explicitly), NOT requeued.
    #[test]
    fn unrecorded_remote_session_is_baselined_not_requeued() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let (mut app, ghost) = app_with_ghost_unix_host(&cm_dir);
        let (ts, _tx, _teof) = session_with_injected_exit("uid-r", ghost.clone(), false);
        app.workspaces.push(workspace_with(ts));
        app.host_pool.set_tunnel_generation_for_test(&ghost, 5);
        // No record for uid-r.

        app.requeue_stale_generation_remote_sessions();

        assert!(!app.reconnecting_sessions.contains(&test_key(&app, "uid-r")));
        assert!(app.pending_remote_reattach.is_empty());
        assert_eq!(
            app.attached_tunnel_generation.get(&test_key(&app, "uid-r")),
            Some(&5),
            "an unrecorded live remote session is baselined at the current gen",
        );
    }

    /// Local sessions are never touched by the GENERATION (S3) arm of the
    /// watchdog, even if a bogus generation is forced for the local host —
    /// there is no tunnel to go stale. (Since DESIGN_SEAMLESS_RESTART
    /// phase 5 locals DO get the S5 HUP probe — see
    /// `hung_up_attach_socket_requeues_local_session_too` — but this
    /// session has no `attach_hup_fd`, so nothing fires.)
    #[test]
    fn local_session_ignored_by_generation_watchdog() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let (mut app, _ghost) = app_with_ghost_unix_host(&cm_dir);
        let local = cm_daemon::host_id::HostId::local();
        let (ts, _tx, _teof) = session_with_injected_exit("uid-local", local.clone(), false);
        app.workspaces.push(workspace_with(ts));
        { let key = test_key(&app, "uid-local"); app.attached_tunnel_generation.insert(key, 1) };
        app.host_pool.set_tunnel_generation_for_test(&local, 9);

        app.requeue_stale_generation_remote_sessions();

        assert!(
            !app.reconnecting_sessions.contains(&test_key(&app, "uid-local")),
            "local sessions have no tunnel and must be ignored",
        );
        assert!(app.pending_remote_reattach.is_empty());
    }

    /// Bound check: a genuinely-gone session (daemon reachable, returns
    /// `NotFound`) settles to exited after the give-up threshold instead of
    /// spinning "⟳ reconnecting" forever. Drives a real in-proc daemon so the
    /// attach RPC returns a genuine `NotFound` → classified `SessionGone`.
    #[test]
    fn reconnect_settles_to_exited_after_session_gone() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let wt = home.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        // A live in-proc daemon with NO sessions → any attach returns NotFound.
        let mgr_sock = cm_dir.join("manager.sock");
        let state = std::sync::Arc::new(std::sync::Mutex::new(
            cm_daemon::state::DaemonState::new(),
        ));
        let (stop, dhandle) =
            crate::app::events::pending_workflow_events_tests::spawn_inproc_daemon(mgr_sock.clone(), state);

        let (mut app, ghost) = app_with_daemon_host(&cm_dir, &mgr_sock);
        let (ts, _tx, _teof) =
            session_with_injected_exit("uid-gone", ghost.clone(), false);
        let mut ws = workspace_with(ts);
        ws.worktree_path = Some(wt);
        app.workspaces.push(ws);
        { let key = test_key(&app, "uid-gone"); app.reconnecting_sessions.insert(key) };
        // One short of the bound, no throttle delay → this drain is the FINAL
        // (cap-hitting) attempt.
        let mut item = PendingRemoteReattach::new(
            "ws-remote".to_string(),
            app.workspaces[0].sessions[0].to_manifest_entry(),
        );
        item.attempts = REMOTE_REATTACH_MAX_ATTEMPTS - 1;
        app.pending_remote_reattach.push(item);
        app.sessions_restored = false;

        app.drain_deferred_remote_reattach();

        assert!(
            app.workspaces[0].sessions[0].session.exited,
            "after the give-up bound a session-gone (NotFound) slot settles to \
             exited",
        );
        assert!(
            app.reconnecting_sessions.is_empty(),
            "the reconnecting marker is cleared on give-up",
        );
        assert!(
            app.pending_remote_reattach.is_empty(),
            "the work item is dropped from the retry queue on give-up",
        );

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = dhandle.join();
        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// #24/#25 (live 2026-10-26): a session CM stopped for a rotation or a
    /// handoff is in a gap, not gone. The Exited diff keeps the row, queues
    /// the reattach, and NotFound during the gap never settles it exited or
    /// marks it revive-failed. The daemon's "failed" exit, or any other exit,
    /// ends the gap; A-R in a gap is a revive the daemon decides.
    #[test]
    fn a_rotation_stop_reattaches_and_never_settles_or_fails() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let wt = home.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }
        let mgr_sock = cm_dir.join("manager.sock");
        let state = std::sync::Arc::new(std::sync::Mutex::new(cm_daemon::state::DaemonState::new()));
        let (stop, dhandle) =
            crate::app::events::pending_workflow_events_tests::spawn_inproc_daemon(mgr_sock.clone(), state);
        let (mut app, host) = app_with_daemon_host(&cm_dir, &mgr_sock);
        let (ts, _tx, _teof) = session_with_injected_exit("uid-rot", host.clone(), false);
        let mut ws = workspace_with(ts);
        ws.worktree_path = Some(wt);
        app.workspaces.push(ws);
        app.workspaces[0].sessions[0].managed_by_uid = Some("lead".into());
        app.sessions_restored = false;

        app.apply_manifest_diff_from_host(
            host.clone(),
            cm_daemon::manifest::ManifestDiff::Exited {
                uid: "uid-rot".into(),
                last_exit: cm_daemon::manifest::LastExit {
                    killed_by: Some("transcript-rotation".into()),
                    code: Some(143),
                    memory_cap_kill: false,
                    kills_file_offset: None,
                    exited_at: 1.0,
                },
            },
        );
        assert_eq!(app.workspaces[0].sessions.len(), 1, "the worker's row stays");
        assert!(!app.workspaces[0].sessions[0].session.exited);
        assert!(app.reconnecting_sessions.contains(&test_key(&app, "uid-rot")));
        assert!(app.pending_remote_reattach.iter().any(|p| p.entry.uid == "uid-rot"));
        // The daemon has no such session yet (the gap): far past the give-up
        // bound, the slot is still reconnecting, not exited or failed.
        for _ in 0..(REMOTE_REATTACH_MAX_ATTEMPTS + 3) {
            for p in &mut app.pending_remote_reattach {
                p.last_attempt_at = None;
            }
            app.drain_deferred_remote_reattach();
        }
        assert!(!app.workspaces[0].sessions[0].session.exited, "a respawn gap never settles to exited");
        assert!(app.pending_remote_reattach.iter().any(|p| p.entry.uid == "uid-rot"), "still trying");
        assert!(!app.revive_failed.contains_key(&test_key(&app, "uid-rot")));
        // The daemon says the rotation failed and left it down: the gap
        // ends, the row stays (Owner is told to A-R it) and shows exited.
        let exited = |killed_by: &str| cm_daemon::manifest::ManifestDiff::Exited {
            uid: "uid-rot".into(),
            last_exit: cm_daemon::manifest::LastExit {
                killed_by: Some(killed_by.into()),
                code: None,
                memory_cap_kill: false,
                kills_file_offset: None,
                exited_at: 2.0,
            },
        };
        app.apply_manifest_diff_from_host(host.clone(), exited("transcript-rotation failed"));
        assert_eq!(app.workspaces[0].sessions.len(), 1, "a failed rotation keeps the worker's row");
        assert!(app.workspaces[0].sessions[0].session.exited);
        assert!(!app.respawn_pending(&host, "uid-rot"));
        assert!(!app.pending_remote_reattach.iter().any(|p| p.entry.uid == "uid-rot"));
        assert!(!app.reconnecting_sessions.contains(&test_key(&app, "uid-rot")));
        // Any other exit ends a gap too.
        app.apply_manifest_diff_from_host(host.clone(), exited("transcript-rotation"));
        assert!(app.respawn_pending(&host, "uid-rot"));
        app.respawning.insert(session_key(&host, "uid-x"), std::time::Instant::now());
        app.apply_manifest_diff_from_host(
            host.clone(),
            cm_daemon::manifest::ManifestDiff::Exited {
                uid: "uid-x".into(),
                last_exit: cm_daemon::manifest::LastExit {
                    killed_by: Some("operator".into()),
                    code: None,
                    memory_cap_kill: false,
                    kills_file_offset: None,
                    exited_at: 3.0,
                },
            },
        );
        assert!(!app.respawn_pending(&host, "uid-x"));
        // A-R in a gap goes to the daemon as a revive (never a kill: the row
        // only looks live), which decides; the gap record is dropped.
        app.cursor = Cursor::Session(0, 0);
        app.revive_active_session();
        assert!(!app.revive_failed.contains_key(&test_key(&app, "uid-rot")));
        assert_eq!(app.restarts.len(), 1, "a revive was started");
        assert!(!app.restarts[0].was_live, "no kill in a respawn gap");
        assert!(!app.respawn_pending(&host, "uid-rot"));
        use super::super::restart::{classify_revive_refusal, ReviveRefusal};
        let running = "session 'uid-rot' is still running — revive applies only to an exited session";
        assert_eq!(classify_revive_refusal(running, false), ReviveRefusal::Running);
        assert_eq!(
            classify_revive_refusal(running, true),
            ReviveRefusal::Failed,
            "after A-R's own kill, still running means the kill did not land"
        );
        assert_eq!(
            classify_revive_refusal(
                "session 'uid-rot' is being restarted by CM (transcript rotation or handoff) and comes straight back",
                false
            ),
            ReviveRefusal::ComingBack
        );
        assert_eq!(classify_revive_refusal("worktree /w/x missing", false), ReviveRefusal::Failed);
        // #114: A-R / Alt+T during a rotation show where it is, not an error.
        let busy = format!(
            "{}: delivering the fork's first message (started 1m10s ago, at most 2m40s left); CM restarts \
             the session itself and it comes straight back",
            super::super::restart::ROTATION_BUSY
        );
        assert_eq!(
            super::super::restart::rotation_progress(&busy),
            "delivering the fork's first message (started 1m10s ago, at most 2m40s left); it reattaches on its own"
        );

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = dhandle.join();
        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// The "stranding" fix + give-up bound: a FRESH restore-deferred reattach
    /// (no live slot, NOT reconnecting — the bug-001..006 ghost-row shape)
    /// against a REACHABLE daemon that reports `NotFound` (session gone) keeps
    /// retrying with a bound, then gives up — leaving the raw entry preserved
    /// in `skipped_manifest_entries` — after `REMOTE_REATTACH_MAX_ATTEMPTS`.
    /// (A transport-down failure would retry forever; here the daemon is up and
    /// the session is genuinely gone, so the cap applies.)
    #[test]
    fn fresh_deferred_reattach_session_gone_retries_then_gives_up_bounded() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let wt = home.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        // A live in-proc daemon with NO sessions → any attach returns NotFound.
        let mgr_sock = cm_dir.join("manager.sock");
        let state = std::sync::Arc::new(std::sync::Mutex::new(
            cm_daemon::state::DaemonState::new(),
        ));
        let (stop, dhandle) =
            crate::app::events::pending_workflow_events_tests::spawn_inproc_daemon(mgr_sock.clone(), state);

        let (mut app, ghost) = app_with_daemon_host(&cm_dir, &mgr_sock);
        // An EMPTY workspace (no slot for the uid) → the drain takes the FRESH
        // attach path, not the reconnecting-slot (Case A) path.
        let (seed, _tx, _teof) =
            session_with_injected_exit("seed", ghost.clone(), false);
        let mut ws = workspace_with(seed);
        ws.id = "ws-remote".into();
        ws.worktree_path = Some(wt);
        ws.sessions.clear();
        app.workspaces.push(ws);

        let (ghost_ts, _t2, _e2) =
            session_with_injected_exit("uid-gone", ghost.clone(), false);
        let entry = ghost_ts.to_manifest_entry();
        app.skipped_manifest_entries
            .insert("ws-remote".into(), vec![entry.clone()]);
        app.pending_remote_reattach
            .push(PendingRemoteReattach::new("ws-remote".into(), entry));
        app.sessions_restored = false;
        assert!(!app.reconnecting_sessions.contains(&test_key(&app, "uid-gone")));

        // First drain: NotFound (session gone) but it's the FIRST failure →
        // re-queued, NOT stranded, attempt counted.
        app.drain_deferred_remote_reattach();
        assert_eq!(
            app.pending_remote_reattach.len(),
            1,
            "a fresh attach failure must stay queued (the stranding fix), not drop",
        );
        assert_eq!(
            app.pending_remote_reattach[0].attempts, 1,
            "a session-gone (NotFound) attempt is counted toward the give-up bound",
        );
        assert!(
            app.skipped_manifest_entries.contains_key("ws-remote"),
            "the raw entry stays preserved on disk while retrying",
        );

        // Jump to one short of the bound + clear the throttle so this drain
        // makes the FINAL attempt → give up: dropped from pending and retired
        // to a closed session (A-O restores it), so the next TUI start does
        // not retry it all over again.
        app.pending_remote_reattach[0].attempts = REMOTE_REATTACH_MAX_ATTEMPTS - 1;
        app.pending_remote_reattach[0].last_attempt_at = None;
        app.drain_deferred_remote_reattach();
        assert!(
            app.pending_remote_reattach.is_empty(),
            "after the sustained-failure bound the fresh entry stops retrying",
        );
        assert!(
            !app.skipped_manifest_entries.contains_key("ws-remote"),
            "a given-up entry leaves skipped, so restarts stop retrying it",
        );
        let ws = app.workspaces.iter().find(|w| w.id == "ws-remote").unwrap();
        assert_eq!(ws.tombstones.len(), 1, "retired to a closed session (no data loss)");
        assert_eq!(ws.tombstones[0].uid, "uid-gone");
        assert_eq!(
            ws.tombstones[0].entry.as_ref().map(|e| e.uid.as_str()),
            Some("uid-gone"),
            "the full entry rides on the tombstone, so A-O can revive it",
        );

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = dhandle.join();
        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// The empty-`agent:`-header leak: a restore-deferred AGENT-SPAWNED
    /// entry whose reachable daemon says `NotFound` is, at the give-up cap,
    /// tombstoned + dropped from `skipped_manifest_entries` (instead of
    /// "preserved in skipped" forever), so `reap_spent_workspaces` closes
    /// its `agent: <label>` marker. A user-owned entry in the same spot
    /// keeps the preserve behavior.
    #[test]
    fn fresh_deferred_reattach_gone_agent_entry_is_settled_and_workspace_reaped() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let wt = home.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        // A live in-proc daemon with NO sessions → any attach returns NotFound.
        let mgr_sock = cm_dir.join("manager.sock");
        let state = std::sync::Arc::new(std::sync::Mutex::new(
            cm_daemon::state::DaemonState::new(),
        ));
        let (stop, dhandle) =
            crate::app::events::pending_workflow_events_tests::spawn_inproc_daemon(mgr_sock.clone(), state);

        let (mut app, ghost) = app_with_daemon_host(&cm_dir, &mgr_sock);
        // Two adoption-minted markers, no live slots: one holds an
        // agent-spawned entry, the other a user-owned one. A third
        // workspace parks the cursor so neither is focus-exempt from reaping.
        let mk_ws = |id: &str, name: &str| {
            let (seed, _tx, _teof) =
                session_with_injected_exit("seed", ghost.clone(), false);
            let mut ws = workspace_with(seed);
            ws.id = id.into();
            ws.name = name.into();
            ws.worktree_path = Some(wt.clone());
            ws.sessions.clear();
            ws
        };
        app.workspaces.push(mk_ws("ws-agent", "agent: detective-18818228"));
        app.workspaces.push(mk_ws("ws-user", "agent: user-owned"));
        let (parked, _p_tx, _p_t) =
            session_with_injected_exit("parked", ghost.clone(), false);
        app.workspaces.push(workspace_with(parked));
        app.cursor = Cursor::Workspace(2);

        let (agent_ts, _t1, _e1) =
            session_with_injected_exit("uid-agent", ghost.clone(), false);
        let mut agent_entry = agent_ts.to_manifest_entry();
        agent_entry.managed_by_uid = Some("orch-OLD".into());
        agent_entry.label = "detective-18818228".into();
        let (user_ts, _t2, _e2) =
            session_with_injected_exit("uid-user", ghost.clone(), false);
        let user_entry = user_ts.to_manifest_entry();
        assert!(user_entry.managed_by_uid.is_none());
        app.skipped_manifest_entries
            .insert("ws-agent".into(), vec![agent_entry.clone()]);
        app.skipped_manifest_entries
            .insert("ws-user".into(), vec![user_entry.clone()]);
        for (ws, e) in [("ws-agent", agent_entry), ("ws-user", user_entry)] {
            let mut item = PendingRemoteReattach::new(ws.into(), e);
            item.attempts = REMOTE_REATTACH_MAX_ATTEMPTS - 1;
            app.pending_remote_reattach.push(item);
        }
        app.sessions_restored = false;

        // One attach per drain tick → two drains hit both caps.
        app.drain_deferred_remote_reattach();
        app.drain_deferred_remote_reattach();
        assert!(app.pending_remote_reattach.is_empty(), "both gave up");

        assert!(
            !app.skipped_manifest_entries.contains_key("ws-agent"),
            "the gone agent entry must be DROPPED from skipped (it was pinning \
             the marker open)",
        );
        assert_eq!(
            app.workspaces[0].tombstones.len(),
            1,
            "…and recorded as a tombstone (read-after-exit still served)",
        );
        assert_eq!(app.workspaces[0].tombstones[0].uid, "uid-agent");
        assert!(
            !app.skipped_manifest_entries.contains_key("ws-user"),
            "a gone user-owned entry leaves skipped too",
        );
        assert_eq!(
            app.workspaces[1].tombstones.len(),
            1,
            "…retired to a closed session in its own workspace (A-O restores it)",
        );
        assert!(
            app.workspaces[0].is_closed,
            "the empty `agent:` marker is closed AT SETTLE TIME (kill-time \
             close), not left for the sweep",
        );

        app.reap_spent_workspaces();
        assert!(app.workspaces[0].is_closed);
        assert!(
            app.workspaces[1].is_closed,
            "with its entry retired the user-owned marker holds only a closed \
             session, so the sweep closes it like any spent workspace (A-O \
             reopens it and restores the session)",
        );

        // September 12 stragglers: scheduler roots and manually resumed
        // workers have no managed_by. A saved exit of a Done task may be
        // settled, but neither an unfinished nor an unknown user row may.
        app.sidebar_task_parents.insert("done-task".into(), None);
        app.sidebar_done_task_ids.insert("done-task".into());
        for (id, continuous, done, workflow, should_settle) in [
            ("old-orchestrator", true, false, false, true),
            ("completed-worker", false, true, false, true),
            ("unfinished-worker", false, false, false, false),
            ("workflow-worker", false, true, true, false),
        ] {
            let name = if continuous { format!("agent: {id}") } else { id.into() };
            app.workspaces.push(mk_ws(id, &name));
            let wi = app.workspaces.len() - 1;
            let (seed, _, _) = session_with_injected_exit(id, ghost.clone(), false);
            let mut entry = seed.to_manifest_entry();
            entry.task_id = Some(if done { "done-task" } else { "unfinished-task" }.into());
            entry.continuous_task_id = continuous.then(|| "momentum-detective".into());
            entry.workflow_run_id = workflow.then(|| "active-workflow".into());
            entry.transcript_id = Some("preserved-conversation".into());
            entry.last_exit = Some(serde_json::from_value(serde_json::json!({
                "code": 0, "memory_cap_kill": false, "exited_at": 1789099687.5
            })).unwrap());
            app.skipped_manifest_entries.insert(id.into(), vec![entry.clone()]);
            let mut pending = PendingRemoteReattach::new(id.into(), entry);
            pending.attempts = REMOTE_REATTACH_MAX_ATTEMPTS - 1;
            app.pending_remote_reattach.push(pending);
            app.drain_deferred_remote_reattach();
            assert!(app.pending_remote_reattach.is_empty());
            assert_eq!(app.workspaces[wi].is_closed, should_settle, "{id}");
            // Unsettled user rows are retired to a closed session instead
            // (their workspace stays open); workflow rows stay in skipped.
            assert_eq!(app.skipped_manifest_entries.contains_key(id), workflow, "{id}");
            assert_eq!(app.workspaces[wi].tombstones.len(), usize::from(!workflow), "{id}");
            if !workflow {
                let tomb = &app.workspaces[wi].tombstones[0];
                assert_eq!(tomb.last_transcript_id.as_deref(), Some("preserved-conversation"));
                assert_eq!(tomb.exited_at, 1789099687.5);
                assert_eq!(tomb.entry.as_ref().unwrap().uid, id);
            }
        }

        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = dhandle.join();
        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// The MCP/control `kill_session` removal path must clear reconnect
    /// bookkeeping too — same resurrection guard as the operator close paths
    /// (round 2). RED without the `forget_reconnect_state` call in
    /// `control::methods::kill_session`: the queued reattach survives and the
    /// session would be resurrected when the tunnel returns.
    #[test]
    fn kill_session_control_path_clears_reconnect_state() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        let (mut app, ghost) = app_with_ghost_unix_host(&cm_dir);
        // The owning daemon decides session scope before the TUI removes the
        // reconnecting row. Exercise that RPC without requiring a live daemon.
        let listener = std::os::unix::net::UnixListener::bind(cm_dir.join("ghost-nonexistent.sock")).unwrap();
        let scope_server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let req = cm_daemon::control::wire::read_request(&mut stream).unwrap().unwrap();
            assert_eq!(req.method, "session.scope_check");
            assert_eq!(req.params["session_uid"], "uid-remote");
            cm_daemon::control::wire::write_response(&mut stream,
                &cm_daemon::control::protocol::Response::ok(req.id, serde_json::json!({"allowed": true}))).unwrap();
        });
        // A live caller plus the reconnecting target.
        let (caller, _c_tx, _c_t) =
            session_with_injected_exit("caller", ghost.clone(), false);
        let (target, _tx, _teof) =
            session_with_injected_exit("uid-remote", ghost.clone(), false);
        let mut ws = workspace_with(caller);
        ws.sessions.push(target);
        app.workspaces.push(ws);
        { let key = test_key(&app, "uid-remote"); app.reconnecting_sessions.insert(key) };
        app.pending_remote_reattach.push(PendingRemoteReattach::new(
            "ws-remote".to_string(),
            app.workspaces[0].sessions[1].to_manifest_entry(),
        ));
        app.sessions_restored = false;

        // Kill the reconnecting session via the control/MCP handler.
        let res = crate::control::methods::kill_session(
            &mut app,
            "caller",
            &serde_json::json!({ "session_uid": "uid-remote" }),
        );
        assert!(res.is_ok(), "kill_session should succeed: {:?}", res.err());
        scope_server.join().unwrap();

        assert!(
            app.reconnecting_sessions.is_empty(),
            "kill_session must clear the reconnecting marker",
        );
        assert!(
            app.pending_remote_reattach.is_empty(),
            "kill_session must cancel the queued reattach so the killed \
             session can't be resurrected on reconnect",
        );

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }

    /// DESIGN_SEAMLESS_RESTART phase 5, end-to-end against REAL in-proc
    /// daemons: an attached LOCAL session whose transport dies (a genuine
    /// socket shutdown — bare EOF through the whole `StreamReader` stack,
    /// no `End` frame) flips to ⟳, and the deferred-reattach drain rebinds
    /// the slot IN PLACE against a SECOND daemon generation on the same
    /// socket path whose fanout ring restarted at byte offset ZERO.
    ///
    /// Pins three things at once:
    ///
    ///  1. **The historic half-open bug** ("frozen remote session", the
    ///     read-rebound-input-dead rebind): after the rebind, input written
    ///     through the slot MUST reach the NEW daemon's PTY (write half),
    ///     AND the new stream's output MUST render into the slot's terminal
    ///     (read half). The rebind swaps the whole `Session` (term +
    ///     EventLoop sender + reader) in one assignment, so both halves
    ///     move atomically from the app's perspective — this test fails if
    ///     either half stays wired to the dead transport.
    ///  2. **Offset regression**: the attach stream carries NO client byte
    ///     offset (`attach.open` sends only ticket + cols/rows; the daemon
    ///     replays its current ring via `fanout.subscribe()`), so a
    ///     reattach after a ring reset is a new stream by construction.
    ///     The client consumed a HIGH offset from generation 1; generation
    ///     2's ring restarts near zero (asserted); the reattach must
    ///     neither error nor request from the stale offset — fresh I/O
    ///     flows, the pre-restart scrollback gap is simply accepted.
    ///  3. The ⟳ marker (reconnecting_sessions) is up for the whole gap —
    ///     the row is never healthy-looking-but-dead.
    #[test]
    fn local_reexec_reattach_rebinds_both_halves_over_ring_reset() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        let cm_dir = home.join(".cm");
        std::fs::create_dir_all(&cm_dir).unwrap();
        let wt = home.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", &home);
        }

        // The app's LOCAL host socket (see `app_with_ghost_unix_host`).
        let sock = cm_dir.join("daemon.sock");
        // The daemon validates uids against the TUI format ts-<hex>-<hex>.
        let uid = format!("ts-{:x}-e2e", std::process::id());

        let seed_state = |attach_addr: &std::path::Path, worktree: &std::path::Path| {
            let mut s = cm_daemon::state::DaemonState::new();
            s.attach_addr = attach_addr.to_string_lossy().into_owned();
            s.workspaces.insert(
                "ws-l".into(),
                cm_daemon::manifest::ManifestWorkspace {
                    org: None,
                    color: None,
                    pinned: false,
                    id: "ws-l".into(),
                    name: "l".into(),
                    is_closed: false,
                    is_cloud: false,
                    worktree_path: Some(worktree.to_path_buf()),
                    main_repo_path: None,
                    repo_url: None,
                    worker_vm: None,
                    worker_zone: None,
                    host_id: cm_daemon::host_id::HostId::local(),
                    sessions: Vec::new(),
                    tombstones: Vec::new(),
                },
            );
            std::sync::Arc::new(std::sync::Mutex::new(s))
        };
        fn cat_config<'a>(
            argv: &'a [String],
            sock: &'a std::path::Path,
            uid: &'a str,
            wt: &'a std::path::Path,
        ) -> crate::client_session::ClientSessionConfig<'a> {
            crate::client_session::ClientSessionConfig {
                managed_by_uid: None,
                model: None,
                model_source: None,
                starting_model: None,
                capacity_downgrade_owner_locked: false,
                effort: None,
                effort_source: None,
                daemon_socket: sock,
                operator_token_id: crate::daemon_launch::operator_token(),
                uid,
                auto_place_owner: false,
                workspace_id: "ws-l",
                label: "reexec-e2e",
                session_type: "bash",
                argv,
                working_dir: wt,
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
            }
        }
        let argv = vec!["/bin/cat".to_string()];

        // --- generation 1: spawn + attach + prove the stream is live ----
        let state1 = seed_state(&sock, &wt);
        let (stop1, h1) =
            crate::app::events::pending_workflow_events_tests::spawn_inproc_daemon(
                sock.clone(),
                state1.clone(),
            );
        let session =
            crate::session::Session::new_attached(cat_config(&argv, &sock, &uid, &wt))
                .expect("gen-1 spawn + attach");

        let (mut app, _ghost) = app_with_ghost_unix_host(&cm_dir);
        let mut ws = workspace_with(wrap_terminal_session(
            &uid,
            cm_daemon::host_id::HostId::local(),
            session,
        ));
        ws.worktree_path = Some(wt.clone());
        app.workspaces.push(ws);
        app.sessions_restored = false;

        // Push 2 KiB through the gen-1 stream so (a) the stream is proven
        // live and (b) the client-consumed byte offset lands well past
        // where generation 2's reset ring will start.
        app.workspaces[0].sessions[0]
            .session
            .write(&vec![b'A'; 2048])
            .expect("gen-1 write");
        let deadline = Instant::now() + Duration::from_secs(30);
        let old_offset = loop {
            let cur = state1
                .lock()
                .unwrap()
                .sessions
                .get(&uid)
                .expect("gen-1 session in registry")
                .fanout
                .snapshot_since(None)
                .cursor;
            if cur >= 2048 {
                break cur;
            }
            assert!(
                Instant::now() < deadline,
                "gen-1 echo never arrived (fanout cursor {})",
                cur,
            );
            std::thread::sleep(Duration::from_millis(20));
        };

        // --- the re-exec moment: a REAL bare-EOF sever -------------------
        // SHUT_RDWR on the dup'd attach fd (shared file description) makes
        // the EventLoop's reads return 0 with no End frame — the exact wire
        // signature of a daemon re-exec dropping every attach connection.
        {
            use std::os::fd::AsRawFd;
            let fd = app.workspaces[0].sessions[0]
                .session
                .attach_hup_fd
                .as_ref()
                .expect("daemon-attached session keeps a hup fd")
                .as_raw_fd();
            unsafe { libc::shutdown(fd, libc::SHUT_RDWR) };
        }
        // Detection mirrors the production main-loop tick: both the S5 HUP
        // watchdog AND the PTY-event drain run each pass. Which one fires
        // depends on how alacritty's EventLoop observes the dead socket —
        // reading the EOF latches `transport_eof` and emits an Exit event
        // (the drain path); spinning on the bare `POLLHUP` without a read
        // (the half-open shape, what this harness reliably produces) is
        // caught by the watchdog probe on the dup'd fd. Both route into the
        // same `requeue_remote_reconnect`.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !app.reconnecting_sessions.contains(&test_key(&app, &uid)) {
            if Instant::now() >= deadline {
                let s = &app.workspaces[0].sessions[0].session;
                panic!(
                    "the real transport EOF never routed the local session into \
                     the reconnect flow (debug: exited={} teof_latched={:?} hup={})",
                    s.exited,
                    s.daemon_transport_eof
                        .as_ref()
                        .map(|f| f.load(Ordering::SeqCst)),
                    s.attach_socket_hung_up(),
                );
            }
            app.requeue_stale_generation_remote_sessions();
            app.drain_terminal_events();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !app.workspaces[0].sessions[0].session.exited,
            "⟳ (reconnecting), never exited, across the restart gap",
        );

        // --- generation 2: same socket path, same uid, FRESH ring --------
        stop1.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&sock);
        let _ = h1.join();
        std::fs::remove_file(&sock).expect("unlink gen-1 socket");
        let state2 = seed_state(&sock, &wt);
        let (stop2, h2) =
            crate::app::events::pending_workflow_events_tests::spawn_inproc_daemon(
                sock.clone(),
                state2.clone(),
            );
        // From the client's perspective a re-exec'd daemon that adopted its
        // children IS "same socket path, same uid, fanout restarted at 0".
        let argv2 = vec!["/bin/cat".to_string()];
        let started = crate::client_session::rpc_start_session_full(&cat_config(
            &argv2, &sock, &uid, &wt,
        ))
        .expect("gen-2 spawn at the same uid");
        assert_eq!(started.session_uid, uid);
        let reset_cursor = state2
            .lock()
            .unwrap()
            .sessions
            .get(&uid)
            .expect("gen-2 session in registry")
            .fanout
            .snapshot_since(None)
            .cursor;
        assert!(
            reset_cursor < old_offset,
            "precondition: the ring must have RESTARTED below the client's \
             consumed offset (gen-2 cursor {} vs consumed {})",
            reset_cursor,
            old_offset,
        );

        // --- rebind in place ---------------------------------------------
        let deadline = Instant::now() + Duration::from_secs(15);
        while app.reconnecting_sessions.contains(&test_key(&app, &uid)) {
            assert!(
                Instant::now() < deadline,
                "the deferred reattach never rebound the local slot",
            );
            app.drain_deferred_remote_reattach();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(app.pending_remote_reattach.is_empty());
        {
            let slot = &app.workspaces[0].sessions[0];
            assert_eq!(slot.uid, uid, "same slot, same uid — rebind, not re-add");
            assert!(!slot.session.exited);
            assert_eq!(slot.status, SessionStatus::Running);
            assert_eq!(
                slot.session.daemon_session_uid.as_deref(),
                Some(uid.as_str()),
                "the slot is bound to the gen-2 daemon session",
            );
        }
        assert_eq!(
            app.workspaces[0].sessions.len(),
            1,
            "rebind must not duplicate the slot",
        );

        // --- historic-bug pin, WRITE half ---------------------------------
        // Input written through the slot after the rebind must reach the
        // GEN-2 daemon's PTY. If the input path were still wired to the
        // dead gen-1 transport (the half-open rebind bug), zero bytes
        // arrive and this fails.
        let rx2 = state2
            .lock()
            .unwrap()
            .sessions
            .get(&uid)
            .expect("gen-2 session")
            .fanout
            .subscribe();
        app.workspaces[0].sessions[0]
            .session
            .write(&vec![b'Z'; 128])
            .expect("post-rebind write");
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut z_count = 0usize;
        while z_count < 128 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "HISTORIC-BUG PIN: input written after the rebind never \
                 reached the gen-2 daemon PTY ({}/128 'Z' bytes observed) — \
                 the write half is still wired to the dead transport",
                z_count,
            );
            if let Ok(chunk) =
                rx2.recv_timeout(remaining.min(Duration::from_millis(100)))
            {
                z_count += chunk.iter().filter(|&&b| b == b'Z').count();
            }
        }

        // --- historic-bug pin, READ half ----------------------------------
        // The gen-2 stream's echo must render into the REBOUND slot's
        // terminal grid (the new Term + EventLoop replaced the dead pair in
        // the same assignment).
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let text: String = {
                let term = app.workspaces[0].sessions[0].session.term.lock();
                term.renderable_content()
                    .display_iter
                    .map(|indexed| indexed.cell.c)
                    .collect()
            };
            if text.contains("ZZZZ") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "READ-HALF PIN: the gen-2 stream's echo never rendered into \
                 the rebound slot's terminal",
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        // --- cleanup -------------------------------------------------------
        let _ = crate::client_session::rpc_kill_session(
            &sock,
            crate::daemon_launch::operator_token(),
            &uid,
        );
        stop2.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::os::unix::net::UnixStream::connect(&sock);
        let _ = h2.join();
        // Dropping gen-1's orphaned DaemonSession kills its cat child
        // (normal Drop semantics — the master fd closes → SIGHUP).
        state1.lock().unwrap().sessions.clear();

        match orig_home {
            Some(h) => unsafe { std::env::set_var("HOME", h) },
            None => unsafe { std::env::remove_var("HOME") },
        }
    }
}

/// 12a reviewer round: `App::new` falls back to
/// `HostsConfig::synthesized_local_default()` when the on-disk
/// `~/.cm/hosts.toml` is malformed. Pre-fix the fallback re-loaded
/// from `/dev/null/hosts.toml-nonexistent` and `.expect`ed
/// success; on Unix that sentinel path returns `NotADirectory`
/// rather than `NotFound`, so the `.expect` panicked and locked
/// the operator out of the TUI for any malformed config — the
/// exact failure mode the fallback was supposed to prevent.
#[cfg(test)]
mod hosts_malformed_fallback_tests {
    use super::*;

    /// Drive `App::new` with garbage at `~/.cm/hosts.toml`.
    /// Pre-fix this panics inside the fallback's `.expect`.
    /// Post-fix the synthesized-default constructor is
    /// infallible-by-construction and `app.hosts` ends up
    /// with the single local entry.
    #[test]
    fn malformed_hosts_toml_falls_back_without_panic() {
        let _guard = crate::test_support::home_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        let cm_dir = tmp.path().join(".cm");
        std::fs::create_dir_all(&cm_dir).expect("mkdir .cm");
        std::fs::write(
            cm_dir.join("hosts.toml"),
            b"this is not valid toml = = =",
        )
        .expect("write malformed hosts.toml");

        let orig_home = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", tmp.path());
        }
        // The point of the test: `App::new` must NOT panic on a
        // malformed hosts.toml. Pre-reviewer-round-fix the
        // sentinel-path fallback's `.expect("synthesized-default
        // load is infallible")` panicked here because
        // `HostsConfig::load("/dev/null/hosts.toml-nonexistent")`
        // returned `Err(Error::Io(NotADirectory))` on Unix —
        // `/dev/null` is a device file, not a directory.
        let app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        // Capture the expected socket path WHILE $HOME is still
        // the tempdir — `cm_daemon::default_socket_path()` reads
        // $HOME at call time, so restoring HOME first would
        // resolve a different path than the one baked into
        // `app.hosts` during App::new.
        let expected_socket = cm_daemon::default_socket_path();

        if let Some(h) = orig_home {
            unsafe {
                std::env::set_var("HOME", h);
            }
        } else {
            unsafe {
                std::env::remove_var("HOME");
            }
        }
        // Leak the tempdir so daemon-watch threads spawned with the
        // test HOME don't error on later ~/.cm accesses.
        std::mem::forget(tmp);

        // The fallback produced the synthesized local default:
        // one entry, id="local", marked default=true, Unix
        // transport pointing at the canonical daemon socket.
        assert_eq!(
            app.hosts.hosts.len(),
            1,
            "fallback should synthesize a single local entry",
        );
        let entry = &app.hosts.hosts[0];
        assert_eq!(entry.id, crate::hosts::HostId::local());
        assert!(
            entry.default,
            "synthesized entry must be the default",
        );
        match &entry.transport {
            crate::hosts::HostTransport::Unix { socket } => {
                assert_eq!(
                    socket,
                    &expected_socket,
                    "synthesized socket must match \
                     cm_daemon::default_socket_path() resolved \
                     under the test HOME",
                );
            }
            other => panic!(
                "expected Unix transport, got {:?}",
                other,
            ),
        }
    }
}

#[cfg(test)]
mod slow_link_tests;
