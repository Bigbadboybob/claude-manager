//! Rotation wake alarms. Forced alerts are derived from the durable marker.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::{BTreeMap, BTreeSet}, fs, io, path::{Path, PathBuf}, sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}}};
use crate::state::DaemonState;

const ALERT_AFTER: f64 = 15.0 * 60.0;

// This watch is only for the ordinary 15-minute unobserved-wake alarm. It is
// not a source of truth for the cap or scan alarms.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Watch {
    uid: String,
    from_id: String,
    #[serde(default)] fork_id: Option<String>,
    started_at: f64,
    manager: Option<String>,
    source_pid: i32,
    source_incarnation: Option<u64>,
    #[serde(default)] active: bool,
    owner_alert_id: Option<String>,
    manager_sent: bool,
    #[serde(default)] unobserved: BTreeMap<String, f64>,
}
fn lock() -> &'static Mutex<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    &LOCK
}
fn path(root: &Path) -> PathBuf { root.join("rotation-wake-watches.json") }
fn load(root: &Path) -> io::Result<BTreeMap<String, Watch>> {
    match fs::read(path(root)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    }
}
fn save(root: &Path, watches: &BTreeMap<String, Watch>) -> io::Result<()> {
    fs::create_dir_all(root)?;
    crate::state::write_json_atomic(&path(root), &serde_json::to_string(watches)?, true)
}
pub(crate) fn begin(root: &Path, uid: &str, from_id: &str, started_at: f64, manager: Option<String>, source_pid: i32, source_incarnation: Option<u64>) -> io::Result<()> {
    let _guard = lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut watches = load(root)?;
    watches.retain(|_, watch| watch.uid != uid || watch.active);
    watches.insert(uuid::Uuid::new_v4().to_string(), Watch { uid: uid.into(), from_id: from_id.into(), fork_id: None, started_at, manager, source_pid, source_incarnation, active: false, owner_alert_id: None, manager_sent: false, unobserved: BTreeMap::new() });
    save(root, &watches)
}
pub(crate) fn activate(root: &Path, uid: &str) -> io::Result<()> {
    let _guard = lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut watches = load(root)?;
    if let Some((_, w)) = watches.iter_mut().filter(|(_, w)| w.uid == uid).max_by(|(_, a), (_, b)| a.started_at.total_cmp(&b.started_at)) { w.active = true; save(root, &watches)?; }
    Ok(())
}
pub(crate) fn pin_fork(root: &Path, uid: &str, fork_id: &str) -> io::Result<()> {
    let _guard = lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut watches = load(root)?;
    if let Some((_, w)) = watches.iter_mut().filter(|(_, w)| w.uid == uid).max_by(|(_, a), (_, b)| a.started_at.total_cmp(&b.started_at)) { w.fork_id = Some(fork_id.into()); save(root, &watches)?; }
    Ok(())
}

#[cfg(test)]
fn pending(events: &[Value]) -> (usize, f64) {
    let times: Vec<f64> = events.iter().filter(|e| matches!(e["status"].as_str(), Some("pending" | "submitting" | "submitted" | "uncertain")))
        .filter_map(|e| e["created_at"].as_f64().filter(|t| t.is_finite() && *t > 0.0)).collect();
    (times.len(), times.into_iter().fold(f64::INFINITY, f64::min))
}
fn reconcile_receipts(watch: &mut Watch, events: &[Value]) -> (usize, f64) {
    for event in events {
        let Some(id) = event["id"].as_str().filter(|id| !id.is_empty()) else { continue };
        let status = event["status"].as_str().unwrap_or("");
        let retired_unobserved = status == "cancelled" && matches!(event["retired"].as_str(), Some("marker_missing" | "stale_receipt"));
        if matches!(status, "pending" | "submitting" | "submitted" | "uncertain") || retired_unobserved {
            if let Some(at) = event["created_at"].as_f64().filter(|t| t.is_finite() && *t > 0.0) { watch.unobserved.entry(id.into()).or_insert(at); }
        } else if status == "observed" || (status == "cancelled" && !retired_unobserved) { watch.unobserved.remove(id); }
    }
    (watch.unobserved.len(), watch.unobserved.values().copied().fold(f64::INFINITY, f64::min))
}
fn should_alert(started: f64, now: f64, verified_turn: bool, pending_count: usize) -> bool {
    !verified_turn && pending_count > 0 && now - started >= ALERT_AFTER
}

