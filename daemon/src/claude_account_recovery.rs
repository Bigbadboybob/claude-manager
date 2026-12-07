//! Evidence for one-shot recovery after a Claude subscription limit.
//!
//! Only main-conversation synthetic failures can authorize a retry. A bounded
//! tail that cannot be read or classified is unknown, never an empty history.
use serde_json::{json, Value};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

const MAX_TAIL: u64 = 2 * 1024 * 1024;

/// Reload and effect admission share this lock: disabling the feature waits
/// for an already admitted write, and prevents all later admissions.
pub(crate) fn config_gate() -> &'static RwLock<()> {
    static GATE: OnceLock<RwLock<()>> = OnceLock::new();
    GATE.get_or_init(|| RwLock::new(()))
}

/// Serialize every recovery-journal load/modify/save transaction.  The
/// per-UID lifecycle gate protects session admission, but it cannot prevent a
/// background pass from rewriting the whole journal over a selected RPC.
pub(crate) fn journal_gate() -> &'static Mutex<()> {
    static GATE: OnceLock<Mutex<()>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(()))
}

pub(crate) fn failed_boundary(agent: &crate::agent_state::AgentState) -> bool {
    use crate::agent_state::{Source, State, TurnStatus};
    agent.source == Source::Presence && agent.state == State::Errored
        && agent.last_turn.status == Some(TurnStatus::Failed)
        && agent.detail.error_kind.as_deref() == Some("rate_limit")
        && agent.detail.input_pending != Some(true)
        && agent.background.complete
}

