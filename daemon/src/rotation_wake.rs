//! Rotation wake alarms. Forced alerts use the marker or a pending in-memory condition.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::{BTreeMap, HashMap, HashSet}, fs, io, path::{Path, PathBuf}, sync::{Arc, Mutex, OnceLock}};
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

/// Best-effort forced alerts are retried per recipient until their successful
/// delivery is recorded on the still-inflight marker. No notification queue
/// lock is held while the daemon state lock or the watch mutex is held.
pub(crate) fn forced_pass(state: &Arc<Mutex<DaemonState>>) {
    if let Err(e) = forced_pass_inner(state) { eprintln!("cm rotation forced alert pass: {e}"); }
}

#[derive(Default)]
struct AlertMemory {
    published: Mutex<HashSet<(String, String)>>,
    manager_pin: Mutex<Option<String>>,
    manager_gate: Mutex<()>,
}
fn alert_memories() -> &'static Mutex<HashMap<(String, String), Arc<AlertMemory>>> {
    static MEMORIES: OnceLock<Mutex<HashMap<(String, String), Arc<AlertMemory>>>> = OnceLock::new();
    MEMORIES.get_or_init(|| Mutex::new(HashMap::new()))
}
// Called under the daemon state lock after the owned marker is durably gone.
// Existing delivery passes can finish with their Arc but cannot recreate an
// entry: new passes obtain their Arcs while holding that same state lock.
pub(crate) fn retire_operation(uid: &str, op_id: &str) {
    alert_memories().lock().unwrap_or_else(|p| p.into_inner()).remove(&(uid.into(), op_id.into()));
}
pub(crate) fn retire_other_operations(uid: &str, op_id: &str) {
    alert_memories().lock().unwrap_or_else(|p| p.into_inner()).retain(|(key, op), _| key != uid || op == op_id);
}
pub(crate) fn rekey_legacy_operation(uid: &str, op_id: &str) {
    let mut memories = alert_memories().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(memory) = memories.remove(&(uid.into(), String::new())) {
        memories.entry((uid.into(), op_id.into())).or_insert(memory);
    }
}
fn was_published(memory: &AlertMemory, id: &str, recipient: &str) -> bool {
    memory.published.lock().unwrap_or_else(|p| p.into_inner()).contains(&(id.into(), recipient.into()))
}
fn note_published(memory: &AlertMemory, id: &str, recipient: &str) {
    memory.published.lock().unwrap_or_else(|p| p.into_inner()).insert((id.into(), recipient.into()));
}

fn forced_pass_inner(state: &Arc<Mutex<DaemonState>>) -> io::Result<()> {
    crate::rotation::retry_pending_alerts(state);
    let (root, markers, managers, memories) = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        let mut markers = match crate::rotation::alert_markers(&st, crate::control::methods::now_unix_f64()) {
            Ok(markers) => markers,
            Err(e) => {
                eprintln!("cm rotation alert marker write failed: {e}");
                crate::rotation::inflight_path(&st).map(|p| crate::rotation::inflight_read(&p)).unwrap_or_default()
            }
        };
        crate::rotation::overlay_pending_alerts(&st, &mut markers);
        let managers: BTreeMap<String, Option<String>> = markers.keys().map(|uid| {
            (uid.clone(), st.sessions.get(uid).map(|s| s.managed_by_uid.clone()).unwrap_or_else(|| markers[uid]["alert_manager"].as_str().map(str::to_owned)))
        }).collect();
        let memories: BTreeMap<String, Arc<AlertMemory>> = markers.iter().filter(|(_, m)| m["alert_cap"] == true).map(|(uid, marker)| {
            let key = (uid.clone(), marker["op_id"].as_str().unwrap_or_default().to_string());
            let memory = alert_memories().lock().unwrap_or_else(|p| p.into_inner()).entry(key).or_default().clone();
            (uid.clone(), memory)
        }).collect();
        (st.messaging_root.clone(), markers, managers, memories)
    };
    for (uid, marker) in &markers {
        if marker["alert_cap"] != true { continue; }
        let Some(started) = marker["rotation_started"].as_f64().filter(|v| v.is_finite()) else { eprintln!("cm rotation alert for {uid}: start missing"); continue };
        let op_id = marker["op_id"].as_str().unwrap_or_default();
        let memory = &memories[uid];
        let cap = format!("rotation-cap:{uid}:{started:.6}");
        let scan = format!("rotation-scan:{uid}:{started:.6}");
        let fork = marker["alert_fork_id"].as_str().unwrap_or("unknown");
        let cap_text = format!("[{cap}] Rotation of {uid}, started {started:.6}, remains fenced after a loading cap or scan stop. Fork {fork}; inspect and reconcile the rotation.");
        let scan_text = format!("[{scan}] Rotation of {uid}, started {started:.6}, remains fenced after its fork scan stopped (byte limit {}, record limit {}). Fork {fork}; inspect and reconcile the rotation.", marker["alert_scan_bytes"].as_u64().unwrap_or(0), marker["alert_scan_line"].as_u64().unwrap_or(0));

        let owner_cap = marker["cap_alerted_owner"] == true || deliver_owner(state, memory, uid, op_id, started, &cap, &cap_text, "cap_alerted_owner");
        if marker["alert_scan"] == true && marker["scan_alerted_owner"] != true && owner_cap {
            deliver_owner(state, memory, uid, op_id, started, &scan, &scan_text, "scan_alerted_owner");
        }

        let _gate = match memory.manager_gate.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => continue,
        };
        let saved_pin = marker["alert_manager_pin"].as_str().map(str::to_owned)
            .or_else(|| memory.manager_pin.lock().unwrap_or_else(|p| p.into_inner()).clone());
        let manager = saved_pin.or_else(|| {
            if marker["cap_alerted_manager"] == true { marker["alert_manager"].as_str().map(str::to_owned) }
            else { managers.get(uid).and_then(|m| m.clone()) }
        });
        if let Some(manager) = manager.as_deref().filter(|m| *m != uid) {
            let manager_cap = marker["cap_alerted_manager"] == true || deliver_manager(state, memory, &root, uid, op_id, manager, started, &cap, &cap_text, "cap_alerted_manager");
            if marker["alert_scan"] == true && marker["scan_alerted_manager"] != true && manager_cap {
                deliver_manager(state, memory, &root, uid, op_id, manager, started, &scan, &scan_text, "scan_alerted_manager");
            }
        }
    }
    Ok(())
}