/// A single opportunistic pass, also called on a separate thread at a cap or
/// scan transition. The atomic guard never waits for another pass. It prevents
/// an old snapshot publishing after a resolved marker has been removed.
struct PassCoalescer { running: AtomicBool, generation: AtomicU64 }
impl PassCoalescer {
    const fn new() -> Self { Self { running: AtomicBool::new(false), generation: AtomicU64::new(0) } }
    fn run(&self, mut pass: impl FnMut()) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        if self.running.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() { return; }
        struct Guard<'a>(&'a AtomicBool);
        impl Drop for Guard<'_> { fn drop(&mut self) { self.0.store(false, Ordering::Release); } }
        loop {
            let generation = self.generation.load(Ordering::Acquire);
            { let _guard = Guard(&self.running); pass(); }
            if self.generation.load(Ordering::Acquire) == generation { return; }
            if self.running.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() { return; }
        }
    }
}
pub(crate) fn forced_pass(state: &Arc<Mutex<DaemonState>>) {
    static COALESCER: PassCoalescer = PassCoalescer::new();
    COALESCER.run(|| { if let Err(e) = forced_pass_inner(state) { eprintln!("cm rotation forced alert pass: {e}"); } });
}

fn forced_pass_inner(state: &Arc<Mutex<DaemonState>>) -> io::Result<()> {
    let (root, markers, managers) = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        let root = st.messaging_root.clone();
        let markers = crate::rotation::alert_markers(&st, crate::control::methods::now_unix_f64())?;
        let managers: BTreeMap<String, Option<String>> = markers.keys().map(|uid| {
            (uid.clone(), st.sessions.get(uid).map(|s| s.managed_by_uid.clone()).unwrap_or_else(|| markers[uid]["alert_manager"].as_str().map(str::to_owned)))
        }).collect();
        (root, markers, managers)
    };
    let mut desired = BTreeSet::new();
    let mut resolved = Vec::new();
    for (uid, marker) in &markers {
        if marker["alert_cap"] != true { continue; }
        let Some(started) = marker["rotation_started"].as_f64().filter(|v| v.is_finite()) else { return Err(io::Error::other("rotation alert start missing")); };
        let cap = format!("rotation-cap:{uid}:{started:.6}");
        let scan = format!("rotation-scan:{uid}:{started:.6}");
        if marker["alert_resolved"] == true { resolved.push((uid.clone(), started, cap, scan)); continue; }
        desired.insert(cap.clone());
        if marker["alert_scan"] == true { desired.insert(scan.clone()); }
        let fork = marker["alert_fork_id"].as_str().unwrap_or("unknown");
        let cap_text = format!("[{cap}] Rotation of {uid}, started {started:.6}, remains fenced after a loading cap or scan stop. Fork {fork}; inspect and reconcile the rotation.");
        let scan_text = format!("[{scan}] Rotation of {uid}, started {started:.6}, remains fenced after its fork scan stopped (byte limit {}, record limit {}). Fork {fork}; inspect and reconcile the rotation.", marker["alert_scan_bytes"].as_u64().unwrap_or(0), marker["alert_scan_line"].as_u64().unwrap_or(0));
        let owner_cap = ensure_owner(state, uid, &cap, &cap_text);
        let manager = managers.get(uid).and_then(|m| m.as_deref()).filter(|m| *m != uid);
        let manager_cap = match manager {
            Some(manager) => crate::notifications::ensure_level_nonblocking(&root, manager, &cap, &cap_text, &format!("[{cap}]")).map(|_| ()),
            None => Ok(()),
        };
        if let Err(e) = &owner_cap { eprintln!("cm rotation cap Owner alert: {e}"); }
        if let Err(e) = &manager_cap { eprintln!("cm rotation cap manager alert: {e}"); }
        if manager_cap.is_ok() {
            if let Err(e) = crate::notifications::retract_level_except_nonblocking(&root, &cap, manager) { eprintln!("cm rotation old manager cap retraction: {e}"); }
        }
        if marker["alert_scan"] == true && owner_cap.is_ok() && manager_cap.is_ok() {
            if let Err(e) = ensure_owner(state, uid, &scan, &scan_text) { eprintln!("cm rotation scan Owner alert: {e}"); }
            let manager_scan = match manager {
                Some(manager) => crate::notifications::ensure_level_nonblocking(&root, manager, &scan, &scan_text, &format!("[{scan}]")).map(|_| ()),
                None => Ok(()),
            };
            if let Err(e) = &manager_scan { eprintln!("cm rotation scan manager alert: {e}"); }
            if manager_scan.is_ok() {
                if let Err(e) = crate::notifications::retract_level_except_nonblocking(&root, &scan, manager) { eprintln!("cm rotation old manager scan retraction: {e}"); }
            }
        }
    }
    // Also sweep alerts whose marker disappeared, including notices addressed
    // to an earlier manager. Queue locks are always attempted nonblocking.
    let mut known = crate::notifications::rotation_level_ids(&root)?;
    {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        for key in crate::owner_attention::snapshot(&st).map_err(io::Error::other)?.keys() {
            if key.starts_with("rotation-cap:") || key.starts_with("rotation-scan:") { known.insert(key.clone()); }
        }
    }
    for (_, _, cap, scan) in &resolved { known.insert(cap.clone()); known.insert(scan.clone()); }
    let mut failed = BTreeSet::new();
    for id in known.difference(&desired) {
        let owner = {
            let st = state.lock().unwrap_or_else(|p| p.into_inner());
            crate::owner_attention::withdraw(&st, id, id).map(|_| ()).map_err(io::Error::other)
        };
        let manager = crate::notifications::retract_level_nonblocking(&root, id);
        if let Err(e) = owner.and(manager) { eprintln!("cm rotation alert retraction {id}: {e}"); failed.insert(id.clone()); }
    }
    for (uid, started, cap, scan) in resolved {
        if !failed.contains(&cap) && !failed.contains(&scan) {
            let st = state.lock().unwrap_or_else(|p| p.into_inner());
            crate::rotation::remove_resolved_marker(&st, &uid, started)?;
        }
    }
    Ok(())
}
fn ensure_owner(state: &Arc<Mutex<DaemonState>>, uid: &str, id: &str, text: &str) -> io::Result<()> {
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    crate::owner_attention::escalate_with_id(&st, crate::owner_attention::Escalation { source: id.into(), dedupe_key: id.into(), urgency: crate::owner_availability::Urgency::Blocking, summary: text.into(), session_uid: Some(uid.into()), task_id: None }, id.into()).map(|_| ()).map_err(io::Error::other)
}