/// Compare stable identities, not sampled CPU or observation timestamps.
/// A newly started/ended background job invalidates the captured boundary.
pub(crate) fn same_background(a: &crate::agent_state::Background, b: &crate::agent_state::Background) -> bool {
    fn signature(b: &crate::agent_state::Background) -> Vec<String> {
        let mut rows = Vec::new();
        rows.extend(b.jobs.iter().map(|j| format!("job:{:?}:{}:{}", j.kind, j.id, j.wakes_agent)));
        rows.extend(b.crons.iter().map(|c| format!("cron:{}:{}:{}", c.id, c.schedule, c.recurring)));
        rows.extend(b.ended.iter().map(|e| format!("ended:{}:{}", e.id, e.ended_at)));
        rows.sort(); rows
    }
    a.complete && b.complete && signature(a) == signature(b)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LimitRecord {
    pub id: String,
    pub session_id: String,
    pub at: i64,
    pub reset_at: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct AttemptFence {
    pid: libc::pid_t,
    generation: u64,
    incarnation: Option<u64>,
    admitted_at: f64,
    deadline_at: f64,
    turn_seq_before: u64,
    engine_started_before: Option<f64>,
}

/// Classify a selected recovery only against its durable admission fence.
fn resume_outcome(fence: &AttemptFence, before: &crate::agent_state::AgentState,
    after: &crate::agent_state::AgentState, event_observed: bool, now: f64) -> &'static str {
    if matches!(after.state, crate::agent_state::State::Unknown | crate::agent_state::State::Exited) {
        return "uncertain";
    }
    let started = event_observed && after.engine_turn_started_at.is_some_and(|at| {
        at >= fence.admitted_at && fence.engine_started_before.is_none_or(|old| at > old)
    }) && after.turn_seq > fence.turn_seq_before;
    if started { return "started"; }
    if now >= fence.deadline_at { return "not_observed"; }
    let _ = before;
    "submitted"
}

fn native_event_observed(event: &Value, uid: &str, id: &str) -> bool {
    event["version"] == 2
        && event["source"] == "claude-limit-recovery"
        && event["recipient"] == uid
        && event["id"] == id
        && event["status"] == "observed"
}

fn attempt_identity_matches(fence: &AttemptFence, pid: libc::pid_t, generation: u64,
    incarnation: Option<u64>) -> bool {
    pid == fence.pid && generation == fence.generation && incarnation == fence.incarnation
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Episode {
    uid: String,
    record_id: String,
    native_id: String,
    baseline_account: Option<String>,
    reset_at: Option<i64>,
    /// Claimed before any terminal write. A crash leaves an uncertain outcome;
    /// it is never retried automatically.
    attempted: bool,
    #[serde(default)]
    manager: Option<String>,
    #[serde(default)]
    label: String,
    #[serde(default)]
    outcome: Option<String>,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    unmanaged_logged: bool,
    #[serde(default)]
    native_event: Option<String>,
    #[serde(default)]
    queued_at: Option<f64>,
    #[serde(skip)]
    unclaimed_v2: bool,
    #[serde(default)]
    deferred: bool,
    #[serde(default)]
    deferred_account: Option<String>,
    #[serde(default)]
    deferred_reset_due: bool,
    #[serde(default)]
    fence: Option<AttemptFence>,
}

#[derive(Default, Serialize, Deserialize)]
struct Journal {
    version: u32,
    episodes: BTreeMap<String, Episode>,
    #[serde(default)]
    digests: BTreeMap<String, DigestNotice>,
    #[serde(default)]
    last_account: Option<String>,
    #[serde(default)]
    pending_unchecked: BTreeMap<String, Vec<String>>,
    #[serde(skip)]
    unstaged: bool,
    #[serde(skip)]
    unsent: bool,
    #[serde(skip)]
    native_pending: bool,
    #[serde(skip)]
    next_digest_at: Option<f64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct DigestNotice {
    manager: String,
    text: String,
    marker: String,
    sent: bool,
}

fn flush_digests(journal: &mut Journal, journal_path: &Path, root: &Path) -> io::Result<()> {
    if !journal.unsent { return Ok(()); }
    let pending: Vec<_> = journal.digests.iter().filter(|(_, n)| !n.sent)
        .map(|(id, n)| (id.clone(), n.clone())).collect();
    for (id, notice) in pending {
        if let Err(e) = crate::notifications::publish(root, &notice.manager, &id, "cm-recovery", &notice.text, &notice.marker) {
            eprintln!("cm-daemon: Claude recovery notice to {} deferred: {e}", notice.manager);
            continue;
        }
        journal.digests.get_mut(&id).unwrap().sent = true;
        journal.save(journal_path)?;
    }
    journal.unsent = journal.digests.values().any(|n| !n.sent);
    Ok(())
}

fn refresh_native_receipts(journal: &mut Journal, journal_path: &Path, root: &Path) -> io::Result<()> {
    if !journal.native_pending { return Ok(()); }
    let pending: Vec<_> = journal.episodes.iter().filter_map(|(key, e)| {
        (e.attempted && e.outcome.is_none()).then(|| e.native_event.as_ref().map(|id| (key.clone(), e.uid.clone(), id.clone()))).flatten()
    }).collect();
    let mut changed = false;
    for (key, uid, id) in pending {
        let event = crate::notifications::get(root, &uid, &id)?;
        journal.episodes.get_mut(&key).unwrap().unclaimed_v2 = event.as_ref().is_some_and(|e|
            e["version"] == 2 && e["source"] == "claude-limit-recovery" && e["status"] == "pending");
        let outcome = match event.as_ref().and_then(|e| e["status"].as_str()) {
            Some("pending" | "submitting") => continue,
            Some("submitted") => "native event submitted; turn unconfirmed",
            Some("observed") => "native event observed; turn unconfirmed",
            Some("uncertain") => "native event outcome uncertain; no automatic retry",
            Some("cancelled") if event.as_ref().is_some_and(|e| e["cancel_reason"] == "superseded") => "not resumed: superseded by newer input or changed session scope",
            Some("cancelled") if event.as_ref().is_some_and(|e| e["cancel_reason"] == "recovery_disabled") => "not resumed: recovery disabled",
            Some("cancelled") => "not resumed: native event cancelled",
            _ => "native publication outcome unknown; no automatic retry",
        };
        journal.episodes.get_mut(&key).unwrap().outcome = Some(outcome.into());
        journal.unstaged = true;
        changed = true;
    }
    if changed { journal.refresh_pending(); journal.save(journal_path)?; }
    Ok(())
}

fn note_transient_refusal(episode: &mut Episode, account: Option<&str>, now: f64) -> bool {
    let new_wait = episode.queued_at.is_none();
    let first = *episode.queued_at.get_or_insert(now);
    let expired = now - first >= 600.0;
    if expired {
        episode.deferred = true;
        episode.deferred_account = account.map(str::to_owned);
        episode.deferred_reset_due = episode.reset_at.is_some_and(|at| now >= at as f64);
        episode.outcome = Some("pending (delivery unconfirmed)".into());
    }
    new_wait || expired
}

fn stage_digests(journal: &mut Journal, journal_path: &Path,
    unchecked: BTreeMap<String, Vec<String>>, account_changed: bool) -> io::Result<()> {
    let now = crate::agent_state::unix_now();
    let overdue = journal.next_digest_at.is_some_and(|at| now >= at);
    if !journal.unstaged && !overdue && unchecked.is_empty() && !account_changed && journal.pending_unchecked.is_empty() { return Ok(()); }
    let mut groups: BTreeMap<String, Vec<(Option<String>, String)>> = BTreeMap::new();
    let mut dirty = account_changed;
    let mut first_pending: BTreeMap<String, f64> = BTreeMap::new();
    for episode in journal.episodes.values().filter(|e| e.digest.is_none() && e.queued_at.is_some() && e.outcome.is_none()) {
        if let Some(manager) = &episode.manager {
            let at = episode.queued_at.unwrap_or(0.0);
            first_pending.entry(manager.clone()).and_modify(|old| *old = old.min(at)).or_insert(at);
        }
    }
    let waiting: std::collections::BTreeSet<_> = first_pending.iter()
        .filter(|(_, at)| now - **at < 600.0).map(|(manager, _)| manager.clone()).collect();
    for (key, episode) in &journal.episodes {
        let timed_out_pending = episode.digest.is_none() && episode.queued_at.is_some() && episode.outcome.is_none()
            && episode.manager.as_ref().is_some_and(|m| first_pending.get(m).is_some_and(|at| now - *at >= 600.0));
        if (!notice_ready(episode) && !timed_out_pending) || episode.manager.as_ref().is_some_and(|m| waiting.contains(m)) { continue; }
        if let Some(manager) = &episode.manager {
            let outcome = episode.outcome.as_deref().unwrap_or(if timed_out_pending && episode.unclaimed_v2 {
                "pending (delivery unconfirmed — consumer may need MCP reconnect)"
            } else if timed_out_pending { "pending (delivery unconfirmed)" } else { "attempt outcome unknown" });
            groups.entry(manager.clone()).or_default().push((Some(key.clone()), format!("{} ({}): {outcome}", episode.label, episode.uid)));
        } else {
            eprintln!("cm-daemon: Claude account recovery {}: {}", episode.uid, episode.outcome.as_deref().unwrap_or("attempt outcome unknown"));
        }
    }
    for (manager, rows) in unchecked {
        let pending = journal.pending_unchecked.entry(manager).or_default();
        for row in rows { if !pending.contains(&row) { pending.push(row); dirty = true; } }
    }
    let ready_managers: Vec<_> = journal.pending_unchecked.keys().filter(|m| !waiting.contains(*m)).cloned().collect();
    for manager in ready_managers {
        let rows = journal.pending_unchecked.remove(&manager).unwrap();
        groups.entry(manager).or_default().extend(rows.into_iter().map(|row| (None, format!("{row}: could not check"))));
        dirty = true;
    }
    for (manager, rows) in groups {
        let mut hasher = Sha256::new();
        hasher.update(manager.as_bytes());
        hasher.update(journal.last_account.as_deref().unwrap_or("").as_bytes());
        for (key, line) in &rows { hasher.update(key.as_deref().unwrap_or(line).as_bytes()); }
        let id = format!("claude-account-recovery:{:x}", hasher.finalize());
        let marker = format!("[cm-recovery {id}]");
        let text = format!("{marker} Claude account recovery:\n{}", rows.iter().map(|(_, line)| line.as_str()).collect::<Vec<_>>().join("\n"));
        for (key, _) in &rows {
            if let Some(key) = key {
                let episode = journal.episodes.get_mut(key).unwrap();
                episode.digest = Some(id.clone());
                if !episode.attempted && episode.queued_at.is_some() && episode.outcome.is_none() {
                    episode.deferred = true;
                    episode.deferred_account = journal.last_account.clone();
                    episode.deferred_reset_due = episode.reset_at.is_some_and(|at| chrono::Utc::now().timestamp() >= at);
                    episode.outcome = Some("pending (delivery unconfirmed)".into());
                }
            }
        }
        journal.digests.entry(id).or_insert(DigestNotice { manager, text, marker, sent: false });
        journal.unsent = true;
        dirty = true;
    }
    // No-manager outcomes have no notification target and are logged once.
    for episode in journal.episodes.values_mut().filter(|e| e.attempted && e.manager.is_none() && e.digest.is_none()) {
        episode.digest = Some("logged".into());
        dirty = true;
    }
    if dirty { journal.save(journal_path)?; }
    journal.unstaged = journal.episodes.values().any(notice_ready);
    journal.refresh_pending();
    Ok(())
}

impl Journal {
    fn new() -> Self { Self { version: 1, episodes: BTreeMap::new(), digests: BTreeMap::new(), last_account: None,
        pending_unchecked: BTreeMap::new(), unstaged: false, unsent: false, native_pending: false, next_digest_at: None } }
    fn refresh_pending(&mut self) {
        self.native_pending = false; self.next_digest_at = None;
        for e in self.episodes.values().filter(|e| e.queued_at.is_some() && e.outcome.is_none()) {
            if e.native_event.is_some() { self.native_pending = true; }
            if e.digest.is_none() {
                let deadline = e.queued_at.unwrap_or(0.0) + 600.0;
                self.next_digest_at = Some(self.next_digest_at.map_or(deadline, |old| old.min(deadline)));
            }
        }
    }
    fn load(path: &Path) -> io::Result<Self> {
        if !path.exists() && path.with_extension("quarantined").exists() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "recovery journal quarantined; a clean journal is required"));
        }
        match std::fs::read(path) {
            Ok(bytes) => {
                let mut journal: Self = serde_json::from_slice(&bytes)?;
                if journal.version != 1 { return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown account recovery journal")); }
                journal.unstaged = journal.episodes.values().any(notice_ready);
                journal.unsent = journal.digests.values().any(|n| !n.sent);
                journal.refresh_pending();
                Ok(journal)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::new()),
            Err(e) => Err(e),
        }
    }
    fn save(&self, path: &Path) -> io::Result<()> {
        crate::state::write_json_atomic(path, &serde_json::to_string(self)?, true)
    }
    fn observe(&mut self, uid: &str, record: &LimitRecord, account: Option<&str>) -> &mut Episode {
        // Include both identity components: a record UUID in another session
        // cannot inherit or reset this session's attempt.
        let key = format!("{uid}:{}", record.id);
        self.episodes.entry(key).or_insert_with(|| Episode {
            uid: uid.into(), record_id: record.id.clone(), native_id: record.session_id.clone(),
            baseline_account: account.map(str::to_owned), reset_at: record.reset_at, attempted: false,
            manager: None, label: uid.into(), outcome: None, digest: None,
            unmanaged_logged: false,
            native_event: None, queued_at: None, unclaimed_v2: false,
            deferred: false, deferred_account: None, deferred_reset_due: false, fence: None,
        })
    }
}

impl Episode {
    fn armed(&self, account: Option<&str>, now: i64) -> bool {
        if self.attempted { return false; }
        let reset_due = self.reset_at.is_some_and(|reset| now >= reset);
        if self.deferred {
            let new_switch = self.deferred_account.as_deref().zip(account).is_some_and(|(old, new)| old != new);
            return new_switch || (reset_due && !self.deferred_reset_due);
        }
        reset_due || self.baseline_account.as_deref().zip(account).is_some_and(|(old, new)| old != new)
    }

    fn start_new_edge(&mut self) {
        self.deferred = false;
        self.deferred_account = None;
        self.deferred_reset_due = false;
        self.outcome = None;
        self.digest = None;
        self.queued_at = None;
        self.unclaimed_v2 = false;
    }
}

fn notice_ready(e: &Episode) -> bool {
    e.digest.is_none() && (e.outcome.is_some() || (e.attempted && e.native_event.is_none()))
}

/// Return a one-way, stable account identity, never a token or e-mail address.
/// Token refresh and unrelated profile changes do not count as a switch.
fn account_fingerprint(path: &Path) -> io::Result<String> {
    const MAX: u64 = 8 * 1024 * 1024;
    let file = std::fs::File::open(path)?;
    if file.metadata()?.len() > MAX {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Claude profile too large"));
    }
    // One read, then parse only the account id. `from_reader` on a bare File
    // issued one read(2) per byte: ~320k syscalls for cm-sessions' profile on
    // every change Claude makes to it (2026-11-05).
    #[derive(Deserialize)]
    struct Profile { #[serde(rename = "oauthAccount")] oauth_account: Option<Account> }
    #[derive(Deserialize)]
    struct Account { #[serde(rename = "accountUuid")] account_uuid: Option<Value> }
    let mut bytes = Vec::new();
    file.take(MAX + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "Claude profile too large"));
    }
    let profile: Profile = serde_json::from_slice(&bytes)?;
    let id = profile.oauth_account.and_then(|a| a.account_uuid)
        .and_then(|v| v.as_str().and_then(|s| uuid::Uuid::parse_str(s).ok()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Claude account identity unavailable"))?;
    Ok(format!("{:x}", Sha256::digest(id.as_bytes())))
}

fn profile_path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|s| !s.is_empty()) {
        Some(PathBuf::from(dir).join(".claude.json"))
    } else {
        Some(PathBuf::from(std::env::var_os("HOME")?).join(".claude.json"))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SwitchCandidate {
    pid: libc::pid_t,
    generation: u64,
    child_start_time: Option<u64>,
    turn_seq: u64,
    /// Historical sighting for dismissal handling; never proof of the
    /// currently displayed screen, which must be observed again each pass.
    seen: bool,
    /// When CM observed the switch, independent of the screen probe. Old
    /// journals may lack it; only those candidates restart on observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    switch_observed_at: Option<f64>,
}

#[derive(Default, Serialize, Deserialize)]
struct SwitchJournal {
    account: String,
    candidates: BTreeMap<String, SwitchCandidate>,
}

/// Unlike recovery's journal, this tracks every live Claude at a switch.
/// An unavailable screen is not proof that there was no limit: retain the
/// candidate until a fresh screen observation, replacement, or input resolves it.
fn observe_limit_switch(state: &Arc<Mutex<crate::state::DaemonState>>,
    observation: &mut AccountObservation) -> io::Result<()> {
    let Some(profile) = profile_path() else { return Ok(()); };
    observe_limit_switch_profile(state, observation, &profile, process_uses_profile)
}

fn observe_limit_switch_profile(state: &Arc<Mutex<crate::state::DaemonState>>,
    observation: &mut AccountObservation, profile: &Path,
    uses_profile: impl Fn(libc::pid_t, &Path) -> io::Result<bool>) -> io::Result<()> {
    observe_limit_switch_profile_at(state, observation, profile, uses_profile, None)
}

fn observe_limit_switch_profile_at(state: &Arc<Mutex<crate::state::DaemonState>>,
    observation: &mut AccountObservation, profile: &Path,
    uses_profile: impl Fn(libc::pid_t, &Path) -> io::Result<bool>, test_now: Option<f64>) -> io::Result<()> {
    let account = observation.fingerprint(profile)?;
    let now = test_now.unwrap_or_else(crate::agent_state::unix_now);
    let path = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(base) = &st.daemon_sessions_path else { return Ok(()); };
        base.with_file_name("daemon-claude-limit-account.json")
    };
    let mut journal = match std::fs::read(&path) {
        Ok(bytes) => {
            let value: Value = serde_json::from_slice(&bytes)?;
            // Compatibility with the first implementation's fingerprint file.
            if let Some(old) = value.as_str() {
                SwitchJournal { account: old.into(), candidates: BTreeMap::new() }
            } else { serde_json::from_value(value)? }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => SwitchJournal::default(),
        Err(e) => return Err(e),
    };
    if journal.account != account {
        let initial = journal.account.is_empty();
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        let mut candidates = BTreeMap::new();
        if !initial {
            for (uid, s) in &st.sessions {
                if s.session_type != "claude-code" || s.last_exit.kernel_set() { continue; }
                let mut cell = s.agent_state.lock().unwrap_or_else(|p| p.into_inner());
                cell.inputs.limit_account_switch = None;
                candidates.insert(uid.clone(), SwitchCandidate { pid: s.pid, generation: s.generation,
                    child_start_time: cell.child_start_time, turn_seq: cell.inputs.turn_seq, seen: false,
                    switch_observed_at: Some(now) });
            }
        }
        drop(st);
        // The new baseline and ALL unevaluated candidates commit together, so
        // a delayed presence/screen poll cannot consume and lose the switch.
        journal = SwitchJournal { account, candidates };
        crate::state::write_json_atomic(&path, &serde_json::to_string(&journal)?, true)?;
        observation.switch_screens.clear();
        observation.switch_profiles.clear();
    }
    let uids: Vec<_> = journal.candidates.keys().cloned().collect();
    for uid in uids {
        let candidate = journal.candidates[&uid].clone();
        // A PID alone can be reused. Without a process start identity the
        // candidate remains unresolved, rather than inheriting an old timer.
        if candidate.child_start_time.is_none() { continue; }
        let target = {
            let st = state.lock().unwrap_or_else(|p| p.into_inner());
            st.sessions.get(&uid).and_then(|s| {
                let cell = s.agent_state.lock().unwrap_or_else(|p| p.into_inner());
                (s.session_type == "claude-code" && !s.last_exit.kernel_set()
                    && s.pid == candidate.pid && s.generation == candidate.generation
                    && cell.child_start_time == candidate.child_start_time
                    && cell.inputs.turn_seq == candidate.turn_seq)
                    .then(|| (Arc::clone(&s.agent_state), Arc::clone(&s.fanout), s.last_cols, s.last_rows))
            })
        };
        let Some((cell, fanout, cols, rows)) = target else {
            let st = state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(s) = st.sessions.get(&uid) {
                s.agent_state.lock().unwrap_or_else(|p| p.into_inner()).inputs.limit_account_switch = None;
            }
            drop(st);
            journal.candidates.remove(&uid);
            observation.switch_screens.remove(&uid);
            observation.switch_profiles.remove(&uid);
            crate::state::write_json_atomic(&path, &serde_json::to_string(&journal)?, true)?;
            continue;
        };
        let profile_key = (candidate.pid, candidate.generation, candidate.child_start_time, profile.to_owned());
        let profile_result = match observation.switch_profiles.get(&uid) {
            Some((key, matched)) if *key == profile_key => Ok(*matched),
            _ => uses_profile(candidate.pid, profile).inspect(|matched| {
                observation.switch_profiles.insert(uid.clone(), (profile_key, *matched));
            }),
        };
        match profile_result {
            Ok(true) => {},
            Ok(false) => {
                cell.lock().unwrap_or_else(|p| p.into_inner()).inputs.limit_account_switch = None;
                journal.candidates.remove(&uid);
                observation.switch_screens.remove(&uid);
                observation.switch_profiles.remove(&uid);
                crate::state::write_json_atomic(&path, &serde_json::to_string(&journal)?, true)?;
                continue;
            },
            Err(_) => {
                cell.lock().unwrap_or_else(|p| p.into_inner()).inputs.limit_account_switch = None;
                continue;
            },
        }
        let probe = fanout.snapshot_since(Some(u64::MAX));
        let geometry = fanout.geometry_version();
        let key = (candidate.pid, candidate.generation, probe.cursor, geometry, cols, rows);
        let screen = if probe.closed { None } else if let Some((cached, menu)) = observation.switch_screens.get(&uid) {
            if *cached == key { Some((*menu, probe.cursor, geometry)) }
            else { crate::claude_limit_menu::current_limit_menu(&fanout, cols, rows) }
        } else { crate::claude_limit_menu::current_limit_menu(&fanout, cols, rows) };
        let Some((menu, cursor, geometry)) = screen else {
            cell.lock().unwrap_or_else(|p| p.into_inner()).inputs.limit_account_switch = None;
            continue;
        };
        observation.switch_screens.insert(uid.clone(), ((candidate.pid, candidate.generation, cursor, geometry, cols, rows), menu));
        let initially_valid = {
            let st = state.lock().unwrap_or_else(|p| p.into_inner());
            let valid = st.sessions.get(&uid).is_some_and(|s| s.pid == candidate.pid
                && s.generation == candidate.generation && !s.last_exit.kernel_set()
                && Arc::ptr_eq(&s.agent_state, &cell));
            let fresh = fanout.snapshot_since(Some(cursor));
            let c = cell.lock().unwrap_or_else(|p| p.into_inner());
            valid && c.child_start_time == candidate.child_start_time && c.inputs.turn_seq == candidate.turn_seq
                && !fresh.closed && fresh.cursor == cursor && fanout.geometry_version() == geometry
        };
        if !initially_valid {
            cell.lock().unwrap_or_else(|p| p.into_inner()).inputs.limit_account_switch = None;
            continue;
        }
        if menu && (!candidate.seen || candidate.switch_observed_at.is_none()) {
            let entry = journal.candidates.get_mut(&uid).unwrap();
            if menu { entry.seen = true; }
            // An old brain may have dropped this field. A valid menu poll
            // starts a new clock; never infer an earlier switch.
            if entry.switch_observed_at.is_none() { entry.switch_observed_at = Some(now); }
            // Save the lifecycle fact and fallback time before publishing a
            // deadline. The repaint is checked again below and on the next pass.
            crate::state::write_json_atomic(&path, &serde_json::to_string(&journal)?, true)?;
        }
        // Fence both the session incarnation and screen against races while
        // rendering. Changed evidence is revisited on the next pass.
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        let valid = st.sessions.get(&uid).is_some_and(|s| s.pid == candidate.pid
            && s.generation == candidate.generation && !s.last_exit.kernel_set()
            && Arc::ptr_eq(&s.agent_state, &cell));
        let fresh = fanout.snapshot_since(Some(cursor));
        let mut c = cell.lock().unwrap_or_else(|p| p.into_inner());
        if !valid || c.child_start_time != candidate.child_start_time || c.inputs.turn_seq != candidate.turn_seq
            || fresh.closed || fresh.cursor != cursor || fanout.geometry_version() != geometry {
            c.inputs.limit_account_switch = None;
            continue;
        }
        if menu {
            let switch_at = journal.candidates[&uid].switch_observed_at.expect("menu observation sets switch time");
            c.inputs.limit_account_switch = Some(crate::agent_state::LimitAccountSwitch {
                at: switch_at, observed_at: now, turn_seq: candidate.turn_seq,
            });
        } else {
            c.inputs.limit_account_switch = None;
            drop(c);
            drop(st);
            // A fresh non-menu screen resolves this switch for the session.
            // A later limit in the same turn is a new event, not evidence that
            // the session stayed on the limit screen across the switch.
            journal.candidates.remove(&uid);
            observation.switch_screens.remove(&uid);
            observation.switch_profiles.remove(&uid);
            crate::state::write_json_atomic(&path, &serde_json::to_string(&journal)?, true)?;
        }
    }
    Ok(())
}

fn clear_limit_switch_observations(state: &Arc<Mutex<crate::state::DaemonState>>) {
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    for session in st.sessions.values() {
        session.agent_state.lock().unwrap_or_else(|p| p.into_inner()).inputs.limit_account_switch = None;
    }
}

/// Journal/config mutation body. Reload calls this while holding the journal
/// gate followed by the configuration write gate; startup uses the public
/// wrapper below. A disabled marker stops consumers before pending events are
/// cancelled; submitted/uncertain receipts are never retracted or replayed.
pub(crate) fn configure_inner(state: &Arc<Mutex<crate::state::DaemonState>>, enabled: bool) -> io::Result<()> {
    let (root, path) = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(base) = &st.daemon_sessions_path else { return Ok(()); };
        (st.messaging_root.clone(), base.with_file_name("daemon-claude-account-recovery.json"))
    };
    let was_enabled = crate::notifications::recovery_enabled(&root);
    if !enabled { crate::notifications::set_recovery_enabled(&root, false)?; }
    let journal = match Journal::load(&path) {
        Ok(journal) => journal,
        Err(e) => {
            crate::notifications::set_recovery_enabled(&root, false)?;
            if path.exists() {
                let latch = path.with_extension("quarantined");
                crate::state::write_json_atomic(&latch, &json!({"reason":"journal_unreadable", "at":chrono::Utc::now().timestamp()}).to_string(), true)?;
                let quarantined = path.with_file_name(format!("{}.corrupt-{}", path.file_name().unwrap_or_default().to_string_lossy(), chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()));
                std::fs::rename(&path, &quarantined)?;
                eprintln!("cm-daemon: Claude recovery journal quarantined at {}", quarantined.display());
            }
            return Err(e);
        }
    };
    if !enabled || !was_enabled {
        for episode in journal.episodes.values() {
            if let Some(id) = &episode.native_event {
                crate::notifications::cancel_recovery_pending(&root, &episode.uid, id, "recovery_disabled")?;
            }
        }
    }
    if enabled && !was_enabled {
        if path.with_extension("quarantined").exists() {
            crate::notifications::cancel_all_recovery_pending(&root)?;
        }
        crate::notifications::set_recovery_enabled(&root, true)?;
    }
    Ok(())
}

pub(crate) fn configure(state: &Arc<Mutex<crate::state::DaemonState>>, enabled: bool) -> io::Result<()> {
    let _journal = journal_gate().lock().unwrap_or_else(|p| p.into_inner());
    configure_inner(state, enabled)
}

/// A session can override HOME or CLAUDE_CONFIG_DIR at launch. Never use the
/// host account change as evidence for an independently configured client.
fn process_uses_profile(pid: libc::pid_t, profile: &Path) -> io::Result<bool> {
    use std::os::unix::ffi::OsStringExt;
    if pid <= 0 { return Ok(false); }
    let file = std::fs::File::open(format!("/proc/{pid}/environ"))?;
    let mut bytes = Vec::new(); file.take(8 * 1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 8 * 1024 * 1024 { return Err(io::Error::new(io::ErrorKind::InvalidData, "process environment too large")); }
    let mut home = None; let mut config = None;
    for entry in bytes.split(|b| *b == 0) {
        if let Some(value) = entry.strip_prefix(b"HOME=") { home = Some(PathBuf::from(std::ffi::OsString::from_vec(value.to_vec()))); }
        if let Some(value) = entry.strip_prefix(b"CLAUDE_CONFIG_DIR=") {
            if !value.is_empty() { config = Some(PathBuf::from(std::ffi::OsString::from_vec(value.to_vec()))); }
        }
    }
    let expected = if let Some(dir) = config { dir.join(".claude.json") }
        else if let Some(home) = home { home.join(".claude.json") }
        else { return Ok(false); };
    Ok(std::fs::canonicalize(expected)? == std::fs::canonicalize(profile)?)
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp { inode: u64, len: u64, mtime: (i64, i64), ctime: (i64, i64) }
impl FileStamp {
    fn read(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path)?;
        if !m.is_file() { return Err(io::Error::new(io::ErrorKind::InvalidData, "not a regular file")); }
        Ok(Self { inode: m.ino(), len: m.len(), mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()) })
    }
}

#[derive(Default)]
struct AccountObservation {
    account: Option<String>,
    seen_at: i64,
    profile: Option<(PathBuf, FileStamp, String)>,
    journal: Option<(PathBuf, FileStamp, Journal)>,
    tails: BTreeMap<PathBuf, (FileStamp, String, Result<Option<LimitRecord>, String>)>,
    screens: BTreeMap<String, ((libc::pid_t, u64, u64, u64, u16, u16), bool)>,
    composer_busy: bool,
    switch_screens: BTreeMap<String, ((libc::pid_t, u64, u64, u64, u16, u16), bool)>,
    switch_profiles: BTreeMap<String, ((libc::pid_t, u64, Option<u64>, PathBuf), bool)>,
    #[cfg(test)] profile_reads: usize,
    #[cfg(test)] journal_reads: usize,
    #[cfg(test)] tail_reads: usize,
}
impl AccountObservation {
    fn fingerprint(&mut self, path: &Path) -> io::Result<String> {
        let stamp = FileStamp::read(path)?;
        if let Some((p, s, value)) = &self.profile {
            if p == path && *s == stamp { return Ok(value.clone()); }
        }
        #[cfg(test)] { self.profile_reads += 1; }
        let value = account_fingerprint(path)?;
        self.profile = Some((path.to_owned(), stamp, value.clone()));
        Ok(value)
    }
    fn read_journal(&mut self, path: &Path) -> io::Result<Journal> {
        if let Ok(stamp) = FileStamp::read(path) {
            if let Some((p, s, journal)) = self.journal.take() {
                if p == path && s == stamp { return Ok(journal); }
            }
        }
        #[cfg(test)] { self.journal_reads += 1; }
        Journal::load(path)
    }
    fn cache_journal(&mut self, path: &Path, journal: Journal) {
        self.journal = FileStamp::read(path).ok().map(|stamp| (path.to_owned(), stamp, journal));
    }
    fn limit(&mut self, path: &Path, native_id: &str) -> io::Result<Option<LimitRecord>> {
        let stamp = FileStamp::read(path)?;
        if let Some((s, id, result)) = self.tails.get(path) {
            if *s == stamp && id == native_id {
                return result.clone().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
            }
        }
        #[cfg(test)] { self.tail_reads += 1; }
        let result = latest_limit(path, native_id).map_err(|e| e.to_string());
        if self.tails.len() >= 512 { self.tails.clear(); }
        self.tails.insert(path.to_owned(), (stamp, native_id.to_owned(), result.clone()));
        result.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

fn baseline_for_record<'a>(prior: &'a AccountObservation, current: Option<&'a str>, failed_at: i64) -> Option<&'a str> {
    match (prior.account.as_deref(), current) {
        (Some(old), Some(new)) if old != new && prior.seen_at > failed_at => Some(old),
        (_, current) => current,
    }
}

struct Target {
    uid: String,
    label: String,
    manager: Option<String>,
    native_id: String,
    path: Option<PathBuf>,
    fallback_cwd: Option<PathBuf>,
    generation: u64,
    pid: libc::pid_t,
    incarnation: Option<u64>,
    agent: crate::agent_state::AgentState,
    input: crate::session::InputHandle,
    fanout: Arc<crate::session::PtyByteFanout>,
    cols: u16,
    rows: u16,
    captured: Instant,
}

fn targets(state: &crate::state::DaemonState) -> Vec<Target> {
    let mut result = Vec::new();
    for (uid, session) in &state.sessions {
        if session.session_type != "claude-code" || session.last_exit.kernel_set()
            || session.workflow_run_id.is_some() || session.continuous_task_id.is_some()
            || crate::rotation::in_progress(uid) || crate::handoff::in_progress(uid)
            || crate::codex_recovery::in_progress(uid) || crate::claude_recovery::admission_blocked(uid) { continue; }
        let agent = crate::agent_state::current(session);
        let presence = session.agent_state.lock().unwrap_or_else(|p| p.into_inner()).inputs.presence.clone();
        let Some(presence) = presence.filter(|p| p.valid && p.status == crate::agent_state::PresenceStatus::Idle) else { continue; };
        // A not-yet-bound idle Claude needs a chance to establish its exact
        // transcript before the agent-state reader can classify its error.
        if !failed_boundary(&agent) && session.transcript_path.is_some() { continue; }
        let native_id = presence.native_session_id.filter(|id| uuid::Uuid::parse_str(id).is_ok()).unwrap_or_default();
        let fallback_cwd = if session.transcript_path.is_none() {
            state.workspaces.get(&session.workspace_id).and_then(|w| w.worktree_path.clone())
        } else { None };
        let path = session.transcript_path.as_ref().map(PathBuf::from).or_else(|| {
            (!native_id.is_empty()).then(|| fallback_cwd.as_ref().and_then(|cwd| crate::transcript_detect::claude_transcript_path(cwd, &native_id))).flatten()
        });
        result.push(Target { uid: uid.clone(), label: session.title.clone(), manager: session.managed_by_uid.clone(),
            native_id, path, fallback_cwd, generation: session.generation, pid: session.pid,
            incarnation: session.holder_incarnation, agent, input: session.input_handle(), fanout: Arc::clone(&session.fanout),
            cols: session.last_cols, rows: session.last_rows, captured: Instant::now() });
    }
    result.sort_by(|a, b| a.uid.cmp(&b.uid));
    result
}

struct WakeHold(String);
impl Drop for WakeHold {
    fn drop(&mut self) { crate::rotation::unhold(&self.0, crate::rotation::HoldOwner::ClaudeAccountRecovery); }
}

/// Check fallback cwd from the exact error record; an encoded directory can
/// collide for different paths, so a matching filename alone is insufficient.
fn fallback_cwd_matches(path: &Path, record: &LimitRecord, cwd: &Path) -> io::Result<bool> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(MAX_TAIL)))?;
    let mut bytes = Vec::new(); file.take(MAX_TAIL + 1).read_to_end(&mut bytes)?;
    for line in bytes.split(|b| *b == b'\n').rev() {
        let Ok(v) = serde_json::from_slice::<Value>(line) else { continue; };
        if v["uuid"] == record.id {
            let Some(found) = v["cwd"].as_str() else { return Ok(false); };
            return Ok(std::fs::canonicalize(found)? == std::fs::canonicalize(cwd)?);
        }
    }
    Ok(false)
}

/// Bind only the previously absent path, using the same lifecycle exclusion as
/// ordinary transcript updates. A concurrent resume/rebind always wins.
fn bind_fallback(state: &Arc<Mutex<crate::state::DaemonState>>, target: &Target,
    record: &LimitRecord, path: &Path, cwd: &Path) -> io::Result<bool> {
    let gate = crate::claude_recovery::lifecycle_gate(&target.uid);
    let Ok(_guard) = gate.try_write() else { return Ok(false); };
    if latest_limit(path, &target.native_id)?.as_ref() != Some(record)
        || !fallback_cwd_matches(path, record, cwd)? { return Ok(false); }
    let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
    if st.restarting || st.draining || !st.config.claude_limit_recovery || target.manager.is_none() { return Ok(false); }
    let Some(session) = st.sessions.get_mut(&target.uid) else { return Ok(false); };
    let presence = session.agent_state.lock().unwrap_or_else(|p| p.into_inner()).inputs.presence.clone();
    if session.pid != target.pid || session.holder_incarnation != target.incarnation
        || session.generation != target.generation || session.transcript_path.is_some()
        || !target.input.belongs_to(session) || session.last_exit.kernel_set()
        || session.managed_by_uid != target.manager || session.workflow_run_id.is_some() || session.continuous_task_id.is_some()
        || !presence.is_some_and(|p| p.valid && p.status == crate::agent_state::PresenceStatus::Idle
            && p.native_session_id.as_deref() == Some(target.native_id.as_str())) { return Ok(false); }
    let Some(path) = path.to_str() else { return Ok(false); };
    session.transcript_path = Some(path.to_owned());
    session.generation = session.generation.saturating_add(1);
    let entry = crate::control::methods::transcript_updated_entry(session);
    st.persist_sessions_best_effort();
    crate::control::methods::broadcast_transcript_updated(&st, &target.uid, entry);
    Ok(true)
}

fn session_still_eligible(st: &crate::state::DaemonState, target: &Target) -> bool {
    let Some(session) = st.sessions.get(&target.uid) else { return false; };
    !st.restarting && !st.draining && st.config.claude_limit_recovery
        && session.pid == target.pid && session.holder_incarnation == target.incarnation
        && session.generation == target.generation && target.input.belongs_to(session)
        && !session.last_exit.kernel_set() && session.workflow_run_id.is_none() && session.continuous_task_id.is_none()
        && session.managed_by_uid.is_some() && session.managed_by_uid == target.manager
        && !crate::rotation::in_progress(&target.uid) && !crate::handoff::in_progress(&target.uid)
        && failed_boundary(&crate::agent_state::current(session))
}

fn attempt(state: &Arc<Mutex<crate::state::DaemonState>>, target: &Target, record: &LimitRecord,
    profile: &Path, journal: &mut Journal, journal_path: &Path, messaging_root: &Path,
    observation: &mut AccountObservation, allow_pty: bool) -> io::Result<bool> {
    observation.composer_busy = false;
    if target.manager.is_none() { return Ok(false); }
    let lifecycle = crate::claude_recovery::lifecycle_gate(&target.uid);
    let Ok(_lifecycle) = lifecycle.try_write() else { return Ok(false); };
    if crate::claude_recovery::admission_blocked(&target.uid)
        || crate::claude_recovery::has_pending_input(&target.uid) { return Ok(false); }
    if !crate::notifications::recovery_enabled(messaging_root) { return Ok(false); }
    let (_, transport) = crate::notifications::snapshot_strict(messaging_root, &target.uid)?;
    let native = crate::notifications::recovery_transport_ready(transport.as_ref(), &target.native_id, crate::agent_state::unix_now());
    if native {
        let _config = config_gate().read().unwrap_or_else(|p| p.into_inner());
        {
            let st = state.lock().unwrap_or_else(|p| p.into_inner());
            if !session_still_eligible(&st, target) { return Ok(false); }
        }
        let Some(path) = target.path.as_ref() else { return Ok(false); };
        let key = format!("{}:{}", target.uid, record.id);
        let id = format!("claude-limit:{}:{}", target.native_id, record.id);
        let marker = format!("[cm-recovery {id}]");
        let text = format!("{marker} Your last turn stopped on a usage limit. Capacity may be available now; continue where you stopped. If it fails again, stop and wait.");
        return target.input.admit_claude_limit_notice(target.captured, target.agent.turn_seq,
            target.agent.last_turn.ended_at, &target.agent.background, || {
                crate::notifications::publish_recovery_if(messaging_root, &target.uid, &id, &text, &marker,
                    &target.native_id, record.at as f64, crate::agent_state::unix_now(),
                    &json!({"manager": target.manager, "generation": target.generation}), || {
                        if latest_limit(path, &target.native_id)?.as_ref() != Some(record) { return Ok(false); }
                        if let Some(cwd) = &target.fallback_cwd { if !fallback_cwd_matches(path, record, cwd)? { return Ok(false); } }
                        let account = if process_uses_profile(target.pid, profile).unwrap_or(false) { account_fingerprint(profile).ok() } else { None };
                        let Some(episode) = journal.episodes.get_mut(&key) else { return Ok(false); };
                        if !episode.armed(account.as_deref(), chrono::Utc::now().timestamp()) { return Ok(false); }
                        episode.attempted = true; episode.native_event = Some(id.clone()); episode.queued_at.get_or_insert_with(crate::agent_state::unix_now);
                        episode.fence = Some(AttemptFence { pid: target.pid, generation: target.generation,
                            incarnation: target.incarnation, admitted_at: crate::agent_state::unix_now(),
                            deadline_at: crate::agent_state::unix_now() + 15.0,
                            turn_seq_before: target.agent.turn_seq,
                            engine_started_before: target.agent.engine_turn_started_at });
                        journal.refresh_pending();
                        if let Err(e) = journal.save(journal_path) {
                            let episode = journal.episodes.get_mut(&key).unwrap(); episode.attempted = false; episode.native_event = None; episode.fence = None;
                            journal.refresh_pending();
                            return Err(e);
                        }
                        Ok(true)
                    }, || target.input.claude_limit_boundary_matches(target.agent.turn_seq,
                        target.agent.last_turn.ended_at, &target.agent.background)).map(|event| event.is_some())
            });
    }
    if !allow_pty || !crate::notifications::recovery_transport_definitely_unready(transport.as_ref(), &target.native_id, crate::agent_state::unix_now()) { return Ok(false); }
    // The PTY fallback has a paste/submit gap. Never use it while Claude has
    // live background work that can enqueue another turn during that gap.
    if !target.agent.background.jobs.is_empty() || !target.agent.background.crons.is_empty() { return Ok(false); }
    let geometry_version = target.fanout.geometry_version();
    let cursor = target.fanout.snapshot_since(Some(u64::MAX));
    if cursor.closed { return Ok(false); }
    let screen_key = (target.pid, target.generation, cursor.cursor, geometry_version, target.cols, target.rows);
    if let Some((key, draft)) = observation.screens.get(&target.uid) {
        if *key == screen_key { observation.composer_busy = *draft; return Ok(false); }
    }
    let snapshot = target.fanout.snapshot_since(None);
    if snapshot.closed { return Ok(false); }
    let screen_key = (target.pid, target.generation, snapshot.cursor, geometry_version, target.cols, target.rows);
    let mut screen = crate::workflow::pty_tracker::PtyModeTracker::with_size(target.cols.max(1) as usize, target.rows.max(1) as usize);
    screen.feed(&snapshot.bytes, Instant::now());
    let mode = target.fanout.keyboard().0.or_else(|| screen.composer_ready().then(|| screen.term_mode()));
    if mode.is_none() || !screen.claude_recovery_composer_ready() {
        if observation.screens.len() >= 512 { observation.screens.clear(); }
        observation.composer_busy = screen.claude_recovery_composer_has_draft();
        observation.screens.insert(target.uid.clone(), (screen_key, observation.composer_busy));
        return Ok(false);
    }
    observation.screens.remove(&target.uid);
    let _config = config_gate().read().unwrap_or_else(|p| p.into_inner());
    {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if !session_still_eligible(&st, target) { return Ok(false); }
        if st.sessions.get(&target.uid).is_none_or(|s| s.last_cols != target.cols || s.last_rows != target.rows) { return Ok(false); }
        if !crate::rotation::hold(&st, &target.uid, crate::rotation::HoldOwner::ClaudeAccountRecovery) { return Ok(false); }
    }
    let _hold = WakeHold(target.uid.clone());
    if target.fanout.geometry_version() != geometry_version { return Ok(false); }
    let Some(_native) = crate::notifications::recovery_input_guard(messaging_root, &target.uid, record.at as f64)? else { return Ok(false); };
    let Some(path) = target.path.as_ref() else { return Ok(false); };
    let key = format!("{}:{}", target.uid, record.id);
    let enter = crate::workflow::pty_tracker::enter_bytes_for_mode(mode.unwrap());
    let committed_stamp = std::cell::RefCell::new(None);
    target.input.write_claude_limit_resume(target.captured, target.agent.turn_seq, target.agent.last_turn.ended_at,
        &target.agent.background, enter, || {
        let fresh = target.fanout.snapshot_since(Some(snapshot.cursor));
        if fresh.closed || fresh.cursor != snapshot.cursor || latest_limit(path, &target.native_id)?.as_ref() != Some(record) { return Ok(false); }
        if let Some(cwd) = &target.fallback_cwd { if !fallback_cwd_matches(path, record, cwd)? { return Ok(false); } }
        let account = if process_uses_profile(target.pid, profile).unwrap_or(false) {
            account_fingerprint(profile).ok()
        } else { None };
        let Some(episode) = journal.episodes.get_mut(&key) else { return Ok(false); };
        if !episode.armed(account.as_deref(), chrono::Utc::now().timestamp()) { return Ok(false); }
        *committed_stamp.borrow_mut() = Some(FileStamp::read(path)?);
        episode.attempted = true;
        episode.fence = Some(AttemptFence { pid: target.pid, generation: target.generation,
            incarnation: target.incarnation, admitted_at: crate::agent_state::unix_now(),
            deadline_at: crate::agent_state::unix_now() + 15.0,
            turn_seq_before: target.agent.turn_seq,
            engine_started_before: target.agent.engine_turn_started_at });
        let was_unstaged = journal.unstaged;
        journal.unstaged = true;
        if let Err(e) = journal.save(journal_path) {
            // No terminal byte has been written when persistence fails.
            journal.episodes.get_mut(&key).unwrap().attempted = false;
            journal.episodes.get_mut(&key).unwrap().fence = None;
            journal.unstaged = was_unstaged;
            return Err(e);
        }
        Ok(true)
    }, || Ok(committed_stamp.borrow().as_ref() == Some(&FileStamp::read(path)?)), || {
        let fresh = target.fanout.snapshot_since(Some(snapshot.cursor));
        !fresh.closed && fresh.cursor == snapshot.cursor && target.fanout.geometry_version() == geometry_version
    }, || {
        Ok(target.fanout.geometry_version() == geometry_version
            && latest_limit(path, &target.native_id)?.as_ref() == Some(record))
    })
}

/// Explicit, caller-selected recovery using the same durable episode and
/// native publication fences as the background policy.  This path is native
/// only: it never guesses at a PTY dialog or presses Enter.  A target must
/// already have an observed, armed episode (account switch/reset evidence),
/// which keeps arbitrary selected UIDs from bypassing #69's provenance fence.
pub(crate) const MAX_BULK_RESUME_TARGETS: usize = 32;

pub(crate) fn request_many(
    state: &Arc<Mutex<crate::state::DaemonState>>,
    uids: &[String],
) -> Value {
    let _journal_gate = journal_gate().lock().unwrap_or_else(|p| p.into_inner());
    let (journal_path, root, enabled, candidates) = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(base) = st.daemon_sessions_path.as_ref() else {
            return json!({"results": uids.iter().map(|uid| json!({"session_uid":uid,"status":"refused","reason":"recovery journal unavailable"})).collect::<Vec<_>>()});
        };
        let candidates = if st.config.claude_limit_recovery && !st.restarting && !st.draining {
            targets(&st)
        } else { Vec::new() };
        (base.with_file_name("daemon-claude-account-recovery.json"), st.messaging_root.clone(),
         st.config.claude_limit_recovery && !st.restarting && !st.draining, candidates)
    };
    let mut runtime = AccountObservation::default();
    let mut journal = match runtime.read_journal(&journal_path) {
        Ok(journal) => journal,
        Err(e) => return json!({"results": uids.iter().map(|uid| json!({"session_uid":uid,"status":"uncertain","reason":format!("journal unreadable: {e}")})).collect::<Vec<_>>()})
    };
    let Some(profile) = profile_path() else {
        return json!({"results": uids.iter().map(|uid| json!({"session_uid":uid,"status":"refused","reason":"Claude account identity unavailable"})).collect::<Vec<_>>()});
    };
    let account = runtime.fingerprint(&profile).ok();
    let mut admitted = false;
    let mut results = Vec::with_capacity(uids.len());
    for uid in uids {
        let result = || -> Value {
            let Some(target) = candidates.iter().find(|target| &target.uid == uid) else {
                return json!({"session_uid":uid,"status":"refused","reason": if !enabled { "recovery disabled or daemon not at a safe boundary" } else { "target is not an eligible managed Claude limit episode" }});
            };
            let Some(path) = target.path.as_ref() else {
                return json!({"session_uid":uid,"status":"refused","reason":"bound transcript unavailable"});
            };
            if !process_uses_profile(target.pid, &profile).unwrap_or(false) {
                return json!({"session_uid":uid,"status":"refused","reason":"account identity is not bound to target"});
            }
            let record = match runtime.limit(path, &target.native_id) {
                Ok(Some(record)) => record,
                Ok(None) => return json!({"session_uid":uid,"status":"refused","reason":"limit episode no longer current"}),
                Err(_) => return json!({"session_uid":uid,"status":"uncertain","reason":"limit episode could not be checked"}),
            };
            let key = format!("{}:{}", uid, record.id);
            let Some(episode) = journal.episodes.get(&key) else {
                return json!({"session_uid":uid,"status":"refused","reason":"episode has not been armed by account switch/reset evidence"});
            };
            if episode.attempted {
                return json!({"session_uid":uid,"status":"uncertain","reason":"episode already attempted; no replay"});
            }
            if !episode.armed(account.as_deref(), chrono::Utc::now().timestamp()) {
                return json!({"session_uid":uid,"status":"refused","reason":"episode has no fresh account switch/reset edge"});
            }
            if admitted {
                return json!({"session_uid":uid,"status":"refused","reason":"one native admission per recovery pass"});
            }
            let result = attempt(state, target, &record, &profile, &mut journal, &journal_path, &root, &mut runtime, false);
            let event = journal.episodes.get(&key).and_then(|episode| {
                episode.attempted.then(|| episode.native_event.clone()).flatten()
            });
            if event.is_some() || journal.episodes.get(&key).is_some_and(|episode| episode.attempted) {
                journal.save(&journal_path).ok();
                admitted = true;
                if let Some(event) = event {
                    return json!({"session_uid":uid,"status": if result.is_ok() { "submitted" } else { "uncertain" }, "receipt_id":event});
                }
                return json!({"session_uid":uid,"status":"uncertain","reason":"durable claim has no native receipt"});
            }
            json!({"session_uid":uid,"status": if result.is_err() { "uncertain" } else { "refused" },
                   "reason": if result.is_err() { "native publication outcome unknown" } else { "final safety check refused" }})
        }();
        results.push(result);
    }
    json!({"results":results,"admitted":admitted})
}