fn deliver_owner(state: &Arc<Mutex<DaemonState>>, memory: &AlertMemory, uid: &str, op_id: &str, started: f64, id: &str, text: &str, field: &str) -> bool {
    // Owner publication and its receipt are serialized with marker updates;
    // there is no notification queue flock in this critical section.
    let st = state.lock().unwrap_or_else(|p| p.into_inner());
    if was_published(memory, id, "owner") {
        let _ = crate::rotation::record_alert_delivery_locked(&st, uid, op_id, started, field, None);
        return true;
    }
    match crate::rotation::current_alert_marker(&st, uid, op_id, started) {
        Ok(Some(marker)) if marker[field] == true => return true,
        Ok(Some(_)) => {},
        Ok(None) => return false,
        Err(e) => { eprintln!("cm rotation Owner alert marker {id}: {e}"); return false; }
    }
    let escalation = crate::owner_attention::Escalation { source: id.into(), dedupe_key: id.into(), urgency: crate::owner_availability::Urgency::Blocking, summary: text.into(), session_uid: Some(uid.into()), task_id: None };
    if let Err(e) = crate::owner_attention::escalate_with_id(&st, escalation, id.into()) { eprintln!("cm rotation Owner alert {id}: {e}"); return false; }
    note_published(memory, id, "owner");
    match crate::rotation::record_alert_delivery_locked(&st, uid, op_id, started, field, None) {
        Ok(_) => true,
        Err(e) => { eprintln!("cm rotation Owner alert receipt {id}: {e}"); true }
    }
}

