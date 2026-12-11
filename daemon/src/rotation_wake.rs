//! Durable, per-rotation alert when queued wakes have no verified new turn.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fs, io, path::{Path, PathBuf}, sync::{Arc, Mutex}};
use crate::state::DaemonState;

const ALERT_AFTER: f64 = 15.0 * 60.0;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Watch {
    uid: String,
    from_id: String,
    #[serde(default)]
    fork_id: Option<String>,
    started_at: f64,
    manager: Option<String>,
    source_pid: i32,
    source_incarnation: Option<u64>,
    #[serde(default)]
    active: bool,
    owner_alert_id: Option<String>,
    manager_sent: bool,
    #[serde(default)]
    unobserved: BTreeMap<String, f64>,
    #[serde(default)]
    force_reason: Option<String>,
    #[serde(default)]
    reconciled: bool,
    #[serde(default)]
    scan_owner_alert_id: Option<String>,
    #[serde(default)]
    scan_owner_sent: bool,
    #[serde(default)]
    scan_manager_sent: bool,
}

fn lock() -> &'static Mutex<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    &LOCK
}
fn path(root: &Path) -> PathBuf { root.join("rotation-wake-watches.json") }
fn fallback_path(root: &Path) -> PathBuf { root.join("rotation-wake-fallback-watches.json") }
fn load(root: &Path) -> io::Result<BTreeMap<String, Watch>> {
    load_at(&path(root))
}
fn load_at(path: &Path) -> io::Result<BTreeMap<String, Watch>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    }
}
fn save(root: &Path, watches: &BTreeMap<String, Watch>) -> io::Result<()> {
    save_at(&path(root), watches)
}
fn save_at(path: &Path, watches: &BTreeMap<String, Watch>) -> io::Result<()> {
    fs::create_dir_all(path.parent().unwrap())?;
    crate::state::write_json_atomic(path, &serde_json::to_string(watches)?, true)
}

/// Called outside the daemon state lock, after a rotation is admitted and
/// before its process is stopped. A unique ID survives a daemon restart.
pub(crate) fn begin(root: &Path, uid: &str, from_id: &str, started_at: f64, manager: Option<String>, source_pid: i32, source_incarnation: Option<u64>) -> io::Result<()> {
    let _guard = lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut watches = load(root)?;
    watches.retain(|_, watch| watch.uid != uid || watch.active);
    watches.insert(uuid::Uuid::new_v4().to_string(), Watch { uid: uid.into(), from_id: from_id.into(), fork_id: None, started_at, manager, source_pid, source_incarnation, active: false, owner_alert_id: None, manager_sent: false, unobserved: BTreeMap::new(), force_reason: None, reconciled: false, scan_owner_alert_id: None, scan_owner_sent: false, scan_manager_sent: false });
    save(root, &watches)
}

pub(crate) fn activate(root: &Path, uid: &str) -> io::Result<()> {
    let _guard = lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut watches = load(root)?;
    if let Some((_, watch)) = watches.iter_mut().filter(|(_, watch)| watch.uid == uid)
        .max_by(|(_, a), (_, b)| a.started_at.total_cmp(&b.started_at)) {
        watch.active = true;
        save(root, &watches)?;
    }
    Ok(())
}

pub(crate) fn pin_fork(root: &Path, uid: &str, fork_id: &str) -> io::Result<()> {
    let _guard = lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut watches = load(root)?;
    if let Some((_, watch)) = watches.iter_mut().filter(|(_, watch)| watch.uid == uid)
        .max_by(|(_, a), (_, b)| a.started_at.total_cmp(&b.started_at)) {
        watch.fork_id = Some(fork_id.to_string());
        save(root, &watches)?;
    }
    Ok(())
}