/// Read-only follow-up for `session.resume_many`. It binds engine evidence to
/// the durable attempt fence and deadline; an older no-turn field or another
/// session's turn cannot settle this request.
pub(crate) fn status_many(
    state: &Arc<Mutex<crate::state::DaemonState>>,
    uids: &[String],
) -> Value {
    let _journal_gate = journal_gate().lock().unwrap_or_else(|p| p.into_inner());
    let (journal_path, root) = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(base) = st.daemon_sessions_path.as_ref() else {
            return json!({"results": uids.iter().map(|uid| json!({"session_uid":uid,"status":"uncertain","reason":"recovery journal unavailable"})).collect::<Vec<_>>()});
        };
        (base.with_file_name("daemon-claude-account-recovery.json"), st.messaging_root.clone())
    };
    let journal = match Journal::load(&journal_path) {
        Ok(journal) => journal,
        Err(_) => return json!({"results": uids.iter().map(|uid| json!({"session_uid":uid,"status":"uncertain","reason":"journal unreadable"})).collect::<Vec<_>>()})
    };
    let now = crate::agent_state::unix_now();
    let mut results = Vec::with_capacity(uids.len());
    for uid in uids {
        let Some(episode) = journal.episodes.values()
            .filter(|e| &e.uid == uid && e.fence.is_some())
            .max_by(|a, b| {
                a.fence.as_ref().unwrap().admitted_at
                    .partial_cmp(&b.fence.as_ref().unwrap().admitted_at)
                    .unwrap_or(std::cmp::Ordering::Equal)
            }) else {
            results.push(json!({"session_uid":uid,"status":"refused","reason":"no selected recovery attempt"}));
            continue;
        };
        let fence = episode.fence.as_ref().unwrap();
        let (identity_ok, current) = {
            let st = state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(session) = st.sessions.get(uid) {
                let current = crate::agent_state::current(session);
                (attempt_identity_matches(fence, session.pid, session.generation, session.holder_incarnation), Some(current))
            } else { (false, None) }
        };
        let Some(current) = current else {
            results.push(json!({"session_uid":uid,"status":"uncertain","reason":"source or incarnation changed"}));
            continue;
        };
        if !identity_ok {
            results.push(json!({"session_uid":uid,"status":"uncertain","reason":"source or incarnation changed"}));
            continue;
        }
        let event = episode.native_event.as_ref()
            .and_then(|id| crate::notifications::get(&root, uid, id).ok().flatten());
        let event_observed = episode.native_event.as_ref().zip(event.as_ref())
            .is_some_and(|(id, event)| native_event_observed(event, uid, id));
        let mut before = current.clone();
        before.turn_seq = fence.turn_seq_before;
        before.engine_turn_started_at = fence.engine_started_before;
        let outcome = resume_outcome(fence, &before, &current, event_observed, now);
        results.push(json!({"session_uid":uid,"status":outcome,"delivery_status":event.as_ref().and_then(|v| v["status"].as_str()),
            "receipt_id":episode.native_event,"deadline_at":fence.deadline_at,
            "resend_allowed":false}));
    }
    json!({"results":results})
}