fn deliver_manager(state: &Arc<Mutex<DaemonState>>, memory: &AlertMemory, root: &Path, uid: &str, op_id: &str, manager: &str, started: f64, id: &str, text: &str, field: &str) -> bool {
    let pin = (field == "cap_alerted_manager").then_some(manager);
    if was_published(memory, id, manager) {
        let _ = crate::rotation::record_alert_delivery(state, uid, op_id, started, field, pin);
        return true;
    }
    {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        match crate::rotation::current_alert_marker(&st, uid, op_id, started) {
            Ok(Some(marker)) if marker[field] == true => return true,
            Ok(Some(_)) => {},
            Ok(None) => return false,
            Err(e) => { eprintln!("cm rotation manager alert marker {id}: {e}"); return false; }
        }
    }
    if let Err(e) = crate::notifications::publish_rotation_alert_nonblocking(root, manager, id, text, &format!("[{id}]")) { eprintln!("cm rotation manager alert {id}: {e}"); return false; }
    note_published(memory, id, manager);
    if field == "cap_alerted_manager" { *memory.manager_pin.lock().unwrap_or_else(|p| p.into_inner()) = Some(manager.into()); }
    match crate::rotation::record_alert_delivery(state, uid, op_id, started, field, pin) {
        Ok(_) => true,
        Err(e) => { eprintln!("cm rotation manager alert receipt {id}: {e}"); true }
    }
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

    const TEST_OP: &str = "cc390bb8-a9c9-4550-9164-4e8e903c0be1";

    fn forced_fixture(scan: bool) -> (tempfile::TempDir, Arc<Mutex<DaemonState>>) {
        alert_memories().lock().unwrap().clear();
        let dir = tempfile::tempdir().unwrap();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        daemon.messaging_root = dir.path().join("messaging");
        let marker = serde_json::json!({"worker": {"op_id": TEST_OP, "workspace_id":"ws", "worktree":"/tmp", "from_id":"old", "entry":{"uid":"worker","label":"worker","session_type":"claude-code"}, "rotation_started": 123.0, "alert_cap": true, "alert_scan": scan, "alert_fork_id": "fork-1", "alert_manager": "manager", "alert_scan_bytes": 268435456, "alert_scan_line": 16777216}});
        fs::write(dir.path().join("rotations-inflight.json"), marker.to_string()).unwrap();
        (dir, Arc::new(Mutex::new(daemon)))
    }

    fn event_path(root: &Path, uid: &str, id: &str) -> PathBuf {
        fs::read_dir(crate::notifications::directory(root, uid)).unwrap().map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "json") && fs::read(p).ok().and_then(|v| serde_json::from_slice::<Value>(&v).ok()).is_some_and(|v| v["id"] == id)).unwrap()
    }

    #[test]
    fn rotation_alert_observed_notice_is_not_rewoken() {
        let _serial = crate::rotation::test_registry_lock();
        let (dir, state) = forced_fixture(true);
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        let cap = "rotation-cap:worker:123.000000";
        let path = event_path(&root, "manager", cap);
        let mut event: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        event["status"] = serde_json::json!("observed");
        fs::write(&path, serde_json::to_vec(&event).unwrap()).unwrap();
        forced_pass_inner(&state).unwrap();
        assert_eq!(crate::notifications::get(&root, "manager", cap).unwrap().unwrap()["status"], "observed");
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 2);
        let marker: Value = serde_json::from_slice(&fs::read(dir.path().join("rotations-inflight.json")).unwrap()).unwrap();
        assert_eq!(marker["worker"]["cap_alerted_manager"], true);
    }

    #[test]
    fn rotation_alert_recorded_recipients_are_not_retried() {
        let _serial = crate::rotation::test_registry_lock();
        let (_dir, state) = forced_fixture(true);
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        let cap = "rotation-cap:worker:123.000000";
        let scan = "rotation-scan:worker:123.000000";
        fs::remove_file(event_path(&root, "manager", cap)).unwrap();
        fs::remove_file(event_path(&root, "manager", scan)).unwrap();
        crate::owner_attention::clear_system(&state.lock().unwrap(), cap, cap).unwrap();
        crate::owner_attention::clear_system(&state.lock().unwrap(), scan, scan).unwrap();
        forced_pass_inner(&state).unwrap();
        assert!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.is_empty());
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
    }

    #[test]
    fn rotation_alert_recipients_retry_independently() {
        use std::os::fd::AsRawFd;
        let _serial = crate::rotation::test_registry_lock();
        let (dir, state) = forced_fixture(true);
        let root = state.lock().unwrap().messaging_root.clone();
        let queue = crate::notifications::directory(&root, "manager");
        fs::create_dir_all(&queue).unwrap();
        let lock = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(queue.join("queue.lock")).unwrap();
        assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
        let started = std::time::Instant::now();
        forced_pass_inner(&state).unwrap();
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        let marker: Value = serde_json::from_slice(&fs::read(dir.path().join("rotations-inflight.json")).unwrap()).unwrap();
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_UN); }
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!(alerts.len(), 2, "a stuck manager queue must not suppress the Owner scan alert");
        assert_eq!(marker["worker"]["cap_alerted_owner"], true);
        assert_eq!(marker["worker"]["scan_alerted_owner"], true);
        assert_ne!(marker["worker"]["cap_alerted_manager"], true);
        forced_pass_inner(&state).unwrap();
        let notices = crate::notifications::snapshot_strict(&root, "manager").unwrap().0;
        assert_eq!(notices.len(), 2);
        let cap_at = notices.iter().find(|e| e["id"] == "rotation-cap:worker:123.000000").unwrap()["created_at"].as_f64().unwrap();
        let scan_at = notices.iter().find(|e| e["id"] == "rotation-scan:worker:123.000000").unwrap()["created_at"].as_f64().unwrap();
        assert!(cap_at <= scan_at);
    }

    #[test]
    fn rotation_alert_failed_manager_queue_retries_without_realerting_owner() {
        let _serial = crate::rotation::test_registry_lock();
        let (dir, state) = forced_fixture(true);
        let root = state.lock().unwrap().messaging_root.clone();
        let queue = crate::notifications::directory(&root, "manager");
        fs::create_dir_all(queue.parent().unwrap()).unwrap();
        fs::write(&queue, b"not a directory").unwrap();
        forced_pass_inner(&state).unwrap();
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        assert_eq!(alerts.len(), 2);
        let marker: Value = serde_json::from_slice(&fs::read(dir.path().join("rotations-inflight.json")).unwrap()).unwrap();
        assert_ne!(marker["worker"]["cap_alerted_manager"], true);
        let (key, alert) = alerts.iter().next().unwrap();
        crate::owner_attention::clear_system(&state.lock().unwrap(), key, &alert.id).unwrap();
        fs::remove_file(queue).unwrap();
        forced_pass_inner(&state).unwrap();
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 2);
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 1, "a recorded Owner alert must not be recreated");
    }

    #[test]
    fn rotation_alert_owner_failure_does_not_block_manager_scan() {
        let _serial = crate::rotation::test_registry_lock();
        let (dir, state) = forced_fixture(true);
        let root = state.lock().unwrap().messaging_root.clone();
        let owner_file = dir.path().join("owner-attention.json");
        fs::create_dir(&owner_file).unwrap();
        forced_pass_inner(&state).unwrap();
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 2);
        let marker: Value = serde_json::from_slice(&fs::read(dir.path().join("rotations-inflight.json")).unwrap()).unwrap();
        assert_eq!(marker["worker"]["scan_alerted_manager"], true);
        assert_ne!(marker["worker"]["cap_alerted_owner"], true);
        fs::remove_dir(&owner_file).unwrap();
        forced_pass_inner(&state).unwrap();
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 2);
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 2);
    }

    #[test]
    fn rotation_alert_regular_file_in_notifications_is_harmless() {
        let _serial = crate::rotation::test_registry_lock();
        let (_dir, state) = forced_fixture(false);
        let root = state.lock().unwrap().messaging_root.clone();
        fs::create_dir_all(root.join("notifications")).unwrap();
        fs::write(root.join("notifications/stall-alarms.state"), b"regular file").unwrap();
        forced_pass_inner(&state).unwrap();
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 1);
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 1);
        crate::rotation::inflight_remove(&state.lock().unwrap(), "worker", TEST_OP);
        forced_pass_inner(&state).unwrap();
        assert!(crate::rotation::inflight_uids(&state.lock().unwrap()).is_empty());
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0[0]["status"], "pending", "resolution never retracts manager notices");
        assert_eq!(fs::read(root.join("notifications/stall-alarms.state")).unwrap(), b"regular file");
    }

    #[test]
    fn rotation_alert_crash_before_receipt_resends_same_id_without_requeue() {
        let _serial = crate::rotation::test_registry_lock();
        let (dir, state) = forced_fixture(true);
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        let cap = "rotation-cap:worker:123.000000";
        let event_file = event_path(&root, "manager", cap);
        let mut event: Value = serde_json::from_slice(&fs::read(&event_file).unwrap()).unwrap();
        event["status"] = serde_json::json!("observed");
        fs::write(&event_file, serde_json::to_vec(&event).unwrap()).unwrap();
        let existing = crate::notifications::publish_rotation_alert_nonblocking(&root, "manager", cap, &format!("[{cap}] different retry text"), &format!("[{cap}]")).unwrap();
        assert_eq!(existing, event, "AlreadyExists is accepted without changing or re-queuing the notice");
        let path = dir.path().join("rotations-inflight.json");
        let mut marker: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for field in ["cap_alerted_owner", "cap_alerted_manager", "scan_alerted_owner", "scan_alerted_manager"] { marker["worker"].as_object_mut().unwrap().remove(field); }
        fs::write(&path, marker.to_string()).unwrap();
        alert_memories().lock().unwrap().clear();
        forced_pass_inner(&state).unwrap();
        assert_eq!(crate::notifications::get(&root, "manager", cap).unwrap().unwrap(), event);
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 2);
        let marker: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        for field in ["cap_alerted_owner", "cap_alerted_manager", "scan_alerted_owner", "scan_alerted_manager"] { assert_eq!(marker["worker"][field], true); }
    }

    #[test]
    fn rotation_alert_corrupt_legacy_watch_does_not_block_forced_alert() {
        let _serial = crate::rotation::test_registry_lock();
        let (_dir, state) = forced_fixture(false);
        let root = state.lock().unwrap().messaging_root.clone();
        fs::create_dir_all(&root).unwrap();
        fs::write(path(&root), b"invalid json").unwrap();
        assert!(pass(&state, &root, 999.0).is_err());
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 1);
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 1);
    }

    #[test]
    fn rotation_alert_overdue_condition_survives_marker_write_failure() {
        use std::os::unix::fs::PermissionsExt;
        let _serial = crate::rotation::test_registry_lock();
        let (dir, state) = forced_fixture(false);
        let path = dir.path().join("rotations-inflight.json");
        let mut marker: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        marker["worker"]["alert_cap"] = serde_json::json!(false);
        marker["worker"]["alert_loading"] = serde_json::json!(true);
        marker["worker"]["alert_deadline"] = serde_json::json!(1.0);
        fs::write(&path, marker.to_string()).unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        let result = crate::rotation::alert_markers(&state.lock().unwrap(), 2.0);
        let retained = crate::rotation::pending_alert_for_test("worker");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err());
        assert!(retained, "the overdue condition must survive the failed write");
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 1);
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 1);
        crate::rotation::inflight_remove(&state.lock().unwrap(), "worker", TEST_OP);
    }

    #[test]
    fn alert_from_memory_reaches_both_and_does_not_republish_after_receipt_failure() {
        use std::sync::atomic::Ordering;
        struct Reset;
        impl Drop for Reset { fn drop(&mut self) { crate::rotation::FAIL_ALERT_MARKER_WRITE.store(false, Ordering::SeqCst); } }
        let _serial = crate::rotation::test_registry_lock();
        let _reset = Reset;
        let (dir, state) = forced_fixture(true);
        let file = dir.path().join("rotations-inflight.json");
        let mut marker: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        marker["worker"]["alert_cap"] = serde_json::json!(false);
        marker["worker"]["alert_loading"] = serde_json::json!(true);
        marker["worker"]["alert_deadline"] = serde_json::json!(1.0);
        fs::write(&file, marker.to_string()).unwrap();
        crate::rotation::FAIL_ALERT_MARKER_WRITE.store(true, Ordering::SeqCst);
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        assert_eq!(alerts.len(), 2);
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 2);
        let (key, alert) = alerts.iter().next().unwrap();
        crate::owner_attention::clear_system(&state.lock().unwrap(), key, &alert.id).unwrap();
        fs::remove_file(event_path(&root, "manager", "rotation-cap:worker:123.000000")).unwrap();
        forced_pass_inner(&state).unwrap();
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 1, "an in-process receipt failure must not republish Owner alerts");
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 1, "a pruned notice is not re-published in this process");
        crate::rotation::FAIL_ALERT_MARKER_WRITE.store(false, Ordering::SeqCst);
        forced_pass_inner(&state).unwrap();
        let marker: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        for field in ["cap_alerted_owner", "cap_alerted_manager", "scan_alerted_owner", "scan_alerted_manager"] { assert_eq!(marker["worker"][field], true); }
        crate::rotation::inflight_remove(&state.lock().unwrap(), "worker", TEST_OP);
    }

    #[test]
    fn scan_notice_uses_the_manager_who_received_cap() {
        let _serial = crate::rotation::test_registry_lock();
        let (dir, state) = forced_fixture(false);
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        let file = dir.path().join("rotations-inflight.json");
        let mut marker: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(marker["worker"]["alert_manager_pin"], "manager");
        marker["worker"]["alert_scan"] = serde_json::json!(true);
        fs::write(&file, marker.to_string()).unwrap();
        let mut p = crate::session::SpawnParams::new("worker", "worker", "/bin/sleep");
        p.args = vec!["60".into()];
        p.session_type = "claude-code".into();
        let mut session = crate::session::DaemonSession::spawn(p).unwrap();
        session.managed_by_uid = Some("new-manager".into());
        state.lock().unwrap().sessions.insert("worker".into(), session);
        forced_pass_inner(&state).unwrap();
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 2);
        assert!(crate::notifications::snapshot_strict(&root, "new-manager").unwrap().0.is_empty());
        if let Some(mut session) = state.lock().unwrap().sessions.remove("worker") { let _ = session.kill(); };
    }

    #[test]
    fn manager_pin_survives_receipt_failure_in_process() {
        use std::sync::atomic::Ordering;
        struct Reset;
        impl Drop for Reset { fn drop(&mut self) { crate::rotation::FAIL_ALERT_MARKER_WRITE.store(false, Ordering::SeqCst); } }
        let _serial = crate::rotation::test_registry_lock();
        let _reset = Reset;
        let (dir, state) = forced_fixture(false);
        crate::rotation::FAIL_ALERT_MARKER_WRITE.store(true, Ordering::SeqCst);
        forced_pass_inner(&state).unwrap();
        let file = dir.path().join("rotations-inflight.json");
        let mut marker: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        marker["worker"]["alert_scan"] = serde_json::json!(true);
        fs::write(&file, marker.to_string()).unwrap();
        let mut p = crate::session::SpawnParams::new("worker", "worker", "/bin/sleep");
        p.args = vec!["60".into()];
        p.session_type = "claude-code".into();
        let mut session = crate::session::DaemonSession::spawn(p).unwrap();
        session.managed_by_uid = Some("new-manager".into());
        state.lock().unwrap().sessions.insert("worker".into(), session);
        forced_pass_inner(&state).unwrap();
        let root = state.lock().unwrap().messaging_root.clone();
        assert_eq!(crate::notifications::snapshot_strict(&root, "manager").unwrap().0.len(), 2);
        assert!(crate::notifications::snapshot_strict(&root, "new-manager").unwrap().0.is_empty());
        crate::rotation::FAIL_ALERT_MARKER_WRITE.store(false, Ordering::SeqCst);
        forced_pass_inner(&state).unwrap();
        let marker: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        assert_eq!(marker["worker"]["alert_manager_pin"], "manager");
        if let Some(mut session) = state.lock().unwrap().sessions.remove("worker") { let _ = session.kill(); };
    }

    #[test]
    fn alert_memory_retires_only_after_its_marker_is_removed() {
        use std::os::unix::fs::PermissionsExt;
        let _serial = crate::rotation::test_registry_lock();
        let (dir, state) = forced_fixture(true);
        forced_pass_inner(&state).unwrap();
        let key = ("worker".to_string(), TEST_OP.to_string());
        let retained = alert_memories().lock().unwrap().get(&key).cloned().unwrap();
        assert!(!retained.published.lock().unwrap().is_empty());
        assert_eq!(retained.manager_pin.lock().unwrap().as_deref(), Some("manager"));
        crate::rotation::inflight_remove(&state.lock().unwrap(), "worker", "different-operation");
        assert!(alert_memories().lock().unwrap().contains_key(&key), "a different worker cannot retire this operation");
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        crate::rotation::inflight_remove(&state.lock().unwrap(), "worker", TEST_OP);
        let retained_after_error = alert_memories().lock().unwrap().contains_key(&key);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(retained_after_error, "an unsuccessful marker removal must retain its alert receipts");
        crate::rotation::inflight_remove(&state.lock().unwrap(), "worker", TEST_OP);
        assert!(!alert_memories().lock().unwrap().contains_key(&key));
        note_published(&retained, "late", "manager");
        assert!(!alert_memories().lock().unwrap().contains_key(&key), "a late delivery retains only its detached Arc");
    }

    #[test]
    fn legacy_alert_memory_moves_to_recovered_operation_identity() {
        let _serial = crate::rotation::test_registry_lock();
        let (dir, state) = forced_fixture(false);
        let path = dir.path().join("rotations-inflight.json");
        let mut marker: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        marker["worker"].as_object_mut().unwrap().remove("op_id");
        fs::write(path, marker.to_string()).unwrap();
        forced_pass_inner(&state).unwrap();
        let old_key = ("worker".to_string(), "".to_string());
        let new_key = ("worker".to_string(), "recovered".to_string());
        let old = alert_memories().lock().unwrap().get(&old_key).cloned().unwrap();
        rekey_legacy_operation("worker", "recovered");
        let memories = alert_memories().lock().unwrap();
        assert!(!memories.contains_key(&old_key));
        assert!(Arc::ptr_eq(&old, &memories[&new_key]));
        drop(memories);
        retire_operation("worker", "recovered");
    }
}