/// The legacy unobserved-wake alarm remains separate. Snapshot its watch under
/// the mutex, then do all queue I/O outside it; merge only an unchanged watch.
pub(crate) fn pass(state: &Arc<Mutex<DaemonState>>, root: &Path, now: f64) -> io::Result<()> {
    forced_pass(state);
    let watches = { let _g = lock().lock().unwrap_or_else(|p| p.into_inner()); load(root)? };
    for (id, original) in watches {
        if !original.active { continue; }
        let mut watch = original.clone();
        let (events, _) = match crate::notifications::snapshot_unretired_nonblocking(root, &watch.uid) { Ok(v) => v, Err(e) => { eprintln!("cm rotation wake census: {e}"); continue; } };
        let (count, oldest) = reconcile_receipts(&mut watch, &events);
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if st.draining { return Ok(()); }
        let session = st.sessions.get(&watch.uid);
        let turn = session.map(|s| s.agent_state.lock().unwrap_or_else(|p| p.into_inner()).recompute(now));
        let replaced = session.is_some_and(|s| s.pid != watch.source_pid || matches!((s.holder_incarnation, watch.source_incarnation), (Some(a), Some(b)) if a != b));
        let verified = replaced && turn.as_ref().is_some_and(|t| t.engine_turn_started_at.is_some_and(|at| at >= watch.started_at) || t.last_turn.ended_at.is_some_and(|at| at >= watch.started_at));
        let key = format!("rotation-wake:{id}");
        if verified {
            if let Some(alert_id) = &watch.owner_alert_id { if let Err(e) = crate::owner_attention::withdraw(&st, &key, alert_id) { eprintln!("cm rotation wake withdrawal: {e}"); continue; } }
            drop(st);
            let _g = lock().lock().unwrap_or_else(|p| p.into_inner());
            let mut current = load(root)?;
            if current.get(&id) == Some(&original) { current.remove(&id); save(root, &current)?; }
            continue;
        }
        if should_alert(watch.started_at, now, verified, count) {
            let status = crate::rotation::status(&watch.uid);
            let phase = status.as_ref().and_then(|v| v["phase"].as_str()).unwrap_or("recovering");
            let fork = status.as_ref().and_then(|v| v["to_transcript_id"].as_str()).or(watch.fork_id.as_deref()).unwrap_or("unknown");
            let binding = session.and_then(|s| s.transcript_path.as_deref()).unwrap_or("none");
            let label = session.map(|s| s.title.as_str()).unwrap_or(&watch.uid);
            let text = format!("Rotation of {label} ({}) has no verified new turn after 15 minutes; {count} notice(s) pending or unobserved (oldest {}s). Phase {phase}; source {}; fork {fork}; binding {binding}.", watch.uid, (now - oldest).max(0.0) as u64, watch.from_id);
            if watch.owner_alert_id.is_none() {
                let e = crate::owner_attention::Escalation { source: key.clone(), dedupe_key: key.clone(), urgency: crate::owner_availability::Urgency::Blocking, summary: text.clone(), session_uid: Some(watch.uid.clone()), task_id: None };
                match crate::owner_attention::escalate(&st, e) { Ok(crate::owner_attention::GateOutcome::Delivered { alert_id } | crate::owner_attention::GateOutcome::Coalesced { alert_id }) => watch.owner_alert_id = Some(alert_id), Err(e) => eprintln!("cm rotation wake Owner alert: {e}") }
            }
            let manager = match session { Some(s) => s.managed_by_uid.clone(), None => watch.manager.clone() };
            drop(st);
            if !watch.manager_sent {
                if let Some(manager) = manager.filter(|m| m != &watch.uid) {
                    let marker = format!("[cm-rotation-stall {id}]");
                    match crate::notifications::publish_nonblocking(root, &manager, &key, "cm", &format!("{marker} {text}"), &marker) {
                        Ok(_) => { watch.manager = Some(manager); watch.manager_sent = true; }, Err(e) => eprintln!("cm rotation wake manager alert: {e}"),
                    }
                }
            }
        } else { drop(st); }
        if watch != original {
            let _g = lock().lock().unwrap_or_else(|p| p.into_inner());
            let mut current = load(root)?;
            if current.get(&id) == Some(&original) { current.insert(id, watch); save(root, &current)?; }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pending_rotation_wakes_alert_at_fifteen_minutes_until_a_verified_turn() {
        let events = vec![serde_json::json!({"status":"pending", "created_at":101.0}), serde_json::json!({"status":"uncertain", "created_at":102.0}), serde_json::json!({"status":"submitted", "created_at":103.0}), serde_json::json!({"status":"observed", "created_at":104.0})];
        assert_eq!(pending(&events), (3, 101.0));
        assert!(!should_alert(100.0, 999.0, false, 3));
        assert!(should_alert(100.0, 1000.0, false, 3));
        assert!(!should_alert(100.0, 1000.0, true, 3));
        assert!(!should_alert(100.0, 1000.0, false, 0));
    }

    #[test]
    fn retirement_is_not_observation_of_an_uncertain_notice() {
        let dir = tempfile::tempdir().unwrap();
        begin(dir.path(), "worker", "source", 100.0, None, 1, None).unwrap();
        let mut watch = load(dir.path()).unwrap().into_values().next().unwrap();
        let uncertain = serde_json::json!({"id":"wake-1","status":"uncertain","created_at":101.0});
        assert_eq!(reconcile_receipts(&mut watch, &[uncertain]), (1, 101.0));
        let retired = serde_json::json!({"id":"wake-1","status":"cancelled","retired":"marker_missing","created_at":101.0});
        assert_eq!(reconcile_receipts(&mut watch, &[retired]), (1, 101.0));
        assert_eq!(reconcile_receipts(&mut watch, &[]), (1, 101.0));
        let observed = serde_json::json!({"id":"wake-1","status":"observed","created_at":101.0});
        assert_eq!(reconcile_receipts(&mut watch, &[observed]).0, 0);
    }

    #[test]
    fn alert_reaches_owner_and_manager_once_across_passes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(root.join("daemon-sessions.json"));
        let state = Arc::new(Mutex::new(daemon));
        let start = crate::agent_state::unix_now();
        begin(root, "worker", "source", start, Some("manager".into()), 1, None).unwrap();
        activate(root, "worker").unwrap();
        pin_fork(root, "worker", "fork-1").unwrap();
        crate::notifications::publish(root, "worker", "pending", "chat", "[notice] notice", "[notice]").unwrap();
        pass(&state, root, start + 899.0).unwrap();
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        pass(&state, root, start + 901.0).unwrap();
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        assert_eq!(alerts.len(), 1);
        let first = alerts.values().next().unwrap().clone();
        assert!(first.message.contains("no verified new turn"));
        assert!(first.message.contains("fork fork-1"));
        let manager_events = crate::notifications::snapshot_strict(root, "manager").unwrap().0;
        assert_eq!(manager_events.len(), 1);
        // Acknowledging Owner does not create another alert in this rotation.
        let (key, _) = alerts.iter().next().unwrap();
        crate::owner_attention::clear_system(&state.lock().unwrap(), key, &first.id).unwrap();
        pass(&state, root, start + 1200.0).unwrap();
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        assert_eq!(crate::notifications::snapshot_strict(root, "manager").unwrap().0.len(), 1);
    }

    #[test]
    fn only_a_turn_from_the_replacement_clears_the_watch() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(root.join("daemon-sessions.json"));
        let make_session = || {
            let mut p = crate::session::SpawnParams::new("worker", "worker", "/bin/sleep");
            p.args = vec!["60".into()];
            p.session_type = "claude-code".into();
            crate::session::DaemonSession::spawn(p).unwrap()
        };
        let source = make_session();
        let source_pid = source.pid;
        daemon.sessions.insert("worker".into(), source);
        let state = Arc::new(Mutex::new(daemon));
        let start = crate::agent_state::unix_now();
        begin(root, "worker", "source", start, Some("manager".into()), source_pid, None).unwrap();
        activate(root, "worker").unwrap();
        crate::notifications::publish(root, "worker", "pending", "chat", "[notice] notice", "[notice]").unwrap();
        let report_stop = |s: &crate::session::DaemonSession| {
            let report = crate::agent_state::Report::Hook { event: crate::agent_state::HookEvent::Stop, payload: crate::agent_state::HookPayload::default() };
            s.agent_state.lock().unwrap().apply(report, start + 901.0).unwrap();
        };
        report_stop(&state.lock().unwrap().sessions["worker"]);
        pass(&state, root, start + 902.0).unwrap();
        assert_eq!(load(root).unwrap().len(), 1, "the old process cannot clear the handover watch");
        let mut old = state.lock().unwrap().sessions.remove("worker").unwrap();
        let _ = old.kill();
        let replacement = make_session();
        assert_ne!(replacement.pid, source_pid);
        report_stop(&replacement);
        state.lock().unwrap().sessions.insert("worker".into(), replacement);
        pass(&state, root, start + 903.0).unwrap();
        assert!(load(root).unwrap().is_empty(), "a verified replacement turn clears the watch");
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        if let Some(mut session) = state.lock().unwrap().sessions.remove("worker") { let _ = session.kill(); };
    }

    fn forced_fixture(scan: bool) -> (tempfile::TempDir, Arc<Mutex<DaemonState>>) {
        let dir = tempfile::tempdir().unwrap();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        daemon.messaging_root = dir.path().join("messaging");
        let marker = serde_json::json!({"worker": {"rotation_started": 123.0, "alert_cap": true, "alert_scan": scan, "alert_fork_id": "fork-1", "alert_manager": "manager", "alert_scan_bytes": 268435456, "alert_scan_line": 16777216}});
        fs::write(dir.path().join("rotations-inflight.json"), marker.to_string()).unwrap();
        (dir, Arc::new(Mutex::new(daemon)))
    }

    #[test]
    fn rotation_alert_resend_after_publish_before_save_is_idempotent() {
        let (_dir, state) = forced_fixture(true);
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        let before = crate::notifications::snapshot_strict(&root, "manager").unwrap().0;
        assert_eq!(before.len(), 2);
        forced_pass_inner(&state).unwrap();
        let after = crate::notifications::snapshot_strict(&root, "manager").unwrap().0;
        assert_eq!(before, after, "resend after a crash must use identical IDs and payloads");
        let cap = "rotation-cap:worker:123.000000";
        let cap_event = after.iter().find(|v| v["id"] == cap).unwrap();
        crate::notifications::update_pending(&root, "manager", cap, None).unwrap();
        forced_pass_inner(&state).unwrap();
        let restored = crate::notifications::get(&root, "manager", cap).unwrap().unwrap();
        assert_eq!(restored["status"], "pending", "an acknowledged manager notice is redelivered while fenced");
        assert_eq!(restored["text"], cap_event["text"]);
        assert_eq!(crate::notifications::ensure_level_nonblocking(&root, "manager", cap, "changed", "changed").unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(cap_event["text"].as_str().unwrap().contains("fork-1"));
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        assert_eq!(alerts.len(), 2);
        assert_eq!(alerts[cap].id, cap);
        crate::owner_attention::clear_system(&state.lock().unwrap(), cap, cap).unwrap();
        forced_pass_inner(&state).unwrap();
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().contains_key(cap), "an acknowledgement while fenced is re-alerted");
    }

    #[test]
    fn rotation_alert_reconcile_retracts_owner_and_manager() {
        let (_dir, state) = forced_fixture(true);
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        let cap = "rotation-cap:worker:123.000000";
        let event = crate::notifications::get(&root, "manager", cap).unwrap().unwrap();
        crate::notifications::ensure_level_nonblocking(&root, "old-manager", cap, event["text"].as_str().unwrap(), event["marker"].as_str().unwrap()).unwrap();
        crate::rotation::inflight_remove(&state.lock().unwrap(), "worker");
        forced_pass_inner(&state).unwrap();
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        for uid in ["manager", "old-manager"] {
            assert!(crate::notifications::snapshot_strict(&root, uid).unwrap().0.iter().all(|e| e["status"] == "cancelled"));
        }
        assert!(!crate::rotation::inflight_path(&state.lock().unwrap()).unwrap().exists());
    }

    #[test]
    fn rotation_alert_crash_after_resolution_keeps_marker_until_cleanup() {
        let (dir, state) = forced_fixture(true);
        forced_pass_inner(&state).unwrap();
        crate::rotation::inflight_remove(&state.lock().unwrap(), "worker");
        let marker: Value = serde_json::from_slice(&fs::read(dir.path().join("rotations-inflight.json")).unwrap()).unwrap();
        assert_eq!(marker["worker"]["alert_resolved"], true);
        assert!(!crate::rotation::inflight_uids(&state.lock().unwrap()).contains("worker"));
        let mut restarted = DaemonState::new();
        restarted.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        restarted.messaging_root = dir.path().join("messaging");
        let restarted = Arc::new(Mutex::new(restarted));
        forced_pass_inner(&restarted).unwrap();
        assert!(!dir.path().join("rotations-inflight.json").exists());
        assert!(crate::owner_attention::snapshot(&restarted.lock().unwrap()).unwrap().is_empty());
        assert!(crate::notifications::snapshot_strict(&dir.path().join("messaging"), "manager").unwrap().0.iter().all(|e| e["status"] == "cancelled"));
    }

    #[test]
    fn rotation_alert_corrupt_legacy_watch_does_not_strand_forced_alert() {
        let (_dir, state) = forced_fixture(true);
        let root = state.lock().unwrap().messaging_root.clone();
        fs::create_dir_all(&root).unwrap();
        fs::write(path(&root), b"invalid json").unwrap();
        assert!(pass(&state, &root, 999.0).is_err());
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 2);
        crate::rotation::inflight_remove(&state.lock().unwrap(), "worker");
        assert!(pass(&state, &root, 999.0).is_err());
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        assert!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.iter().all(|e| e["status"] == "cancelled"));
    }

    #[test]
    fn rotation_alert_overdue_loading_is_promoted_from_marker() {
        let (dir, state) = forced_fixture(false);
        let file = dir.path().join("rotations-inflight.json");
        let mut marker: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        marker["worker"]["alert_cap"] = serde_json::json!(false);
        marker["worker"]["alert_loading"] = serde_json::json!(true);
        marker["worker"]["alert_deadline"] = serde_json::json!(1.0);
        fs::write(&file, marker.to_string()).unwrap();
        forced_pass_inner(&state).unwrap();
        let marker: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(marker["worker"]["alert_cap"], true);
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 1);
    }

    #[test]
    fn rotation_alert_cleanup_retries_a_busy_manager_queue() {
        use std::os::fd::AsRawFd;
        let (dir, state) = forced_fixture(true);
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        let queue = crate::notifications::directory(&root, "manager");
        let lock = fs::OpenOptions::new().read(true).write(true).open(queue.join("queue.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        crate::rotation::inflight_remove(&state.lock().unwrap(), "worker");
        let started = std::time::Instant::now();
        forced_pass_inner(&state).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert!(dir.path().join("rotations-inflight.json").exists());
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN); }
        forced_pass_inner(&state).unwrap();
        assert!(!dir.path().join("rotations-inflight.json").exists());
        assert!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.iter().all(|e| e["status"] == "cancelled"));
    }

    #[test]
    fn rotation_alert_delivery_retries_a_busy_manager_queue() {
        use std::os::fd::AsRawFd;
        let (_dir, state) = forced_fixture(true);
        let root = state.lock().unwrap().messaging_root.clone();
        let queue = crate::notifications::directory(&root, "manager");
        fs::create_dir_all(&queue).unwrap();
        let lock = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(queue.join("queue.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let worker_state = Arc::clone(&state);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || { tx.send(forced_pass_inner(&worker_state)).unwrap(); });
        let completed = rx.recv_timeout(std::time::Duration::from_millis(750));
        let before_unlock = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN); }
        worker.join().unwrap();
        assert!(completed.is_ok(), "delivery waited for the manager queue lock");
        assert_eq!(before_unlock.len(), 1, "scan must wait until the cap reaches the manager");
        assert!(before_unlock.contains_key("rotation-cap:worker:123.000000"));
        forced_pass_inner(&state).unwrap();
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 2);
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 2);
    }

    #[test]
    fn rotation_alert_orphaned_notice_is_retracted() {
        let (dir, state) = forced_fixture(true);
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 2);
        assert!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.iter().all(|e| e["status"] == "pending"));
        fs::remove_file(dir.path().join("rotations-inflight.json")).unwrap();
        forced_pass_inner(&state).unwrap();
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        assert!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.iter().all(|e| e["status"] == "cancelled"));
    }

    #[test]
    fn rotation_alert_manager_reassignment_retracts_old_pending_notices() {
        let (_dir, state) = forced_fixture(true);
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        let mut p = crate::session::SpawnParams::new("worker", "worker", "/bin/sleep");
        p.args = vec!["60".into()];
        p.session_type = "claude-code".into();
        let mut session = crate::session::DaemonSession::spawn(p).unwrap();
        session.managed_by_uid = Some("new-manager".into());
        state.lock().unwrap().sessions.insert("worker".into(), session);
        forced_pass_inner(&state).unwrap();
        assert!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.iter().all(|e| e["status"] == "cancelled"));
        let notices = crate::notifications::snapshot_strict(&root, "new-manager").unwrap().0;
        assert_eq!(notices.len(), 2);
        assert!(notices.iter().all(|e| e["status"] == "pending"));
        if let Some(mut session) = state.lock().unwrap().sessions.remove("worker") { let _ = session.kill(); };
    }

    #[test]
    fn rotation_alert_concurrent_transition_requests_another_pass() {
        use std::sync::atomic::AtomicUsize;
        let coalescer = Arc::new(PassCoalescer::new());
        let count = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let c = Arc::clone(&coalescer);
        let n = Arc::clone(&count);
        let worker = std::thread::spawn(move || c.run(|| {
            if n.fetch_add(1, Ordering::SeqCst) == 0 { started_tx.send(()).unwrap(); release_rx.recv().unwrap(); }
        }));
        started_rx.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        coalescer.run(|| panic!("concurrent pass must not run in parallel"));
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2, "the running pass must re-read state after a concurrent transition");
    }
}