/// Request the same deduplicated Owner/manager alert immediately, including
/// when no notice is pending. The durable flag survives a brain restart.
pub(crate) fn force_alert(state: &Arc<Mutex<DaemonState>>, root: &Path, uid: &str, reason: &str) -> io::Result<()> {
    {
        let _guard = lock().lock().unwrap_or_else(|p| p.into_inner());
        let mut watches = load(root)?;
        if let Some((_, watch)) = watches.iter_mut().filter(|(_, watch)| watch.uid == uid)
            .max_by(|(_, a), (_, b)| a.started_at.total_cmp(&b.started_at)) {
            watch.active = true;
            watch.force_reason = Some(reason.to_string());
            watch.reconciled = false;
            save(root, &watches)?;
        } else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "rotation alert watch is missing"));
        }
    }
    pass_at(state, root, &path(root), crate::control::methods::now_unix_f64())
}

/// A corrupt or unavailable primary watch must not prevent a durable retry.
/// This separate store uses the same delivery and reconciliation machinery.
pub(crate) fn force_fallback(state: &Arc<Mutex<DaemonState>>, root: &Path, uid: &str, from_id: &str, started_at: f64, manager: Option<String>, source_pid: i32, source_incarnation: Option<u64>, reason: &str) -> io::Result<()> {
    let fallback = fallback_path(root);
    {
        let _guard = lock().lock().unwrap_or_else(|p| p.into_inner());
        let mut watches = load_at(&fallback)?;
        if let Some((_, watch)) = watches.iter_mut().filter(|(_, w)| w.uid == uid).max_by(|(_, a), (_, b)| a.started_at.total_cmp(&b.started_at)) {
            watch.active = true;
            watch.force_reason = Some(reason.to_string());
            watch.reconciled = false;
        } else {
            watches.insert(uuid::Uuid::new_v4().to_string(), Watch { uid: uid.into(), from_id: from_id.into(), fork_id: None, started_at, manager, source_pid, source_incarnation, active: true, owner_alert_id: None, manager_sent: false, unobserved: BTreeMap::new(), force_reason: Some(reason.into()), reconciled: false, scan_owner_alert_id: None, scan_owner_sent: false, scan_manager_sent: false });
        }
        save_at(&fallback, &watches)?;
    }
    pass_at(state, root, &fallback, crate::control::methods::now_unix_f64())
}

/// Called only after a fork or its source has been durably rebound. Keep the
/// watch until the alarm pass has withdrawn any forced Owner alerts.
pub(crate) fn reconciled(state: &Arc<Mutex<DaemonState>>, root: &Path, uid: &str) -> io::Result<()> {
    let result = {
        let _guard = lock().lock().unwrap_or_else(|p| p.into_inner());
        let mut result = Ok(());
        for store in [path(root), fallback_path(root)] {
            let update = (|| {
                let mut watches = load_at(&store)?;
                for watch in watches.values_mut().filter(|w| w.uid == uid && w.force_reason.is_some()) {
                    watch.reconciled = true;
                }
                save_at(&store, &watches)
            })();
            if let Err(e) = update { result = Err(e); }
        }
        result
    };
    let passed = pass(state, root, crate::control::methods::now_unix_f64());
    result.and(passed)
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
            if let Some(at) = event["created_at"].as_f64().filter(|t| t.is_finite() && *t > 0.0) {
                watch.unobserved.entry(id.to_string()).or_insert(at);
            }
        } else if status == "observed" || (status == "cancelled" && !retired_unobserved) {
            watch.unobserved.remove(id);
        }
    }
    (watch.unobserved.len(), watch.unobserved.values().copied().fold(f64::INFINITY, f64::min))
}

fn should_alert(started: f64, now: f64, verified_turn: bool, pending_count: usize) -> bool {
    !verified_turn && pending_count > 0 && now - started >= ALERT_AFTER
}

/// Invoked by the independent 30-second notification alarm, including for
/// sessions absent from the live registry. A channel write is not a turn.
pub(crate) fn pass(state: &Arc<Mutex<DaemonState>>, root: &Path, now: f64) -> io::Result<()> {
    let primary = pass_at(state, root, &path(root), now);
    let fallback = pass_at(state, root, &fallback_path(root), now);
    primary.and(fallback)
}