fn pass(state: &Arc<Mutex<crate::state::DaemonState>>, observation: &mut AccountObservation) -> io::Result<()> {
    let _journal_gate = journal_gate().lock().unwrap_or_else(|p| p.into_inner());
    let (journal_path, root, enabled, candidates) = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(base) = st.daemon_sessions_path.as_ref() else { return Ok(()); };
        let enabled = st.config.claude_limit_recovery && !st.restarting && !st.draining
            && crate::notifications::recovery_enabled(&st.messaging_root);
        (base.with_file_name("daemon-claude-account-recovery.json"), st.messaging_root.clone(),
            enabled, if enabled { targets(&st) } else { Vec::new() })
    };
    let mut journal = observation.read_journal(&journal_path)?;
    let quarantine_cutoff = match std::fs::read(journal_path.with_extension("quarantined")) {
        Ok(bytes) => Some(serde_json::from_slice::<Value>(&bytes)?.get("at").and_then(Value::as_i64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid quarantine timestamp"))?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    refresh_native_receipts(&mut journal, &journal_path, &root)?;
    flush_digests(&mut journal, &journal_path, &root)?;
    if !enabled {
        stage_digests(&mut journal, &journal_path, BTreeMap::new(), false)?;
        flush_digests(&mut journal, &journal_path, &root)?;
        observation.cache_journal(&journal_path, journal); return Ok(());
    }
    let Some(profile) = profile_path() else { observation.cache_journal(&journal_path, journal); return Ok(()); };
    let account = observation.fingerprint(&profile).ok();
    let observed_at = chrono::Utc::now().timestamp();
    // Only a successfully read, changed account identity can indicate a switch.
    let switched = journal.last_account.as_deref().zip(account.as_deref()).is_some_and(|(a, b)| a != b);
    let account_changed = account.is_some() && journal.last_account != account;
    let mut could_not_check: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut admitted_this_pass = false;
    for target in &candidates {
        let record = target.path.as_deref().map(|path| observation.limit(path, &target.native_id));
        let record = match record {
            Some(Ok(Some(record))) => record,
            Some(Ok(None)) => continue,
            Some(Err(_)) | None => {
                if switched {
                    if let Some(manager) = &target.manager {
                        could_not_check.entry(manager.clone()).or_default().push(format!("{} ({})", target.label, target.uid));
                    } else { eprintln!("cm-daemon: Claude account recovery {}: could not check transcript", target.uid); }
                }
                continue;
            }
        };
        if quarantine_cutoff.is_some_and(|at| record.at <= at) { continue; }
        if let (Some(path), Some(cwd)) = (&target.path, &target.fallback_cwd) {
            if !fallback_cwd_matches(path, &record, cwd).unwrap_or(false) {
                if switched {
                    if let Some(manager) = &target.manager {
                        could_not_check.entry(manager.clone()).or_default().push(format!("{} ({})", target.label, target.uid));
                    }
                }
                continue;
            }
        }
        let key = format!("{}:{}", target.uid, record.id);
        let new = !journal.episodes.contains_key(&key);
        let matching_profile = process_uses_profile(target.pid, &profile).unwrap_or(false);
        let target_account = if matching_profile { account.as_deref() } else { None };
        let baseline = baseline_for_record(observation, target_account, record.at);
        let episode = journal.observe(&target.uid, &record, baseline);
        let metadata_changed = episode.manager != target.manager || episode.label != target.label;
        if new || metadata_changed { episode.manager = target.manager.clone(); episode.label = target.label.clone(); journal.save(&journal_path)?; }
        let armed = journal.episodes[&key].armed(target_account, chrono::Utc::now().timestamp());
        if switched && !matching_profile {
            if let Some(manager) = &target.manager {
                could_not_check.entry(manager.clone()).or_default().push(format!("{} ({})", target.label, target.uid));
            }
        }
        if !armed { continue; }
        if journal.episodes[&key].deferred {
            journal.episodes.get_mut(&key).unwrap().start_new_edge();
            journal.refresh_pending();
            journal.save(&journal_path)?;
        }
        if target.manager.is_none() {
            let episode = journal.episodes.get_mut(&key).unwrap();
            if !episode.unmanaged_logged {
                eprintln!("cm-daemon: Claude account recovery {}: unmanaged session requires operator resume", target.uid);
                episode.unmanaged_logged = true;
                journal.save(&journal_path)?;
            }
            continue;
        }
        if let (Some(path), Some(cwd)) = (&target.path, &target.fallback_cwd) {
            // The normal presence reader needs the binding before it can
            // classify the error. Its next tick will supply the safe edge.
            if !bind_fallback(state, target, &record, path, cwd).unwrap_or(false) && switched {
                if let Some(manager) = &target.manager {
                    could_not_check.entry(manager.clone()).or_default().push(format!("{} ({})", target.label, target.uid));
                }
            }
            continue;
        }
        // Still observe later failures and preserve their pre-switch baseline.
        if admitted_this_pass {
            let episode = journal.episodes.get_mut(&key).unwrap();
            let changed = note_transient_refusal(episode, target_account, crate::agent_state::unix_now());
            if episode.outcome.is_some() { journal.unstaged = true; }
            if changed { journal.refresh_pending(); journal.save(&journal_path)?; }
            continue;
        }
        let result = attempt(state, target, &record, &profile, &mut journal, &journal_path, &root, observation, true);
        let episode = journal.episodes.get_mut(&key).unwrap();
        // A durable pre-effect claim counts even if publication or a partial
        // PTY write fails: the outcome may be uncertain and consumes this pass.
        let admitted = episode.attempted;
        if episode.attempted {
            episode.digest = None;
            episode.outcome = match (&episode.native_event, result) {
                (Some(_), Ok(true)) => None,
                (Some(_), Ok(false)) => Some("not resumed: final safety check changed; no event published".into()),
                (Some(_), Err(_)) => Some("native publication outcome unknown; no automatic retry".into()),
                (None, Ok(true)) => Some("resume input written; turn not yet confirmed".into()),
                (None, Ok(false)) => Some("not resumed: final safety check changed".into()),
                (None, Err(_)) => Some("input outcome unknown; no automatic retry".into()),
            };
            journal.unstaged = journal.episodes.values().any(notice_ready);
            journal.save(&journal_path)?;
        } else if observation.composer_busy {
            // An unsafe/busy composer or changed evidence gets one immediate
            // notice and no more attempts until a new switch or reset edge.
            episode.deferred = true;
            episode.deferred_account = target_account.map(str::to_owned);
            episode.deferred_reset_due = episode.reset_at.is_some_and(|at| chrono::Utc::now().timestamp() >= at);
            episode.outcome = Some("not resumed: composer busy/draft or safety check; resume by hand".into());
            episode.digest = None;
            journal.unstaged = true;
            if let Err(e) = result { eprintln!("cm-daemon: Claude account recovery {} not submitted: {e}", target.uid); }
            journal.save(&journal_path)?;
        } else {
            let changed = note_transient_refusal(episode, target_account, crate::agent_state::unix_now());
            if episode.outcome.is_some() { journal.unstaged = true; }
            if changed { journal.refresh_pending(); journal.save(&journal_path)?; }
        }
        // One native admission per poll gives the shared account a staggered
        // recovery stream; unvisited sessions remain eligible on the next pass.
        if admitted { admitted_this_pass = true; }
    }
    // Freeze each system notice before publishing so a crash cannot create a
    // different digest or repeat an accepted notice on the next pass.
    if let Some(account) = &account { journal.last_account = Some(account.clone()); }
    stage_digests(&mut journal, &journal_path, could_not_check, account_changed)?;
    flush_digests(&mut journal, &journal_path, &root)?;
    observation.cache_journal(&journal_path, journal);
    if let Some(account) = account { observation.account = Some(account); observation.seen_at = observed_at; }
    Ok(())
}

/// Runs independently of the agent-state ticker; filesystem and PTY I/O never
/// hold the global state lock. Processing attempts sequentially naturally
/// staggers sends (each paste/submit is serialized through its settle gap).
pub(crate) fn start(state: &Arc<Mutex<crate::state::DaemonState>>) -> io::Result<()> {
    let enabled = state.lock().unwrap_or_else(|p| p.into_inner()).config.claude_limit_recovery;
    if let Err(e) = configure(state, enabled) {
        eprintln!("cm-daemon: Claude account recovery disabled at startup: {e}");
    }
    let weak = Arc::downgrade(state);
    std::thread::Builder::new().name("cm-claude-account-recovery".into()).spawn(move || {
      let mut observation = AccountObservation::default();
      let mut switch_error = false;
      loop {
        std::thread::sleep(Duration::from_secs(2));
        let Some(state) = weak.upgrade() else { break; };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match observe_limit_switch(&state, &mut observation) {
                Ok(()) => switch_error = false,
                Err(e) => {
                    clear_limit_switch_observations(&state);
                    if !switch_error { eprintln!("cm-daemon: Claude limit account observation unavailable: {e}"); }
                    switch_error = true;
                }
            }
            pass(&state, &mut observation)
        })) {
            Ok(Ok(())) => {},
            Ok(Err(e)) => {
                eprintln!("cm-daemon: Claude account recovery unavailable: {e}");
                observation = AccountObservation::default();
                std::thread::sleep(Duration::from_secs(30));
            }
            Err(_) => {
                clear_limit_switch_observations(&state);
                eprintln!("cm-daemon: Claude account recovery panicked; retrying with fresh evidence");
                observation = AccountObservation::default();
                std::thread::sleep(Duration::from_secs(30));
            }
        }
      }
    })?;
    Ok(())
}