fn pass_at(state: &Arc<Mutex<DaemonState>>, root: &Path, store: &Path, now: f64) -> io::Result<()> {
    let _guard = lock().lock().unwrap_or_else(|p| p.into_inner());
    let mut watches = load_at(store)?;
    let ids: Vec<_> = watches.keys().cloned().collect();
    for id in ids {
        let Some(mut watch) = watches.get(&id).cloned() else { continue };
        if !watch.active { continue; }
        // Forced alerts do not depend on the wake census being readable.
        let (count, oldest) = if watch.force_reason.is_some() {
            (watch.unobserved.len(), watch.unobserved.values().copied().fold(f64::INFINITY, f64::min))
        } else {
            let (events, _) = match crate::notifications::snapshot_unretired_nonblocking(root, &watch.uid) {
                Ok(snapshot) => snapshot,
                Err(e) => { eprintln!("cm rotation wake alarm: {}: {e}", watch.uid); continue; }
            };
            reconcile_receipts(&mut watch, &events)
        };
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        if st.draining { return Ok(()); }
        let session = st.sessions.get(&watch.uid);
        let turn = session.map(|s| s.agent_state.lock().unwrap_or_else(|p| p.into_inner()).recompute(now));
        let replaced = session.is_some_and(|s| s.pid != watch.source_pid
            || matches!((s.holder_incarnation, watch.source_incarnation), (Some(a), Some(b)) if a != b));
        let verified = replaced && turn.as_ref().is_some_and(|t| t.engine_turn_started_at.is_some_and(|at| at >= watch.started_at)
            || t.last_turn.ended_at.is_some_and(|at| at >= watch.started_at));
        let key = format!("rotation-wake:{id}");
        if watch.reconciled {
            let mut failed = false;
            if let Some(alert_id) = &watch.owner_alert_id {
                if let Err(e) = crate::owner_attention::withdraw(&st, &key, alert_id) { eprintln!("cm rotation wake withdrawal: {e}"); failed = true; }
            }
            if let Some(alert_id) = &watch.scan_owner_alert_id {
                if let Err(e) = crate::owner_attention::withdraw(&st, &format!("{key}:scan"), alert_id) { eprintln!("cm rotation scan withdrawal: {e}"); failed = true; }
            }
            if failed { continue; }
            watch.force_reason = None;
            watch.reconciled = false;
            watch.owner_alert_id = None;
            watch.scan_owner_alert_id = None;
            watch.scan_owner_sent = false;
            watch.scan_manager_sent = false;
        }
        if verified && watch.force_reason.is_none() {
            if let Some(alert_id) = &watch.owner_alert_id {
                if let Err(e) = crate::owner_attention::withdraw(&st, &key, alert_id) { eprintln!("cm rotation wake alarm withdrawal: {e}"); }
            }
            if let Some(alert_id) = &watch.scan_owner_alert_id {
                if let Err(e) = crate::owner_attention::withdraw(&st, &format!("{key}:scan"), alert_id) { eprintln!("cm rotation scan alert withdrawal: {e}"); }
            }
            drop(st);
            watches.remove(&id);
            save_at(store, &watches)?;
            continue;
        }
        if watch.force_reason.is_none() && !should_alert(watch.started_at, now, verified, count) {
            drop(st);
            if watches.get(&id) != Some(&watch) { watches.insert(id, watch); save_at(store, &watches)?; }
            continue;
        }
        let status = crate::rotation::status(&watch.uid);
        let phase = status.as_ref().and_then(|v| v["phase"].as_str()).unwrap_or("recovering");
        let fork = status.as_ref().and_then(|v| v["to_transcript_id"].as_str()).or(watch.fork_id.as_deref()).unwrap_or("unknown");
        let binding = session.and_then(|s| s.transcript_path.as_deref()).unwrap_or("none");
        let label = session.map(|s| s.title.as_str()).unwrap_or(&watch.uid);
        let text = if let Some(reason) = &watch.force_reason {
            format!("Rotation of {label} ({}) needs attention: {reason}; {count} notice(s) pending or unobserved. Phase {phase}; source {}; fork {fork}; binding {binding}.", watch.uid, watch.from_id)
        } else {
            format!("Rotation of {label} ({}) has no verified new turn after 15 minutes; {count} notice(s) pending or unobserved (oldest {}s). Phase {phase}; source {}; fork {fork}; binding {binding}.", watch.uid, (now - oldest).max(0.0) as u64, watch.from_id)
        };
        let is_scan = watch.force_reason.as_deref().is_some_and(|reason| reason.contains("scan"));
        let mut force_update_failed = false;
        if watch.owner_alert_id.is_none() {
            let escalation = crate::owner_attention::Escalation { source: key.clone(), dedupe_key: key.clone(), urgency: crate::owner_availability::Urgency::Blocking, summary: text.clone(), session_uid: Some(watch.uid.clone()), task_id: None };
            match crate::owner_attention::escalate(&st, escalation) {
                Ok(crate::owner_attention::GateOutcome::Delivered { alert_id } | crate::owner_attention::GateOutcome::Coalesced { alert_id }) => { watch.owner_alert_id = Some(alert_id); if is_scan { watch.scan_owner_sent = true; } },
                Err(e) => eprintln!("cm rotation wake Owner alert: {e}"),
            }
        } else if watch.force_reason.is_some() {
            if let Some(alert_id) = &watch.owner_alert_id {
                match crate::owner_attention::update_system_message(&st, &key, alert_id, &text) {
                    Ok(true) => { if is_scan { watch.scan_owner_sent = true; } }
                    Ok(false) => {
                        let alert_key = if is_scan { format!("{key}:scan") } else { key.clone() };
                        let escalation = crate::owner_attention::Escalation { source: alert_key.clone(), dedupe_key: alert_key, urgency: crate::owner_availability::Urgency::Blocking, summary: text.clone(), session_uid: Some(watch.uid.clone()), task_id: None };
                        match crate::owner_attention::escalate(&st, escalation) {
                            Ok(crate::owner_attention::GateOutcome::Delivered { alert_id } | crate::owner_attention::GateOutcome::Coalesced { alert_id }) => { if is_scan { watch.scan_owner_alert_id = Some(alert_id); watch.scan_owner_sent = true; } else { watch.owner_alert_id = Some(alert_id); } }
                            Err(e) => { eprintln!("cm rotation scan Owner alert: {e}"); force_update_failed = true; }
                        }
                    }
                    Err(e) => { eprintln!("cm rotation wake Owner alert update: {e}"); force_update_failed = true; }
                }
            }
        }
        let manager = match session { Some(s) => s.managed_by_uid.clone(), None => watch.manager.clone() };
        drop(st);
        if !watch.manager_sent {
            if let Some(manager) = manager.clone().filter(|m| m != &watch.uid) {
                let marker = format!("[cm-rotation-stall {id}]");
                match crate::notifications::publish(root, &manager, &format!("rotation-wake:{id}"), "cm", &format!("{marker} {text}"), &marker) {
                    Ok(_) => { watch.manager = Some(manager); watch.manager_sent = true; if is_scan { watch.scan_manager_sent = true; } }
                    Err(e) => { watch.manager = Some(manager); force_update_failed = true; eprintln!("cm rotation wake manager alert: {e}"); },
                }
            }
        } else if watch.force_reason.is_some() {
            if let Some(manager) = manager.filter(|m| m != &watch.uid) {
                let marker = format!("[cm-rotation-stall {id}]");
                if watch.manager.as_deref() == Some(manager.as_str()) {
                    match crate::notifications::update_pending(root, &manager, &format!("rotation-wake:{id}"), Some(&format!("{marker} {text}"))) {
                        Ok(Some(event)) if event["status"] == "pending" => { if is_scan { watch.scan_manager_sent = true; } }
                        Ok(_) if is_scan && !watch.scan_manager_sent => {
                            let scan_marker = format!("[cm-rotation-scan {id}]");
                            match crate::notifications::publish(root, &manager, &format!("rotation-wake:{id}:scan"), "cm", &format!("{scan_marker} {text}"), &scan_marker) {
                                Ok(_) => watch.scan_manager_sent = true,
                                Err(e) => { eprintln!("cm rotation scan manager alert: {e}"); force_update_failed = true; }
                            }
                        }
                        Ok(_) => {}
                        Err(e) => { eprintln!("cm rotation wake manager alert update: {e}"); force_update_failed = true; }
                    }
                } else {
                    match crate::notifications::publish(root, &manager, &format!("rotation-wake:{id}"), "cm", &format!("{marker} {text}"), &marker) {
                        Ok(_) => { watch.manager = Some(manager); if is_scan { watch.scan_manager_sent = true; } },
                        Err(e) => { watch.manager_sent = false; force_update_failed = true; eprintln!("cm rotation wake reassigned manager alert: {e}"); }
                    }
                }
            }
        }
        if force_update_failed { eprintln!("cm rotation wake: forced alert update will be retried for {}", watch.uid); }
        watches.insert(id, watch);
        save_at(store, &watches)?;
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
    fn scan_limit_alert_updates_or_follows_a_delivered_cap_alert_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(root.join("daemon-sessions.json"));
        let state = Arc::new(Mutex::new(daemon));
        begin(root, "worker", "source", crate::agent_state::unix_now(), Some("manager".into()), 1, None).unwrap();
        activate(root, "worker").unwrap();
        force_alert(&state, root, "worker", "fork is still loading at the configured cap").unwrap();
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        let (key, first) = alerts.iter().next().unwrap();
        crate::owner_attention::clear_system(&state.lock().unwrap(), key, &first.id).unwrap();
        let queue = crate::notifications::directory(root, "manager");
        let event_path = std::fs::read_dir(queue).unwrap().map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "json")).unwrap();
        let mut event: Value = serde_json::from_slice(&std::fs::read(&event_path).unwrap()).unwrap();
        event["status"] = serde_json::json!("submitted");
        std::fs::write(&event_path, serde_json::to_vec(&event).unwrap()).unwrap();
        force_alert(&state, root, "worker", "fork scan stopped at its limit").unwrap();
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        assert_eq!(alerts.len(), 1);
        assert!(alerts.values().next().unwrap().message.contains("scan stopped"));
        let events = crate::notifications::snapshot_strict(root, "manager").unwrap().0;
        assert_eq!(events.len(), 2, "a submitted cap notice needs one distinct scan update");
        assert!(events.iter().any(|e| e["text"].as_str().is_some_and(|s| s.contains("scan stopped"))));
        force_alert(&state, root, "worker", "fork scan stopped at its limit").unwrap();
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 1);
        assert_eq!(crate::notifications::snapshot_strict(root, "manager").unwrap().0.len(), 2, "the scan update is deduplicated");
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

    #[test]
    fn forced_alert_survives_replacement_turn_and_ack_until_reconciled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(root.join("daemon-sessions.json"));
        let mut p = crate::session::SpawnParams::new("worker", "worker", "/bin/sleep");
        p.args = vec!["60".into()];
        p.session_type = "claude-code".into();
        let session = crate::session::DaemonSession::spawn(p).unwrap();
        let pid = session.pid;
        daemon.sessions.insert("worker".into(), session);
        let state = Arc::new(Mutex::new(daemon));
        let start = crate::agent_state::unix_now();
        begin(root, "worker", "source", start, Some("manager".into()), pid - 1, None).unwrap();
        force_alert(&state, root, "worker", "fork is still loading at the configured cap").unwrap();
        let report = crate::agent_state::Report::Hook { event: crate::agent_state::HookEvent::UserPromptSubmit, payload: crate::agent_state::HookPayload::default() };
        state.lock().unwrap().sessions["worker"].agent_state.lock().unwrap().apply(report, start + 1.0).unwrap();
        pass(&state, root, start + 2.0).unwrap();
        let alerts = crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap();
        assert_eq!(alerts.len(), 1);
        assert_eq!(load(root).unwrap().len(), 1);
        let (key, alert) = alerts.iter().next().unwrap();
        crate::owner_attention::clear_system(&state.lock().unwrap(), key, &alert.id).unwrap();
        pass(&state, root, start + 3.0).unwrap();
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 1, "an acknowledged forced alert is restored while fenced");
        reconciled(&state, root, "worker").unwrap();
        assert!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().is_empty());
        assert!(load(root).unwrap().is_empty());
        if let Some(mut session) = state.lock().unwrap().sessions.remove("worker") { let _ = session.kill(); };
    }

    #[test]
    fn forced_alert_retries_failed_new_manager_publication() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(root.join("daemon-sessions.json"));
        let mut p = crate::session::SpawnParams::new("worker", "worker", "/bin/sleep");
        p.args = vec!["60".into()];
        p.session_type = "claude-code".into();
        let session = crate::session::DaemonSession::spawn(p).unwrap();
        let pid = session.pid;
        daemon.sessions.insert("worker".into(), session);
        let state = Arc::new(Mutex::new(daemon));
        begin(root, "worker", "source", crate::agent_state::unix_now(), None, pid, None).unwrap();
        force_alert(&state, root, "worker", "fork cap").unwrap();
        state.lock().unwrap().sessions.get_mut("worker").unwrap().managed_by_uid = Some("manager".into());
        let manager_dir = crate::notifications::directory(root, "manager");
        std::fs::create_dir_all(manager_dir.parent().unwrap()).unwrap();
        std::fs::write(&manager_dir, b"blocking file").unwrap();
        pass(&state, root, crate::agent_state::unix_now()).unwrap();
        let watch = load(root).unwrap().into_values().next().unwrap();
        assert_eq!(watch.manager.as_deref(), Some("manager"));
        assert!(!watch.manager_sent);
        assert!(watch.force_reason.is_some());
        std::fs::remove_file(manager_dir).unwrap();
        pass(&state, root, crate::agent_state::unix_now()).unwrap();
        assert_eq!(crate::notifications::snapshot_strict(root, "manager").unwrap().0.len(), 1);
        if let Some(mut session) = state.lock().unwrap().sessions.remove("worker") { let _ = session.kill(); };
    }

    #[test]
    fn forced_alert_bypasses_failed_notification_census() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(root.join("daemon-sessions.json"));
        let state = Arc::new(Mutex::new(daemon));
        begin(root, "worker", "source", crate::agent_state::unix_now(), Some("manager".into()), 1, None).unwrap();
        let worker_dir = crate::notifications::directory(root, "worker");
        std::fs::create_dir_all(worker_dir.parent().unwrap()).unwrap();
        std::fs::write(worker_dir, b"blocking file").unwrap();
        force_alert(&state, root, "worker", "fork scan stopped").unwrap();
        assert_eq!(crate::owner_attention::snapshot(&state.lock().unwrap()).unwrap().len(), 1);
        assert_eq!(crate::notifications::snapshot_strict(root, "manager").unwrap().0.len(), 1);
    }

    #[test]
    fn alert_uses_the_current_manager_after_reassignment() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(root.join("daemon-sessions.json"));
        let mut p = crate::session::SpawnParams::new("worker", "worker", "/bin/sleep");
        p.args = vec!["60".into()];
        p.session_type = "claude-code".into();
        let mut session = crate::session::DaemonSession::spawn(p).unwrap();
        session.managed_by_uid = Some("new-manager".into());
        let source_pid = session.pid;
        daemon.sessions.insert("worker".into(), session);
        let state = Arc::new(Mutex::new(daemon));
        let start = crate::agent_state::unix_now();
        begin(root, "worker", "source", start, Some("old-manager".into()), source_pid, None).unwrap();
        activate(root, "worker").unwrap();
        crate::notifications::publish(root, "worker", "pending", "chat", "[notice] notice", "[notice]").unwrap();
        pass(&state, root, start + 901.0).unwrap();
        assert_eq!(crate::notifications::snapshot_strict(root, "new-manager").unwrap().0.len(), 1);
        assert!(crate::notifications::snapshot_strict(root, "old-manager").unwrap().0.is_empty());
        state.lock().unwrap().sessions.get_mut("worker").unwrap().managed_by_uid = Some("later-manager".into());
        force_alert(&state, root, "worker", "fork scan stopped at its limit").unwrap();
        assert_eq!(crate::notifications::snapshot_strict(root, "later-manager").unwrap().0.len(), 1);
        assert_eq!(crate::notifications::snapshot_strict(root, "new-manager").unwrap().0.len(), 1);
        if let Some(mut session) = state.lock().unwrap().sessions.remove("worker") { let _ = session.kill(); };
    }
}