/// Read only a complete tail and require the filename-bound native identity.
/// A later user or assistant record invalidates the old error. Sidechain
/// records cannot authorize recovery of the foreground conversation.
pub(crate) fn latest_limit(path: &Path, native_id: &str) -> io::Result<Option<LimitRecord>> {
    if uuid::Uuid::parse_str(native_id).is_err()
        || path.file_stem().and_then(|v| v.to_str()) != Some(native_id) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "unbound Claude transcript"));
    }
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(MAX_TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(MAX_TAIL + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_TAIL || !bytes.ends_with(b"\n") {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "incomplete transcript tail"));
    }
    let bytes = if start > 0 {
        let cut = bytes.iter().position(|b| *b == b'\n').ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no complete transcript records"))?;
        &bytes[cut + 1..]
    } else { &bytes[..] };
    let mut lines: Vec<&[u8]> = bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()).collect();
    let mut later_queue_activity = false;
    while let Some(line) = lines.pop() {
        let v: Value = serde_json::from_slice(line).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid transcript record"))?;
        if v["isSidechain"] == true { continue; }
        match v["type"].as_str() {
            Some("user") => return Ok(None),
            Some("assistant") => {
                if v["sessionId"] != native_id {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "transcript session identity mismatch"));
                }
                if v["error"] != "rate_limit"
                    || v["isApiErrorMessage"] != true || v["message"]["model"] != "<synthetic>" {
                    return Ok(None);
                }
                if later_queue_activity {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "queue activity after the failure"));
                }
                let id = v["uuid"].as_str().filter(|s| uuid::Uuid::parse_str(s).is_ok())
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing limit record identity"))?;
                let at = v["timestamp"].as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| t.timestamp()).filter(|t| *t > 0)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid limit record time"))?;
                let reset_at = v["quotaLimits"]["resetsAt"].as_i64().filter(|reset| *reset >= at);
                return Ok(Some(LimitRecord { id: id.to_owned(), session_id: native_id.to_owned(), at, reset_at }));
            }
            Some("queue-operation" | "attachment") => { later_queue_activity = true; continue; },
            Some("system" | "progress" | "file-history-snapshot" | "last-prompt" | "summary") => continue,
            Some(kind) if crate::continuous::probe::is_claude_bookkeeping(kind) => continue,
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unknown transcript record")),
        }
    }
    if start > 0 { Err(io::Error::new(io::ErrorKind::InvalidData, "no boundary in bounded tail")) } else { Ok(None) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const SESSION: &str = "93686392-56ae-455c-803d-6ce59cc55e29";
    const RECORD: &str = "e3c16692-eddd-4ec9-9fd5-282de7a3de11";
    fn fixture() -> Value { json!({"type":"assistant", "sessionId":SESSION, "uuid":RECORD,
        "timestamp":"2026-10-29T14:42:20.405Z", "error":"rate_limit", "isApiErrorMessage":true,
        "message":{"model":"<synthetic>","content":[{"type":"text","text":"You've hit your 5-hour limit · resets 4pm (UTC)"}]},
        "quotaLimits":{"status":"rejected","resetsAt":1793289600,"rateLimitType":"five_hour"}}) }
    fn write(path: &Path, rows: &[Value]) { std::fs::write(path, rows.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap(); }
    #[test]
    fn exact_synthetic_failure_and_subsequent_user_controls() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join(format!("{SESSION}.jsonl"));
        write(&path, &[fixture(), json!({"type":"system","subtype":"turn_duration"})]);
        let record = latest_limit(&path, SESSION).unwrap().unwrap();
        assert_eq!(record.id, RECORD); assert_eq!(record.reset_at, Some(1793289600));
        write(&path, &[fixture(), json!({"type":"user","message":{"role":"user","content":"resume"}})]);
        assert_eq!(latest_limit(&path, SESSION).unwrap(), None);
        let mut ordinary = fixture(); ordinary["isApiErrorMessage"] = json!(false);
        write(&path, &[ordinary]); assert_eq!(latest_limit(&path, SESSION).unwrap(), None);
        write(&path, &[fixture(), json!({"type":"queue-operation","operation":"enqueue"})]);
        assert!(latest_limit(&path, SESSION).is_err());
        write(&path, &[fixture(), json!({"type":"assistant","sessionId":SESSION,"message":{"model":"claude"}})]);
        assert_eq!(latest_limit(&path, SESSION).unwrap(), None);
    }
    #[test]
    fn refuses_bad_identity_and_partial_or_unknown_history() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join(format!("{SESSION}.jsonl"));
        write(&path, &[fixture(), json!({"type":"unknown"})]); assert!(latest_limit(&path, SESSION).is_err());
        std::fs::write(&path, format!("{}", fixture())).unwrap(); assert!(latest_limit(&path, SESSION).is_err());
        write(&path, &[fixture()]); assert!(latest_limit(&path, "not-a-uuid").is_err());
        let mut other = fixture(); other["sessionId"] = json!("different"); write(&path, &[other]);
        assert!(latest_limit(&path, SESSION).is_err());
    }
    #[test]
    fn one_attempt_per_record_survives_restart_and_account_refresh() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("journal.json");
        let profile = dir.path().join("profile.json");
        std::fs::write(&profile, json!({"oauthAccount":{"accountUuid":"123e4567-e89b-12d3-a456-426614174000"},"token":"first"}).to_string()).unwrap();
        let first = account_fingerprint(&profile).unwrap();
        std::fs::write(&profile, json!({"oauthAccount":{"accountUuid":"123e4567-e89b-12d3-a456-426614174000"},"token":"refreshed"}).to_string()).unwrap();
        assert_eq!(account_fingerprint(&profile).unwrap(), first);
        let record = LimitRecord { id: RECORD.into(), session_id: SESSION.into(), at: 1000, reset_at: Some(2000) };
        let mut journal = Journal::new(); let episode = journal.observe("worker", &record, Some(&first));
        assert!(!episode.armed(Some(&first), 1999)); assert!(episode.armed(Some(&first), 2000));
        assert!(episode.armed(Some("different-account"), 1100));
        episode.attempted = true; journal.save(&path).unwrap();
        let mut restored = Journal::load(&path).unwrap();
        assert!(!restored.observe("worker", &record, Some("different-account")).armed(Some("different-account"), 3000));
        std::fs::write(&path, "{").unwrap(); assert!(Journal::load(&path).is_err());
    }
    #[test]
    fn account_fingerprint_reads_only_the_account_id() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile.json");
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let expected = format!("{:x}", Sha256::digest(uuid::Uuid::parse_str(id).unwrap().as_bytes()));
        let projects: serde_json::Map<String, Value> = (0..2000)
            .map(|i| (format!("/w/{i}"), json!({"hasTrustDialogAccepted": true, "history": vec!["x"; 8]})))
            .collect();
        std::fs::write(&profile, json!({"projects": projects, "oauthAccount": {"accountUuid": id, "emailAddress": "a@b"}}).to_string()).unwrap();
        assert_eq!(account_fingerprint(&profile).unwrap(), expected);
        for bad in [json!({}), json!({"oauthAccount": null}), json!({"oauthAccount": {"accountUuid": 7}}),
            json!({"oauthAccount": {"accountUuid": "not-a-uuid"}}), json!([1])] {
            std::fs::write(&profile, bad.to_string()).unwrap();
            assert!(account_fingerprint(&profile).is_err(), "{bad}");
        }
        std::fs::write(&profile, "{").unwrap();
        assert!(account_fingerprint(&profile).is_err());
    }
    #[test]
    fn deferred_record_waits_for_a_new_switch_or_reset_edge() {
        let record = LimitRecord { id: RECORD.into(), session_id: SESSION.into(), at: 1000, reset_at: Some(2000) };
        let mut journal = Journal::new(); let episode = journal.observe("worker", &record, Some("old"));
        assert!(episode.armed(Some("new"), 1500));
        episode.deferred = true; episode.deferred_account = Some("new".into()); episode.deferred_reset_due = false;
        assert!(!episode.armed(Some("new"), 1500));
        assert!(episode.armed(Some("next"), 1500));
        assert!(episode.armed(Some("new"), 2000));
        episode.attempted = true; assert!(!episode.armed(Some("next"), 3000));
    }
    #[test]
    fn unknown_baseline_does_not_prove_a_switch() {
        let record = LimitRecord { id: RECORD.into(), session_id: SESSION.into(), at: 1000, reset_at: None };
        let mut journal = Journal::new();
        assert!(!journal.observe("worker", &record, None).armed(Some("new-account"), 3000));
        let prior = AccountObservation { account: Some("old".into()), seen_at: 1001, ..Default::default() };
        assert_eq!(baseline_for_record(&prior, Some("new"), 1000), Some("old"));
        assert_eq!(baseline_for_record(&prior, Some("new"), 1001), Some("new"));
        assert_eq!(baseline_for_record(&prior, None, 1000), None);
    }
    #[test]
    fn unchanged_passes_reuse_parses_and_do_not_rewrite_journal() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile.json");
        std::fs::write(&profile, json!({"oauthAccount":{"accountUuid":"123e4567-e89b-12d3-a456-426614174000"}}).to_string()).unwrap();
        let transcript = dir.path().join(format!("{SESSION}.jsonl")); write(&transcript, &[fixture()]);
        let path = dir.path().join("journal.json"); Journal::new().save(&path).unwrap();
        let before = FileStamp::read(&path).unwrap();
        let mut runtime = AccountObservation::default();
        for _ in 0..20 {
            runtime.fingerprint(&profile).unwrap();
            runtime.limit(&transcript, SESSION).unwrap();
            let mut journal = runtime.read_journal(&path).unwrap();
            stage_digests(&mut journal, &path, BTreeMap::new(), false).unwrap();
            runtime.cache_journal(&path, journal);
        }
        assert_eq!((runtime.profile_reads, runtime.tail_reads, runtime.journal_reads), (1, 1, 1));
        assert!(before == FileStamp::read(&path).unwrap(), "idle pass rewrote the journal");
        write(&transcript, &[fixture(), json!({"type":"user"})]);
        assert_eq!(runtime.limit(&transcript, SESSION).unwrap(), None);
        assert_eq!(runtime.tail_reads, 2);
    }
    #[test]
    fn notice_batch_combines_attempts_and_unknowns_and_survives_restart() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("journal.json");
        let record = LimitRecord { id: RECORD.into(), session_id: SESSION.into(), at: 1000, reset_at: Some(2000) };
        let mut journal = Journal::new(); let episode = journal.observe("worker", &record, Some("a"));
        episode.manager = Some("manager".into()); episode.label = "Worker".into();
        episode.attempted = true; episode.outcome = Some("resume submitted".into());
        let unchecked = [("manager".into(), vec!["Other (other-uid)".into()])].into_iter().collect();
        stage_digests(&mut journal, &path, unchecked, false).unwrap();
        assert_eq!(journal.digests.len(), 1);
        flush_digests(&mut journal, &path, dir.path()).unwrap();
        let (events, _) = crate::notifications::snapshot(dir.path(), "manager").unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0]["text"].as_str().unwrap().contains("resume submitted"));
        assert!(events[0]["text"].as_str().unwrap().contains("could not check"));
        let mut recovered = Journal::load(&path).unwrap();
        stage_digests(&mut recovered, &path, BTreeMap::new(), false).unwrap();
        flush_digests(&mut recovered, &path, dir.path()).unwrap();
        assert_eq!(crate::notifications::snapshot(dir.path(), "manager").unwrap().0.len(), 1);
    }
    #[test]
    fn transient_refusal_retries_until_notice_bound_without_rewriting() {
        let mut journal = Journal::new();
        let record = LimitRecord { id: RECORD.into(), session_id: SESSION.into(), at: 1000, reset_at: Some(1100) };
        let episode = journal.observe("worker", &record, Some("old"));
        assert!(note_transient_refusal(episode, Some("new"), 1200.0));
        assert!(!episode.deferred && episode.outcome.is_none());
        assert!(!note_transient_refusal(episode, Some("new"), 1799.0));
        assert!(note_transient_refusal(episode, Some("new"), 1800.0));
        assert!(episode.deferred);
        assert_eq!(episode.outcome.as_deref(), Some("pending (delivery unconfirmed)"));
        assert!(!episode.armed(Some("new"), 1801));
        assert!(episode.armed(Some("another"), 1801));
        episode.start_new_edge();
        assert!(episode.queued_at.is_none());
        assert!(note_transient_refusal(episode, Some("another"), 1801.0));
        assert!(!episode.deferred && episode.outcome.is_none());
    }
    #[test]
    fn pending_native_digest_waits_for_receipt_or_ten_minutes() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("journal.json");
        let record = LimitRecord { id: RECORD.into(), session_id: SESSION.into(), at: 1000, reset_at: Some(2000) };
        let mut journal = Journal::new(); let episode = journal.observe("worker", &record, Some("a"));
        episode.manager = Some("manager".into()); episode.attempted = true;
        episode.native_event = Some("native-id".into()); episode.queued_at = Some(crate::agent_state::unix_now());
        journal.refresh_pending();
        stage_digests(&mut journal, &path, [("manager".into(), vec!["unbound".into()])].into_iter().collect(), false).unwrap();
        assert!(journal.digests.is_empty());
        journal.episodes.values_mut().next().unwrap().queued_at = Some(crate::agent_state::unix_now() - 601.0);
        journal.refresh_pending();
        stage_digests(&mut journal, &path, BTreeMap::new(), false).unwrap();
        let digest = journal.digests.values().next().unwrap();
        assert!(digest.text.contains("pending (delivery unconfirmed)"));
        assert!(digest.text.contains("unbound: could not check"));
    }
    #[test]
    fn unclaimed_v2_digest_suggests_reconnect_without_republishing() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("journal.json");
        let record = LimitRecord { id: RECORD.into(), session_id: SESSION.into(), at: 1000, reset_at: None };
        let mut journal = Journal::new(); let episode = journal.observe("worker", &record, Some("a"));
        episode.manager = Some("manager".into()); episode.attempted = true;
        episode.native_event = Some("v2-id".into()); episode.queued_at = Some(crate::agent_state::unix_now() - 601.0);
        journal.refresh_pending();
        let mut event = crate::notifications::publish(dir.path(), "worker", "v2-id", "claude-limit-recovery", "[v2] wake", "[v2]").unwrap();
        event["version"] = json!(2);
        let event_file = std::fs::read_dir(crate::notifications::directory(dir.path(), "worker")).unwrap()
            .flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "json")).unwrap();
        crate::messaging::atomic_replace(&event_file, &event).unwrap();
        refresh_native_receipts(&mut journal, &path, dir.path()).unwrap();
        stage_digests(&mut journal, &path, BTreeMap::new(), false).unwrap();
        assert!(journal.digests.values().next().unwrap().text.contains("pending (delivery unconfirmed — consumer may need MCP reconnect)"));
        assert_eq!(crate::notifications::get(dir.path(), "worker", "v2-id").unwrap().unwrap()["status"], "pending");
    }
    #[test]
    fn corrupt_journal_disables_recovery_without_blocking_agent_state_start() {
        for enabled in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("daemon-claude-account-recovery.json");
            let damaged = b"{broken journal";
            std::fs::write(&path, damaged).unwrap();
            crate::notifications::set_recovery_enabled(dir.path(), true).unwrap();
            crate::notifications::publish(dir.path(), "worker", "old-pending", "claude-limit-recovery", "[old] wake", "[old]").unwrap();
            let mut daemon = crate::state::DaemonState::new();
            daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
            daemon.messaging_root = dir.path().into();
            daemon.config.claude_limit_recovery = enabled;
            let state = Arc::new(Mutex::new(daemon));
            assert!(crate::agent_state::start(&state).is_ok());
            assert!(!crate::notifications::recovery_enabled(dir.path()));
            assert!(!path.exists());
            let saved = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.path())
                .find(|p| p.file_name().unwrap().to_string_lossy().contains(".corrupt-")).unwrap();
            assert_eq!(std::fs::read(saved).unwrap(), damaged);
            assert!(Journal::load(&path).is_err());
            assert!(configure(&state, true).is_err());
            assert!(!crate::notifications::recovery_enabled(dir.path()));
            Journal::new().save(&path).unwrap();
            configure(&state, true).unwrap();
            assert_eq!(crate::notifications::get(dir.path(), "worker", "old-pending").unwrap().unwrap()["status"], "cancelled");
        }
    }
    #[test]
    fn disable_cancels_only_pending_native_events() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("daemon-claude-account-recovery.json");
        let mut daemon = crate::state::DaemonState::new(); daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        daemon.messaging_root = dir.path().into(); let state = Arc::new(Mutex::new(daemon));
        crate::notifications::set_recovery_enabled(dir.path(), true).unwrap();
        let mut journal = Journal::new();
        for (uid, id, status) in [("one", "id-one", "pending"), ("two", "id-two", "submitted")] {
            let mut record = LimitRecord { id: RECORD.into(), session_id: SESSION.into(), at: 1000, reset_at: None };
            if uid == "two" { record.id = "123e4567-e89b-12d3-a456-426614174000".into(); }
            let episode = journal.observe(uid, &record, Some("account")); episode.attempted = true; episode.native_event = Some(id.into());
            crate::notifications::publish(dir.path(), uid, id, "claude-limit-recovery", "[x] wake", "[x]").unwrap();
            if status == "submitted" {
                let queue = crate::notifications::directory(dir.path(), uid);
                let event_file = std::fs::read_dir(queue).unwrap().flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x == "json")).unwrap();
                let mut event: Value = serde_json::from_slice(&std::fs::read(&event_file).unwrap()).unwrap();
                event["status"] = json!("submitted"); crate::messaging::atomic_replace(&event_file, &event).unwrap();
            }
        }
        journal.save(&path).unwrap(); configure(&state, false).unwrap();
        assert!(!crate::notifications::recovery_enabled(dir.path()));
        assert_eq!(crate::notifications::get(dir.path(), "one", "id-one").unwrap().unwrap()["status"], "cancelled");
        assert_eq!(crate::notifications::get(dir.path(), "two", "id-two").unwrap().unwrap()["status"], "submitted");
        configure(&state, true).unwrap();
        assert!(crate::notifications::recovery_enabled(dir.path()));
        assert_eq!(crate::notifications::get(dir.path(), "one", "id-one").unwrap().unwrap()["status"], "cancelled");
    }
    #[test]
    fn native_receipt_supersession_reaches_the_single_manager_digest() {
        let dir = tempfile::tempdir().unwrap(); let path = dir.path().join("journal.json");
        let record = LimitRecord { id: RECORD.into(), session_id: SESSION.into(), at: 1000, reset_at: None };
        let mut journal = Journal::new(); let e = journal.observe("worker", &record, Some("a"));
        e.manager = Some("manager".into()); e.attempted = true; e.native_event = Some("native-id".into());
        e.queued_at = Some(crate::agent_state::unix_now()); journal.refresh_pending();
        crate::notifications::publish(dir.path(), "worker", "native-id", "claude-limit-recovery", "[x] resume", "[x]").unwrap();
        refresh_native_receipts(&mut journal, &path, dir.path()).unwrap();
        assert!(journal.episodes.values().next().unwrap().outcome.is_none());
        crate::notifications::cancel_recovery_pending(dir.path(), "worker", "native-id", "superseded").unwrap();
        refresh_native_receipts(&mut journal, &path, dir.path()).unwrap();
        stage_digests(&mut journal, &path, BTreeMap::new(), false).unwrap();
        assert!(journal.digests.values().next().unwrap().text.contains("superseded by newer input"));
        flush_digests(&mut journal, &path, dir.path()).unwrap();
        assert_eq!(crate::notifications::snapshot(dir.path(), "manager").unwrap().0.len(), 1);
    }
    #[test]
    fn claude_composer_requires_empty_current_input_row() {
        for (row, col, expected) in [("❯ ", 3, true), ("❯ draft", 3, false), ("❯ ", 7, false)] {
            let mut screen = crate::workflow::pty_tracker::PtyModeTracker::with_size(80, 24);
            screen.feed(format!("\x1b[?25h\x1b[H{row}\x1b[1;{col}H").as_bytes(), Instant::now());
            assert_eq!(screen.claude_recovery_composer_ready(), expected, "{row} {col}");
            assert_eq!(screen.claude_recovery_composer_has_draft(), row == "❯ draft", "{row} {col}");
        }
    }
    const SWITCH_MENU: &str = "You've hit your weekly limit · resets Nov 9, 8am (UTC)\r\n\
        What do you want to do?\r\n\
        ❯ 1. Stop and wait for limit to reset\r\n\
        2. Wait here, then continue automatically at 8am\r\n\
        3. Switch to usage credits\r\n\
        Enter to confirm · Esc to cancel";

    fn switch_fixture(dir: &Path) -> (Arc<Mutex<crate::state::DaemonState>>, PathBuf, AccountObservation) {
        let profile = dir.join("profile.json");
        let mut params = crate::session::SpawnParams::new("switch-test", "worker", "/bin/sleep");
        params.args = vec!["60".into()];
        params.session_type = "claude-code".into();
        let session = crate::session::PendingSession::spawn(params).unwrap().arm_reaper(None).unwrap();
        let now = crate::agent_state::unix_now();
        session.agent_state.lock().unwrap().inputs.presence = Some(crate::agent_state::PresenceObs {
            valid: true, status: crate::agent_state::PresenceStatus::Waiting,
            observed_at: now, status_updated_at: Some(now), native_session_id: None, engine_version: None,
            waiting_for: Some("dialog open".into()), main_turn_open: None, transcript_error: None,
            transcript_end: None, transcript_evidence_path: None, wait_resolution: None,
        });
        let mut daemon = crate::state::DaemonState::new();
        daemon.config.claude_limit_recovery = false;
        daemon.config.claude_limit_menu_clear = false;
        daemon.daemon_sessions_path = Some(dir.join("daemon-sessions.json"));
        daemon.sessions.insert("switch-test".into(), session);
        let state = Arc::new(Mutex::new(daemon));
        write_switch_profile(&profile, "123e4567-e89b-12d3-a456-426614174000");
        let mut observation = AccountObservation::default();
        observe_limit_switch_profile(&state, &mut observation, &profile, |_, _| Ok(true)).unwrap();
        (state, profile, observation)
    }

    fn write_switch_profile(path: &Path, id: &str) {
        let next = path.with_extension("next");
        std::fs::write(&next, json!({"oauthAccount":{"accountUuid":id}}).to_string()).unwrap();
        std::fs::rename(next, path).unwrap();
    }

    fn draw_switch_screen(state: &Arc<Mutex<crate::state::DaemonState>>, text: &str) {
        let st = state.lock().unwrap();
        st.sessions["switch-test"].fanout.push(format!("\x1b[2J\x1b[H{text}").as_bytes());
    }

    fn switch_poll_at(state: &Arc<Mutex<crate::state::DaemonState>>, observation: &mut AccountObservation,
        profile: &Path, now: f64) {
        observe_limit_switch_profile_at(state, observation, profile, |_, _| Ok(true), Some(now)).unwrap();
    }

    fn screen_state_at(state: &Arc<Mutex<crate::state::DaemonState>>, now: f64) -> crate::agent_state::AgentState {
        let st = state.lock().unwrap();
        let result = st.sessions["switch-test"].agent_state.lock().unwrap().recompute(now);
        result
    }

    #[test]
    fn switch_waits_for_delayed_real_menu_and_clears_when_it_disappears() {
        use crate::agent_state::{Source, State};
        let dir = tempfile::tempdir().unwrap();
        let (state, profile, mut observation) = switch_fixture(dir.path());
        write_switch_profile(&profile, "123e4567-e89b-12d3-a456-426614174001");
        let switch_at = crate::agent_state::unix_now();
        switch_poll_at(&state, &mut observation, &profile, switch_at);
        let path = dir.path().join("daemon-claude-limit-account.json");
        let journal: SwitchJournal = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(!journal.candidates["switch-test"].seen, "an unavailable screen stays pending");
        assert_eq!(journal.candidates["switch-test"].switch_observed_at, Some(switch_at));
        draw_switch_screen(&state, SWITCH_MENU);
        // The menu is first observed twenty minutes after the switch.
        switch_poll_at(&state, &mut observation, &profile, switch_at + 1200.0);
        {
            let st = state.lock().unwrap();
            let mut cell = st.sessions["switch-test"].agent_state.lock().unwrap();
            assert_eq!(cell.inputs.limit_account_switch.as_ref().unwrap().at, switch_at);
            assert_ne!(cell.recompute(switch_at + 1200.0).source, Source::Screen);
        }
        switch_poll_at(&state, &mut observation, &profile, switch_at + 1799.0);
        assert_ne!(screen_state_at(&state, switch_at + 1799.0).source, Source::Screen);
        switch_poll_at(&state, &mut observation, &profile, switch_at + 1800.0);
        let due = screen_state_at(&state, switch_at + 1800.0);
        assert_eq!((due.state, due.source), (State::WaitingOnHuman, Source::Screen));
        assert_eq!(due.since, switch_at + 1800.0);
        assert_eq!(due.detail.waiting_for.as_deref(), Some("rate_limit_after_account_switch"));
        assert_ne!(screen_state_at(&state, switch_at + 1811.0).source, Source::Screen, "stale screen evidence fails safe");
        // The same unstamped clear used by the menu worker leaves no deadline,
        // even if old failure or presence data remains in the state cell.
        draw_switch_screen(&state, "❯ ");
        observe_limit_switch_profile(&state, &mut observation, &profile, |_, _| Ok(true)).unwrap();
        {
            let st = state.lock().unwrap();
            let mut cell = st.sessions["switch-test"].agent_state.lock().unwrap();
            assert!(cell.inputs.limit_account_switch.is_none());
            let now = crate::agent_state::unix_now();
            let presence = cell.inputs.presence.as_mut().unwrap();
            presence.status = crate::agent_state::PresenceStatus::Idle;
            presence.waiting_for = None;
            presence.transcript_error = Some("rate_limit".into());
            presence.transcript_end = Some(crate::agent_state::LastTurn {
                ended_at: Some(now - 1.0), status: Some(crate::agent_state::TurnStatus::Failed),
            });
            cell.inputs.latest_start = Some(now - 10.0);
            let state = cell.recompute(now + 3600.0);
            assert_eq!(state.state, State::Errored, "the old failure is not a visible menu");
            assert_ne!(state.source, Source::Screen);
        }
        let journal: SwitchJournal = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(!journal.candidates.contains_key("switch-test"));
        let _ = state.lock().unwrap().sessions.get_mut("switch-test").unwrap().kill();
    }

    #[test]
    fn first_menu_poll_after_deadline_alerts_immediately() {
        use crate::agent_state::Source;
        let dir = tempfile::tempdir().unwrap();
        let (state, profile, mut observation) = switch_fixture(dir.path());
        write_switch_profile(&profile, "123e4567-e89b-12d3-a456-426614174001");
        let switch_at = crate::agent_state::unix_now();
        switch_poll_at(&state, &mut observation, &profile, switch_at);
        draw_switch_screen(&state, SWITCH_MENU);
        switch_poll_at(&state, &mut observation, &profile, switch_at + 2000.0);
        let state_at_poll = screen_state_at(&state, switch_at + 2000.0);
        assert_eq!(state_at_poll.source, Source::Screen);
        assert_eq!(state_at_poll.since, switch_at + 1800.0);
        let _ = state.lock().unwrap().sessions.get_mut("switch-test").unwrap().kill();
    }

    #[test]
    fn busy_non_menu_resolves_switch_before_a_later_new_limit() {
        use crate::agent_state::{PresenceStatus, Source};
        let dir = tempfile::tempdir().unwrap();
        let (state, profile, mut observation) = switch_fixture(dir.path());
        {
            let st = state.lock().unwrap();
            let mut cell = st.sessions["switch-test"].agent_state.lock().unwrap();
            let presence = cell.inputs.presence.as_mut().unwrap();
            presence.status = PresenceStatus::Busy;
            presence.waiting_for = None;
            presence.main_turn_open = Some(true);
        }
        draw_switch_screen(&state, "⏺ Working on the current turn");
        write_switch_profile(&profile, "123e4567-e89b-12d3-a456-426614174001");
        let switch_at = crate::agent_state::unix_now();
        let path = dir.path().join("daemon-claude-limit-account.json");
        for elapsed in [0.0, 1000.0, 3000.0] {
            // Each sample is a successfully rendered non-menu, rather than
            // an empty/closed ring or an unavailable process profile.
            {
                let st = state.lock().unwrap();
                let session = &st.sessions["switch-test"];
                assert!(matches!(crate::claude_limit_menu::current_limit_menu(
                    &session.fanout, session.last_cols, session.last_rows), Some((false, _, _))));
            }
            switch_poll_at(&state, &mut observation, &profile, switch_at + elapsed);
            let journal: SwitchJournal = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert!(!journal.candidates.contains_key("switch-test"));
        }
        draw_switch_screen(&state, SWITCH_MENU);
        switch_poll_at(&state, &mut observation, &profile, switch_at + 3600.0);
        let agent = screen_state_at(&state, switch_at + 3600.0);
        assert_ne!(agent.source, Source::Screen);
        assert_ne!(agent.detail.waiting_for.as_deref(), Some("rate_limit_after_account_switch"));
        assert!(state.lock().unwrap().sessions["switch-test"].agent_state.lock().unwrap()
            .inputs.limit_account_switch.is_none());
        let _ = state.lock().unwrap().sessions.get_mut("switch-test").unwrap().kill();
    }

    #[test]
    fn same_version_restart_preserves_switch_deadline_but_rechecks_screen() {
        use crate::agent_state::Source;
        let dir = tempfile::tempdir().unwrap();
        let (state, profile, mut observation) = switch_fixture(dir.path());
        draw_switch_screen(&state, SWITCH_MENU);
        write_switch_profile(&profile, "123e4567-e89b-12d3-a456-426614174001");
        let switch_at = crate::agent_state::unix_now();
        switch_poll_at(&state, &mut observation, &profile, switch_at);
        switch_poll_at(&state, &mut observation, &profile, switch_at + 1700.0);
        crate::agent_state::save_checked(&state).unwrap();
        let sidecar: Value = serde_json::from_slice(&std::fs::read(dir.path().join("daemon-agent-state.json")).unwrap()).unwrap();
        assert_ne!(sidecar["sessions"]["switch-test"]["source"], "screen");
        assert!(sidecar["sessions"]["switch-test"].get("limit_account_switch").is_none());
        assert_eq!(crate::agent_state::restore(&state.lock().unwrap()).unwrap(), 1);
        {
            let st = state.lock().unwrap();
            assert!(st.sessions["switch-test"].agent_state.lock().unwrap().inputs.limit_account_switch.is_none());
        }
        assert_ne!(screen_state_at(&state, switch_at + 1799.0).source, Source::Screen);
        let mut restarted = AccountObservation::default();
        switch_poll_at(&state, &mut restarted, &profile, switch_at + 1799.0);
        assert_ne!(screen_state_at(&state, switch_at + 1799.0).source, Source::Screen);
        switch_poll_at(&state, &mut restarted, &profile, switch_at + 1800.0);
        let due = screen_state_at(&state, switch_at + 1800.0);
        assert_eq!(due.source, Source::Screen);
        assert_eq!(due.since, switch_at + 1800.0);
        let _ = state.lock().unwrap().sessions.get_mut("switch-test").unwrap().kill();
    }

    #[test]
    fn switch_after_downtime_starts_at_first_observation() {
        use crate::agent_state::Source;
        let dir = tempfile::tempdir().unwrap();
        let (state, profile, _) = switch_fixture(dir.path());
        draw_switch_screen(&state, SWITCH_MENU);
        // The profile changes while no observer is running. The next process
        // sees only the old durable baseline and the current profile.
        write_switch_profile(&profile, "123e4567-e89b-12d3-a456-426614174001");
        let observed_at = crate::agent_state::unix_now() + 3600.0;
        let mut restarted = AccountObservation::default();
        switch_poll_at(&state, &mut restarted, &profile, observed_at);
        let journal: SwitchJournal = serde_json::from_slice(&std::fs::read(dir.path().join("daemon-claude-limit-account.json")).unwrap()).unwrap();
        assert_eq!(journal.candidates["switch-test"].switch_observed_at, Some(observed_at));
        switch_poll_at(&state, &mut restarted, &profile, observed_at + 1799.0);
        assert_ne!(screen_state_at(&state, observed_at + 1799.0).source, Source::Screen);
        switch_poll_at(&state, &mut restarted, &profile, observed_at + 1800.0);
        assert_eq!(screen_state_at(&state, observed_at + 1800.0).source, Source::Screen);
        let _ = state.lock().unwrap().sessions.get_mut("switch-test").unwrap().kill();
    }

    #[test]
    fn old_journal_without_switch_time_restarts_at_next_screen_observation() {
        use crate::agent_state::Source;
        let dir = tempfile::tempdir().unwrap();
        let (state, profile, mut observation) = switch_fixture(dir.path());
        write_switch_profile(&profile, "123e4567-e89b-12d3-a456-426614174001");
        let switch_at = crate::agent_state::unix_now();
        switch_poll_at(&state, &mut observation, &profile, switch_at);
        crate::agent_state::save_checked(&state).unwrap();
        // Simulate an older brain rewriting its journal without the new field.
        let path = dir.path().join("daemon-claude-limit-account.json");
        let mut old: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        old["candidates"]["switch-test"].as_object_mut().unwrap().remove("switch_observed_at");
        std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(crate::agent_state::restore(&state.lock().unwrap()).unwrap(), 1);
        let mut restarted = AccountObservation::default();
        let reobserved_at = switch_at + 2000.0;
        assert_ne!(screen_state_at(&state, reobserved_at).source, Source::Screen);
        switch_poll_at(&state, &mut restarted, &profile, reobserved_at);
        let journal: SwitchJournal = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(journal.candidates["switch-test"].switch_observed_at, None,
            "an unavailable screen cannot start the replacement clock");
        assert_ne!(screen_state_at(&state, reobserved_at).source, Source::Screen);
        draw_switch_screen(&state, SWITCH_MENU);
        let menu_observed_at = reobserved_at + 1200.0;
        switch_poll_at(&state, &mut restarted, &profile, menu_observed_at);
        let journal: SwitchJournal = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(journal.candidates["switch-test"].switch_observed_at, Some(menu_observed_at));
        assert_ne!(screen_state_at(&state, menu_observed_at).source, Source::Screen);
        switch_poll_at(&state, &mut restarted, &profile, menu_observed_at + 1799.0);
        assert_ne!(screen_state_at(&state, menu_observed_at + 1799.0).source, Source::Screen);
        switch_poll_at(&state, &mut restarted, &profile, menu_observed_at + 1800.0);
        assert_eq!(screen_state_at(&state, menu_observed_at + 1800.0).source, Source::Screen);
        let _ = state.lock().unwrap().sessions.get_mut("switch-test").unwrap().kill();
    }

    #[test]
    fn rollback_with_closed_menu_does_not_revive_the_deadline() {
        use crate::agent_state::Source;
        let dir = tempfile::tempdir().unwrap();
        let (state, profile, mut observation) = switch_fixture(dir.path());
        draw_switch_screen(&state, SWITCH_MENU);
        write_switch_profile(&profile, "123e4567-e89b-12d3-a456-426614174001");
        observe_limit_switch_profile(&state, &mut observation, &profile, |_, _| Ok(true)).unwrap();
        crate::agent_state::save_checked(&state).unwrap();
        assert_eq!(crate::agent_state::restore(&state.lock().unwrap()).unwrap(), 1);
        draw_switch_screen(&state, "❯ ");
        observe_limit_switch_profile(&state, &mut AccountObservation::default(), &profile, |_, _| Ok(true)).unwrap();
        draw_switch_screen(&state, SWITCH_MENU);
        observe_limit_switch_profile(&state, &mut AccountObservation::default(), &profile, |_, _| Ok(true)).unwrap();
        let st = state.lock().unwrap();
        let session = &st.sessions["switch-test"];
        assert!(session.agent_state.lock().unwrap().inputs.limit_account_switch.is_none());
        assert_ne!(crate::agent_state::current(session).source, Source::Screen);
        drop(st);
        let _ = state.lock().unwrap().sessions.get_mut("switch-test").unwrap().kill();
    }
    #[test]
    fn write_guard_refuses_new_input_and_failed_commit_before_bytes() {
        let (input, writes) = crate::session::InputHandle::test_handle_capturing();
        let now = crate::agent_state::unix_now();
        let cell = input.test_agent_state();
        {
            let mut cell = cell.lock().unwrap();
            cell.inputs.presence = Some(crate::agent_state::PresenceObs {
                valid: true, status: crate::agent_state::PresenceStatus::Idle,
                observed_at: now, status_updated_at: Some(now - 1.0),
                native_session_id: Some(SESSION.into()), engine_version: Some("2.1.312".into()),
                waiting_for: None, main_turn_open: None, transcript_error: Some("rate_limit".into()),
                transcript_end: Some(crate::agent_state::LastTurn { ended_at: Some(now - 1.0), status: Some(crate::agent_state::TurnStatus::Failed) }),
                transcript_evidence_path: None, wait_resolution: None,
            });
            cell.inputs.latest_start = Some(now - 10.0);
            cell.inputs.background.complete = true;
        }
        let agent = cell.lock().unwrap().recompute(now);
        assert!(failed_boundary(&agent), "{agent:?}");
        let mut with_job = agent.clone();
        with_job.background.jobs.push(serde_json::from_value(json!({"id":"active-job","label":"active-job","kind":"shell","first_seen_at":1.0,"wakes_agent":true})).unwrap());
        assert!(failed_boundary(&with_job), "active background jobs do not erase the failed foreground");
        assert!(!same_background(&agent.background, &with_job.background));
        let captured = Instant::now();
        assert!(!input.write_claude_limit_resume(captured, agent.turn_seq, agent.last_turn.ended_at, &agent.background, b"\r", || Ok(false), || Ok(true), || true, || Ok(true)).unwrap());
        assert!(writes.lock().unwrap().is_empty());
        let captured_cell = Arc::clone(&cell);
        assert!(!input.write_claude_limit_resume(captured, agent.turn_seq, agent.last_turn.ended_at, &agent.background, b"\r", || {
            let job: crate::agent_state::Job = serde_json::from_value(json!({"id":"finished-job","label":"finished-job","kind":"shell","first_seen_at":1.0,"wakes_agent":true})).unwrap();
            captured_cell.lock().unwrap().inputs.background.jobs.push(job); Ok(true)
        }, || Ok(true), || true, || Ok(true)).unwrap());
        assert!(writes.lock().unwrap().is_empty(), "background change after commit must refuse before bytes");
        cell.lock().unwrap().inputs.background.jobs.clear();
        input.stamp_operator_input_at(Instant::now());
        assert!(!input.write_claude_limit_resume(captured, agent.turn_seq, agent.last_turn.ended_at, &agent.background, b"\r", || panic!("must not commit after human input"), || Ok(true), || true, || Ok(true)).unwrap());
        assert!(writes.lock().unwrap().is_empty());
        let (other, other_writes) = crate::session::InputHandle::test_handle_capturing();
        other.test_agent_state().lock().unwrap().inputs = cell.lock().unwrap().inputs.clone();
        let fresh = other.test_agent_state().lock().unwrap().recompute(crate::agent_state::unix_now());
        let err = other.write_claude_limit_resume(Instant::now(), fresh.turn_seq, fresh.last_turn.ended_at,
            &fresh.background, b"\r", || Ok(true), || Ok(true), || true, || Ok(false)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        let written = other_writes.lock().unwrap();
        assert_eq!(written.len(), 1, "a late completion withholds Enter after the paste");
        drop(written);
        let (resize_input, resize_writes) = crate::session::InputHandle::test_handle_capturing();
        resize_input.test_agent_state().lock().unwrap().inputs = cell.lock().unwrap().inputs.clone();
        let fresh = resize_input.test_agent_state().lock().unwrap().recompute(crate::agent_state::unix_now());
        let mut params = crate::session::SpawnParams::new("resize-test", "resize", "/bin/sleep");
        params.args = vec!["60".into()];
        let mut session = crate::session::PendingSession::spawn(params).unwrap().arm_reaper(None).unwrap();
        let fanout = Arc::clone(&session.fanout); let version = fanout.geometry_version();
        let resizer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            let before = Instant::now(); session.resize(100, 30).unwrap();
            let elapsed = before.elapsed(); let _ = session.kill(); elapsed
        });
        let err = resize_input.write_claude_limit_resume(Instant::now(), fresh.turn_seq, fresh.last_turn.ended_at,
            &fresh.background, b"\r", || Ok(true), || Ok(true), || fanout.geometry_version() == version,
            || Ok(fanout.geometry_version() == version)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(resizer.join().unwrap() < std::time::Duration::from_secs(1));
        assert_eq!(resize_writes.lock().unwrap().len(), 1, "resize during paste withholds Enter");
    }

    #[test]
    fn resume_outcome_requires_a_new_engine_edge_and_preserves_uncertainty() {
        let before = crate::agent_state::AgentState {
            state: crate::agent_state::State::Errored,
            since: 100.0,
            detail: Default::default(),
            source: crate::agent_state::Source::Presence,
            observed_at: 100.0,
            engine_version: None,
            turn_seq: 3,
            latest_start_at: Some(90.0),
            engine_turn_started_at: Some(80.0),
            last_turn: crate::agent_state::LastTurn { ended_at: Some(90.0), status: Some(crate::agent_state::TurnStatus::Failed) },
            background: Default::default(),
            stalled_since: None,
        };
        let mut after = before.clone();
        let fence = AttemptFence { pid: 1, generation: 1, incarnation: None,
            admitted_at: 100.0, deadline_at: 115.0, turn_seq_before: 3,
            engine_started_before: Some(80.0) };
        assert_eq!(resume_outcome(&fence, &before, &after, false, 100.0), "submitted");
        after.turn_seq = 4;
        after.engine_turn_started_at = Some(101.0);
        assert_eq!(resume_outcome(&fence, &before, &after, true, 101.0), "started");
        after.engine_turn_started_at = before.engine_turn_started_at;
        after.turn_seq = before.turn_seq;
        assert_eq!(resume_outcome(&fence, &before, &after, false, 116.0), "not_observed");
        after.detail.no_turn_at = None;
        after.state = crate::agent_state::State::Unknown;
        assert_eq!(resume_outcome(&fence, &before, &after, false, 101.0), "uncertain");
    }

    #[test]
    fn journal_gate_serializes_two_read_modify_write_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal.json");
        Journal::new().save(&path).unwrap();
        std::thread::scope(|scope| {
            for (uid, record_id) in [("one", "record-one"), ("two", "record-two")] {
                let path = &path;
                scope.spawn(move || {
                    let _guard = journal_gate().lock().unwrap_or_else(|p| p.into_inner());
                    let mut journal = Journal::load(path).unwrap();
                    let record = LimitRecord { id: record_id.into(), session_id: format!("session-{uid}"), at: 1000, reset_at: None };
                    journal.observe(uid, &record, None);
                    journal.save(path).unwrap();
                });
            }
        });
        let journal = Journal::load(&path).unwrap();
        assert_eq!(journal.episodes.len(), 2, "serialized updates must not erase a sibling episode");
    }

    #[test]
    fn selected_status_requires_the_matching_v2_recovery_receipt() {
        let good = json!({"version":2,"source":"claude-limit-recovery","recipient":"uid",
            "id":"event","status":"observed"});
        assert!(native_event_observed(&good, "uid", "event"));
        let wrong_source = json!({"version":2,"source":"chat","recipient":"uid",
            "id":"event","status":"observed"});
        assert!(!native_event_observed(&wrong_source, "uid", "event"));
        let wrong_recipient = json!({"version":2,"source":"claude-limit-recovery","recipient":"other",
            "id":"event","status":"observed"});
        assert!(!native_event_observed(&wrong_recipient, "uid", "event"));
        let pending = json!({"version":2,"source":"claude-limit-recovery","recipient":"uid",
            "id":"event","status":"pending"});
        assert!(!native_event_observed(&pending, "uid", "event"));
    }

    #[test]
    fn status_fence_rejects_a_rebound_source_even_when_the_uid_is_reused() {
        let fence = AttemptFence { pid: 41, generation: 7, incarnation: Some(3),
            admitted_at: 100.0, deadline_at: 115.0, turn_seq_before: 4,
            engine_started_before: None };
        assert!(attempt_identity_matches(&fence, 41, 7, Some(3)));
        assert!(!attempt_identity_matches(&fence, 41, 8, Some(3)));
        assert!(!attempt_identity_matches(&fence, 41, 7, Some(4)));
        assert!(!attempt_identity_matches(&fence, 42, 7, Some(3)));
    }
    #[test]
    fn actual_attempt_rechecks_manager_disable_and_new_user_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let uid = format!("ts-limit-test-{}", uuid::Uuid::new_v4());
        let transcript = dir.path().join(format!("{SESSION}.jsonl"));
        let profile = dir.path().join("profile.json");
        std::fs::write(&profile, json!({"oauthAccount":{"accountUuid":"123e4567-e89b-12d3-a456-426614174000"}}).to_string()).unwrap();
        let now = chrono::Utc::now().timestamp();
        let mut failure = fixture();
        failure["timestamp"] = json!(chrono::DateTime::from_timestamp(now - 120, 0).unwrap().to_rfc3339());
        failure["quotaLimits"]["resetsAt"] = json!(now - 60);
        write(&transcript, &[failure.clone(), json!({"type":"system","subtype":"turn_duration"})]);
        let record = latest_limit(&transcript, SESSION).unwrap().unwrap();
        let mut params = crate::session::SpawnParams::new(&uid, "worker", "/bin/sleep");
        params.args = vec!["60".into()]; params.session_type = "claude-code".into();
        params.workspace_id = "workspace".into(); params.managed_by_uid = Some("manager".into());
        params.transcript_path = Some(transcript.to_string_lossy().into());
        let mut session = crate::session::PendingSession::spawn(params).unwrap().arm_reaper(None).unwrap();
        let at = crate::agent_state::unix_now();
        {
            let mut cell = session.agent_state.lock().unwrap();
            cell.inputs.presence = Some(crate::agent_state::PresenceObs { valid:true,
                status:crate::agent_state::PresenceStatus::Idle, observed_at:at, status_updated_at:Some(at - 1.0),
                native_session_id:Some(SESSION.into()), engine_version:Some("2.1.312".into()),
                waiting_for:None, main_turn_open:None, transcript_error:Some("rate_limit".into()),
                transcript_end:Some(crate::agent_state::LastTurn { ended_at:Some((now - 120) as f64), status:Some(crate::agent_state::TurnStatus::Failed) }),
                transcript_evidence_path:Some(transcript.clone()), wait_resolution:None });
            cell.inputs.latest_start = Some((now - 180) as f64); cell.inputs.background.complete = true;
        }
        session.fanout.push("\x1b[>1u\x1b[?25h\x1b[HUsage limit\r\n❯ \x1b[2;3H".as_bytes());
        let mut daemon = crate::state::DaemonState::new(); daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        daemon.messaging_root = dir.path().into(); daemon.sessions.insert(uid.clone(), session);
        let state = Arc::new(Mutex::new(daemon));
        crate::notifications::set_recovery_enabled(dir.path(), true).unwrap();
        let queue = crate::notifications::directory(dir.path(), &uid);
        std::fs::create_dir_all(&queue).unwrap();
        crate::messaging::atomic_replace(&queue.join("transport.json"), &json!({"status":"degraded", "engine":"claude-code", "updated_at":crate::agent_state::unix_now(), "own_session_id":SESSION, "bound_session_id":SESSION})).unwrap();
        let target = targets(&state.lock().unwrap()).pop().expect("failed managed candidate");
        let journal_path = dir.path().join("recovery.json"); let mut journal = Journal::new();
        journal.observe(&uid, &record, None).manager = Some("manager".into()); journal.save(&journal_path).unwrap();
        let mut runtime = AccountObservation::default();
        state.lock().unwrap().config.claude_limit_recovery = false;
        assert!(!attempt(&state, &target, &record, &profile, &mut journal, &journal_path, dir.path(), &mut runtime, true).unwrap());
        assert!(!journal.episodes.values().next().unwrap().attempted);
        state.lock().unwrap().config.claude_limit_recovery = true;
        state.lock().unwrap().sessions.get_mut(&uid).unwrap().managed_by_uid = None;
        assert!(!attempt(&state, &target, &record, &profile, &mut journal, &journal_path, dir.path(), &mut runtime, true).unwrap());
        assert!(!journal.episodes.values().next().unwrap().attempted);
        state.lock().unwrap().sessions.get_mut(&uid).unwrap().managed_by_uid = Some("manager".into());
        write(&transcript, &[failure.clone(), json!({"type":"user","message":{"content":"resume"}})]);
        assert!(!attempt(&state, &target, &record, &profile, &mut journal, &journal_path, dir.path(), &mut runtime, true).unwrap());
        assert!(!journal.episodes.values().next().unwrap().attempted);
        write(&transcript, &[failure, json!({"type":"system","subtype":"turn_duration"})]);
        assert!(attempt(&state, &target, &record, &profile, &mut journal, &journal_path, dir.path(), &mut runtime, true).unwrap());
        assert!(Journal::load(&journal_path).unwrap().episodes.values().next().unwrap().attempted);
        assert!(!attempt(&state, &target, &record, &profile, &mut journal, &journal_path, dir.path(), &mut runtime, true).unwrap());
        let _ = state.lock().unwrap().sessions.get_mut(&uid).unwrap().kill();
    }
    #[test]
    fn active_background_uses_owned_native_queue_without_pty_write() {
        let dir = tempfile::tempdir().unwrap(); let uid = format!("ts-native-test-{}", uuid::Uuid::new_v4());
        let transcript = dir.path().join(format!("{SESSION}.jsonl")); let profile = dir.path().join("profile.json");
        std::fs::write(&profile, json!({"oauthAccount":{"accountUuid":"123e4567-e89b-12d3-a456-426614174000"}}).to_string()).unwrap();
        let now = chrono::Utc::now().timestamp(); let mut failure = fixture();
        failure["timestamp"] = json!(chrono::DateTime::from_timestamp(now - 120, 0).unwrap().to_rfc3339());
        failure["quotaLimits"]["resetsAt"] = json!(now - 60);
        write(&transcript, &[failure, json!({"type":"system","subtype":"turn_duration"})]);
        let record = latest_limit(&transcript, SESSION).unwrap().unwrap();
        let mut params = crate::session::SpawnParams::new(&uid, "worker", "/bin/sleep");
        params.args = vec!["60".into()]; params.session_type = "claude-code".into(); params.workspace_id = "w".into();
        params.managed_by_uid = Some("manager".into()); params.transcript_path = Some(transcript.to_string_lossy().into());
        let session = crate::session::PendingSession::spawn(params).unwrap().arm_reaper(None).unwrap();
        let at = crate::agent_state::unix_now();
        {
            let mut cell = session.agent_state.lock().unwrap();
            cell.inputs.presence = Some(crate::agent_state::PresenceObs { valid:true,
                status:crate::agent_state::PresenceStatus::Idle, observed_at:at, status_updated_at:Some(at - 1.0),
                native_session_id:Some(SESSION.into()), engine_version:Some("2.1.312".into()), waiting_for:None,
                main_turn_open:None, transcript_error:Some("rate_limit".into()),
                transcript_end:Some(crate::agent_state::LastTurn { ended_at:Some((now - 120) as f64), status:Some(crate::agent_state::TurnStatus::Failed) }),
                transcript_evidence_path:Some(transcript.clone()), wait_resolution:None });
            cell.inputs.latest_start = Some((now - 180) as f64); cell.inputs.background.complete = true;
            cell.inputs.background.jobs.push(serde_json::from_value(json!({"id":"bg","label":"bg","kind":"shell","first_seen_at":1.0,"wakes_agent":true})).unwrap());
        }
        let mut daemon = crate::state::DaemonState::new(); daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        daemon.messaging_root = dir.path().into(); daemon.sessions.insert(uid.clone(), session);
        let state = Arc::new(Mutex::new(daemon)); crate::notifications::set_recovery_enabled(dir.path(), true).unwrap();
        let queue = crate::notifications::directory(dir.path(), &uid); std::fs::create_dir_all(&queue).unwrap();
        crate::messaging::atomic_replace(&queue.join("transport.json"), &json!({"status":"ready","engine":"claude-code",
            "updated_at":crate::agent_state::unix_now(),"own_session_id":SESSION,"bound_session_id":SESSION})).unwrap();
        let target = targets(&state.lock().unwrap()).pop().expect("failed foreground with background job");
        let before = target.input.last_activity(); let journal_path = dir.path().join("journal.json");
        let mut journal = Journal::new(); journal.observe(&uid, &record, None).manager = Some("manager".into()); journal.save(&journal_path).unwrap();
        let mut runtime = AccountObservation::default();
        assert!(attempt(&state, &target, &record, &profile, &mut journal, &journal_path, dir.path(), &mut runtime, true).unwrap());
        assert_eq!(target.input.last_activity(), before, "native recovery must not write to the PTY");
        let episode = journal.episodes.values().next().unwrap(); assert!(episode.attempted && episode.native_event.is_some());
        let events = crate::notifications::snapshot(dir.path(), &uid).unwrap().0;
        assert_eq!(events.len(), 1); assert_eq!(events[0]["status"], "pending");
        assert!(!attempt(&state, &target, &record, &profile, &mut journal, &journal_path, dir.path(), &mut runtime, true).unwrap());
        assert_eq!(crate::notifications::snapshot(dir.path(), &uid).unwrap().0.len(), 1);
        let _ = state.lock().unwrap().sessions.get_mut(&uid).unwrap().kill();
    }
}
