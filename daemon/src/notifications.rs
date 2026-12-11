//! Durable native agent notifications. Shared wire format/locks with
//! mcp_server/notifications.py; neither producer performs terminal I/O.
use crate::messaging::atomic_replace;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    os::fd::AsRawFd,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}
pub fn directory(root: &Path, uid: &str) -> PathBuf {
    root.join("notifications").join(digest(uid))
}
fn path(root: &Path, uid: &str, id: &str) -> PathBuf {
    directory(root, uid).join(format!("{}.json", digest(id)))
}
fn lock(root: &Path, uid: &str) -> io::Result<fs::File> {
    lock_with(root, uid, false)
}
fn lock_with(root: &Path, uid: &str, nonblocking: bool) -> io::Result<fs::File> {
    let dir = directory(root, uid);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join("queue.lock"))?;
    let flags = libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 };
    if unsafe { libc::flock(f.as_raw_fd(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(f)
}
fn read(path: &Path) -> io::Result<Option<Value>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// Alarm scans must not block on a malformed FIFO or device masquerading as a
// notice. Limit allocation too: valid notices are at most 64 KiB of text.
fn read_level(path: &Path) -> io::Result<Option<Value>> {
    use std::io::Read;
    let file = match fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 { return Err(io::Error::other("invalid rotation notice file")); }
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 { return Err(io::Error::other("oversized rotation notice file")); }
    Ok(Some(serde_json::from_slice(&bytes)?))
}

fn valid_census_event(value: &Value) -> bool {
    let id_ok = value["id"].as_str().is_some_and(|id| !id.trim().is_empty());
    let source_ok = value["source"].as_str().is_some_and(|source| !source.trim().is_empty());
    let version_ok = value["version"] == 1
        || (value["version"] == 2 && value["source"] == "claude-limit-recovery");
    let status_ok = matches!(value["status"].as_str(), Some(
        "pending" | "submitting" | "submitted" | "uncertain" | "observed" | "cancelled"));
    // If updated_at exists it is authoritative: an invalid value cannot
    // safely fall back to an older timestamp.
    let at = value.get("updated_at").unwrap_or(&value["created_at"]);
    let time_ok = at.as_f64().is_some_and(|t| t.is_finite() && t > 0.0);
    let text_ok = value["text"].as_str().is_some();
    let marker_ok = value.get("marker").is_none_or(|marker| marker.as_str().is_some());
    id_ok && source_ok && version_ok && status_ok && time_ok && text_ok && marker_ok
}
/// #24: hold `uid`'s new wakes (they stay pending) until `until` (unix
/// seconds): CM is about to restart it for a rotation or handoff, so they
/// go to the new process. Rotation/handoff notices are exempt (the
/// consumer's `Queue.HOLD_EXEMPT`). `hold` is not `*.json`, so it is never
/// read as an event.
pub fn set_hold(root: &Path, uid: &str, until: f64) -> io::Result<()> {
    let dir = directory(root, uid);
    fs::create_dir_all(&dir)?;
    let tmp = dir.join(".hold.tmp");
    fs::write(&tmp, json!({ "until": until }).to_string())?;
    fs::rename(tmp, dir.join("hold"))
}

/// Lift [`set_hold`]; the consumer then delivers what waited.
pub fn clear_hold(root: &Path, uid: &str) {
    let _ = fs::remove_file(directory(root, uid).join("hold"));
}

/// Serialize a recovery command against native event claims. An event already
/// being submitted (or ambiguously submitted after this failure) makes the
/// recovery unsafe. Keep this guard only for the short command delivery, never
/// while awaiting the relay's fork binding (its health reports use this lock).
pub(crate) fn recovery_input_guard(root: &Path, uid: &str, failed_at: f64) -> io::Result<Option<fs::File>> {
    let guard = lock(root, uid)?;
    for entry in fs::read_dir(directory(root, uid))? {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "json") || path.file_name().is_some_and(|n| n == "transport.json") { continue; }
        let Some(event) = read(&path)? else { continue; };
        let status = event["status"].as_str();
        let at = event["updated_at"].as_f64().or_else(|| event["created_at"].as_f64()).unwrap_or(f64::INFINITY);
        if status == Some("submitting")
            || (matches!(status, Some("submitted" | "uncertain")) && at >= failed_at)
        { return Ok(None); }
    }
    Ok(Some(guard))
}

/// Remove every hold under `root` (brain start: no hold outlives the brain
/// that set it). Returns how many.
pub fn clear_all_holds(root: &Path) -> usize {
    let Ok(dirs) = fs::read_dir(root.join("notifications")) else { return 0 };
    dirs.flatten().filter(|d| fs::remove_file(d.path().join("hold")).is_ok()).count()
}

/// Whether `uid`'s wakes are held right now.
pub fn held(root: &Path, uid: &str, now: f64) -> bool {
    fs::read_to_string(directory(root, uid).join("hold"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["until"].as_f64())
        .is_some_and(|until| until > now)
}

pub fn get(root: &Path, uid: &str, id: &str) -> io::Result<Option<Value>> {
    let _guard = lock(root, uid)?;
    read(&path(root, uid, id))
}
pub fn publish(
    root: &Path,
    uid: &str,
    id: &str,
    source: &str,
    text: &str,
    marker: &str,
) -> io::Result<Value> {
    validate_notice(text, marker)?;
    let _guard = lock(root, uid)?;
    publish_locked(root, uid, id, source, text, marker, None)
}

pub(crate) fn publish_nonblocking(root: &Path, uid: &str, id: &str, source: &str, text: &str, marker: &str) -> io::Result<Value> {
    validate_notice(text, marker)?;
    let _guard = lock_with(root, uid, true)?;
    publish_locked(root, uid, id, source, text, marker, None)
}

/// Level-triggered rotation alerts use immutable IDs and payloads. A notice
/// acknowledged while the condition still holds is made pending again.
/// Queue contention never blocks the alarm or the rotation worker.
pub(crate) fn ensure_level_nonblocking(root: &Path, uid: &str, id: &str, text: &str, marker: &str) -> io::Result<Value> {
    validate_notice(text, marker)?;
    let _guard = lock_with(root, uid, true)?;
    let event_path = path(root, uid, id);
    if let Some(mut event) = read_level(&event_path)? {
        if event["text"] != text || event["source"] != "cm" || event["marker"] != marker {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "notification ID content conflict"));
        }
        if matches!(event["status"].as_str(), Some("observed" | "cancelled")) {
            event["status"] = json!("pending");
            if let Some(obj) = event.as_object_mut() { obj.remove("retired"); obj.remove("cancel_reason"); }
            event["updated_at"] = json!(chrono::Utc::now().timestamp_millis() as f64 / 1000.0);
            atomic_replace(&event_path, &event)?;
        }
        return Ok(event);
    }
    publish_locked(root, uid, id, "cm", text, marker, None)
}

/// Retract pending notices for this deterministic ID, including a former
/// manager after reassignment. A busy queue causes a later retry.
pub(crate) fn retract_level_nonblocking(root: &Path, id: &str) -> io::Result<()> {
    retract_level_except_nonblocking(root, id, None)
}

pub(crate) fn retract_level_except_nonblocking(root: &Path, id: &str, keep_uid: Option<&str>) -> io::Result<()> {
    let dirs = match fs::read_dir(root.join("notifications")) {
        Ok(dirs) => dirs,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let file = format!("{}.json", digest(id));
    for dir in dirs {
        let dir = dir?;
        let event_path = dir.path().join(&file);
        let Some(event) = read_level(&event_path)? else { continue };
        if event["status"] != "pending" { continue; }
        let uid = event["recipient"].as_str().ok_or_else(|| io::Error::other("rotation alert recipient missing"))?;
        if event["id"] != id || dir.file_name() != std::ffi::OsString::from(digest(uid)) { return Err(io::Error::other("rotation alert recipient mismatch")); }
        if keep_uid == Some(uid) { continue; }
        let _guard = lock_with(root, uid, true)?;
        if let Some(mut current) = read_level(&event_path)? {
            if current["id"] != id { return Err(io::Error::other("rotation alert ID mismatch")); }
            if current["status"] == "pending" {
                current["status"] = json!("cancelled");
                current["cancel_reason"] = json!("rotation_reconciled");
                atomic_replace(&event_path, &current)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn rotation_level_ids(root: &Path) -> io::Result<std::collections::BTreeSet<String>> {
    let mut ids = std::collections::BTreeSet::new();
    let dirs = match fs::read_dir(root.join("notifications")) {
        Ok(dirs) => dirs,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ids),
        Err(e) => return Err(e),
    };
    for dir in dirs {
        let dir = dir?;
        if !dir.file_type()?.is_dir() { continue; }
        for file in fs::read_dir(dir.path())? {
            let file = file?;
            if file.path().extension().is_none_or(|x| x != "json") { continue; }
            let Ok(Some(event)) = read_level(&file.path()) else { continue };
            if event["source"] != "cm" || event["status"] != "pending" { continue; }
            if let Some(id) = event["id"].as_str().filter(|id| id.starts_with("rotation-cap:") || id.starts_with("rotation-scan:")) {
                ids.insert(id.to_string());
            }
        }
    }
    Ok(ids)
}

fn validate_notice(text: &str, marker: &str) -> io::Result<()> {
    if text.is_empty() || text.len() > 65536 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "notification must contain 1–65536 UTF-8 bytes",
        ));
    }
    // The consumer confirms delivery by finding the marker in the agent's
    // transcript; a text without it can never be observed and would sit
    // `submitted` until the stall alarm pages Owner.
    if marker.is_empty() || !text.contains(marker) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "notification text must contain its marker",
        ));
    }
    Ok(())
}

fn publish_locked(root: &Path, uid: &str, id: &str, source: &str, text: &str, marker: &str, recovery_scope: Option<&Value>) -> io::Result<Value> {
    let path = path(root, uid, id);
    if let Some(old) = read(&path)? {
        if old["text"] != text || old["source"] != source || old["marker"] != marker
            || (recovery_scope.is_some() && old["version"] != 2)
            || recovery_scope.is_some_and(|scope| old["recovery_scope"] != *scope) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "notification ID content conflict",
            ));
        }
        return Ok(old);
    }
    let mut events = Vec::new();
    for entry in fs::read_dir(directory(root, uid))? {
        let entry = entry?;
        if entry.path().extension().is_some_and(|x| x == "json")
            && entry.file_name() != "transport.json"
        {
            if let Some(value) = read(&entry.path())? {
                events.push((entry.path(), value));
            }
        }
    }
    if events.len() >= 512 {
        events.sort_by(|a, b| {
            a.1["created_at"]
                .as_f64()
                .partial_cmp(&b.1["created_at"].as_f64())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        if let Some((path, _)) = events
            .iter()
            .find(|(_, v)| matches!(v["status"].as_str(), Some("observed" | "cancelled")))
        {
            fs::remove_file(path)?;
        } else {
            return Err(io::Error::other(
                "notification queue full; inspect notification_status",
            ));
        }
    }
    let version = if recovery_scope.is_some() { 2 } else { 1 };
    let mut event = json!({"version":version,"id":id,"recipient":uid,"source":source,"text":text,"marker":marker,
        "status":"pending","created_at":chrono::Utc::now().timestamp_millis() as f64 / 1000.0});
    if let Some(scope) = recovery_scope { event["recovery_scope"] = scope.clone(); }
    if let Err(e) = atomic_replace(&path, &event) {
        // Still under the queue lock: failed publication cannot be consumed.
        let _ = fs::remove_file(&path);
        return Err(e);
    }
    Ok(event)
}

/// Admit one recovery event under the recipient queue lock. The callback
/// rechecks the failure and durably claims its attempt before publication.
pub(crate) fn publish_recovery_if(
    root: &Path, uid: &str, id: &str, text: &str, marker: &str, native_id: &str,
    failed_at: f64, now: f64, scope: &Value, commit: impl FnOnce() -> io::Result<bool>, final_check: impl FnOnce() -> bool,
) -> io::Result<Option<Value>> {
    validate_notice(text, marker)?;
    let started = std::time::Instant::now();
    let _guard = lock(root, uid)?;
    if !recovery_enabled(root) || held(root, uid, now) { return Ok(None); }
    let (events, transport) = snapshot_locked(&directory(root, uid), uid, true)?;
    if !recovery_transport_ready(transport.as_ref(), native_id, now) { return Ok(None); }
    if events.iter().any(|e| {
        let status = e["status"].as_str();
        let at = e["updated_at"].as_f64().or_else(|| e["created_at"].as_f64()).unwrap_or(f64::INFINITY);
        matches!(status, Some("pending" | "submitting"))
            || (matches!(status, Some("submitted" | "uncertain")) && at >= failed_at)
    }) { return Ok(None); }
    if !commit()? { return Ok(None); }
    // Heartbeats are written independently of the queue lock. Re-read after
    // the durable claim, then perform the in-memory boundary check last.
    let current = read(&directory(root, uid).join("transport.json"))?;
    let now = now + started.elapsed().as_secs_f64();
    if !recovery_enabled(root) || held(root, uid, now)
        || !recovery_transport_ready(current.as_ref(), native_id, now) { return Ok(None); }
    if !final_check() { return Ok(None); }
    publish_locked(root, uid, id, "claude-limit-recovery", text, marker, Some(scope)).map(Some)
}

/// Claim and publish a Codex recovery notice under the same queue lock used
/// by native consumers. A crash after `commit` is deliberately ambiguous.
pub(crate) fn publish_codex_recovery_if(
    root: &Path, uid: &str, id: &str, text: &str, marker: &str,
    failed_at: f64, scope: &Value, parked: bool,
    commit: impl FnOnce() -> io::Result<bool>, final_check: impl FnOnce() -> bool,
) -> io::Result<Option<Value>> {
    validate_notice(text, marker)?;
    let _guard = lock(root, uid)?;
    let (events, transport) = snapshot_locked(&directory(root, uid), uid, true)?;
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let Some(t) = transport else { return Ok(None); };
    if t["engine"] != "codex" || t["status"] != "ready"
        || !t["updated_at"].as_f64().is_some_and(|at| at <= now && now - at < 15.0)
        || t["thread_id"] != scope["thread_id"] { return Ok(None); }
    if events.iter().any(|e| {
        let status = e["status"].as_str();
        let at = e["updated_at"].as_f64().or_else(|| e["created_at"].as_f64()).unwrap_or(f64::INFINITY);
        (!parked && status == Some("pending")) || matches!(status, Some("submitting" | "uncertain"))
            || (status == Some("submitted") && at >= failed_at)
    }) { return Ok(None); }
    let park = if parked {
        let park_path = directory(root, uid).join("codex-park");
        let Some(park) = read(&park_path)? else { return Ok(None); };
        if park["thread_id"] != scope["thread_id"]
            || park["failed_at"].as_f64() != Some(failed_at)
            || scope["failed_at"].as_f64() != Some(failed_at) { return Ok(None); }
        Some((park_path, park))
    } else { None };
    if !final_check() || !commit()? { return Ok(None); }
    if let Some((park_path, mut park)) = park {
        park["allowed_event"] = json!(id);
        atomic_replace(&park_path, &park)?;
    }
    let mut event = publish_locked(root, uid, id, "codex-reconcile", text, marker, None)?;
    event["codex_scope"] = scope.clone();
    atomic_replace(&path(root, uid, id), &event)?;
    Ok(Some(event))
}

pub(crate) fn stop_codex_recovery(root: &Path, uid: &str, id: &str) -> io::Result<()> {
    let _guard = lock(root, uid)?;
    let event_path = path(root, uid, id);
    if let Some(mut event) = read(&event_path)? {
        if event["source"] == "codex-reconcile" && event["status"] == "pending" {
            event["status"] = json!("cancelled");
            event["updated_at"] = json!(chrono::Utc::now().timestamp_millis() as f64 / 1000.0);
            atomic_replace(&event_path, &event)?;
        }
    }
    let park_path = directory(root, uid).join("codex-park");
    if let Some(mut park) = read(&park_path)? {
        if park["allowed_event"] == id {
            if let Some(object) = park.as_object_mut() { object.remove("allowed_event"); }
            atomic_replace(&park_path, &park)?;
        }
    }
    Ok(())
}

pub(crate) fn recovery_transport_ready(transport: Option<&Value>, native_id: &str, now: f64) -> bool {
    let Some(t) = transport else { return false; };
    let recent = t["updated_at"].as_f64().is_some_and(|at| at <= now && now - at < 15.0);
    t["status"] == "ready" && t["engine"] == "claude-code" && recent
        && t["own_session_id"] == native_id && t["bound_session_id"] == native_id
}

/// Missing, stale or mismatched health is unknown and cannot authorize a PTY
/// fallback: the native consumer might still be delivering independently.
pub(crate) fn recovery_transport_definitely_unready(transport: Option<&Value>, native_id: &str, now: f64) -> bool {
    let Some(t) = transport else { return false; };
    let recent = t["updated_at"].as_f64().is_some_and(|at| at <= now && now - at < 15.0);
    matches!(t["status"].as_str(), Some("degraded" | "disconnected" | "stopped"))
        && t["engine"] == "claude-code" && recent
        && t["own_session_id"] == native_id && t["bound_session_id"] == native_id
}

pub(crate) fn recovery_enabled(root: &Path) -> bool {
    let path = root.join("notifications").join("claude-limit-recovery-state");
    if !std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 4096) { return false; }
    read(&path).ok().flatten().is_some_and(|v| v["version"] == 1 && v["enabled"] == true)
}

pub(crate) fn recovery_disabled_confirmed(root: &Path) -> bool {
    let path = root.join("notifications").join("claude-limit-recovery-state");
    std::fs::metadata(&path).is_ok_and(|m| m.is_file() && m.len() <= 4096)
        && read(&path).ok().flatten().is_some_and(|v| v["version"] == 1 && v["enabled"] == false)
}

pub(crate) fn set_recovery_enabled(root: &Path, enabled: bool) -> io::Result<()> {
    let path = root.join("notifications").join("claude-limit-recovery-state");
    crate::state::write_json_atomic(&path, &json!({"version":1,"enabled":enabled}).to_string(), true)
}

pub(crate) fn cancel_recovery_pending(root: &Path, uid: &str, id: &str, reason: &str) -> io::Result<bool> {
    let _guard = lock(root, uid)?;
    let path = path(root, uid, id);
    let Some(mut event) = read(&path)? else { return Ok(false); };
    if event["source"] != "claude-limit-recovery" || event["status"] != "pending" { return Ok(false); }
    event["status"] = json!("cancelled"); event["cancel_reason"] = json!(reason);
    event["updated_at"] = json!(chrono::Utc::now().timestamp_millis() as f64 / 1000.0);
    atomic_replace(&path, &event)?;
    Ok(true)
}

/// A quarantined journal cannot identify its old pending claims. Cancel every
/// still-retractable recovery envelope before a clean journal is enabled;
/// submitted and uncertain envelopes are left untouched.
pub(crate) fn cancel_all_recovery_pending(root: &Path) -> io::Result<()> {
    let dir = root.join("notifications");
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let queue = entry?.path();
        if !queue.is_dir() { continue; }
        for entry in fs::read_dir(queue)? {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "json")
                || path.file_name().is_some_and(|name| name == "transport.json") { continue; }
            let Some(event) = read(&path)? else { continue; };
            if event["source"] != "claude-limit-recovery" || event["status"] != "pending" { continue; }
            let uid = event["recipient"].as_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "recovery recipient missing"))?;
            let id = event["id"].as_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "recovery id missing"))?;
            cancel_recovery_pending(root, uid, id, "recovery_disabled")?;
        }
    }
    Ok(())
}
/// All retained events plus the consumer's `transport.json` heartbeat, read
/// under the queue lock. A missing queue directory is an empty queue.
pub fn snapshot(root: &Path, uid: &str) -> io::Result<(Vec<Value>, Option<Value>)> {
    if !directory(root, uid).is_dir() {
        return Ok((Vec::new(), None));
    }
    snapshot_impl(root, uid, false)
}

/// A complete census for decisions that would otherwise treat a partial
/// queue as empty. Diagnostic callers may continue using `snapshot`.
pub fn snapshot_strict(root: &Path, uid: &str) -> io::Result<(Vec<Value>, Option<Value>)> {
    snapshot_impl(root, uid, true)
}

/// A complete, nonblocking census that leaves ambiguous receipts untouched.
pub(crate) fn snapshot_unretired_nonblocking(root: &Path, uid: &str) -> io::Result<(Vec<Value>, Option<Value>)> {
    let dir = directory(root, uid);
    match fs::metadata(&dir) {
        Ok(meta) if meta.is_dir() => {},
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "notification queue is not a directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), None)),
        Err(e) => return Err(e),
    }
    let _guard = lock_with(root, uid, true)?;
    snapshot_locked(&dir, uid, true)
}

fn snapshot_impl(root: &Path, uid: &str, strict: bool) -> io::Result<(Vec<Value>, Option<Value>)> {
    let dir = directory(root, uid);
    match fs::metadata(&dir) {
        Ok(meta) if meta.is_dir() => {},
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "notification queue is not a directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), None)),
        Err(e) => return Err(e),
    }
    let _guard = lock(root, uid)?;
    snapshot_locked(&dir, uid, strict)
}

fn snapshot_locked(dir: &Path, uid: &str, strict: bool) -> io::Result<(Vec<Value>, Option<Value>)> {
    let mut events = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.path().extension().is_some_and(|x| x == "json")
            && entry.file_name() != "transport.json"
        {
            match read(&entry.path()) {
                Ok(Some(value)) => {
                    if strict && (!valid_census_event(&value) || value["recipient"] != uid) {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid notification in census"));
                    }
                    events.push(value);
                }
                Ok(None) if strict => return Err(io::Error::new(io::ErrorKind::NotFound, "notification disappeared during census")),
                Err(e) if strict => return Err(e),
                _ => {},
            }
        }
    }
    let transport = if strict {
        let transport = read(&dir.join("transport.json"))?;
        if let Some(value) = &transport {
            let status_ok = value.is_object() && value["status"].as_str().is_some_and(|s| !s.is_empty());
            let reason_ok = value.get("reason").is_none_or(|v| v.is_null() || v.is_string());
            let reasons_ok = value.get("reasons").is_none_or(|v| v.is_null() || v.as_array().is_some_and(|a| a.iter().all(Value::is_string)));
            if !status_ok || !reason_ok || !reasons_ok {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid notification transport"));
            }
        }
        transport
    } else {
        read(&dir.join("transport.json")).ok().flatten()
    };
    Ok((events, transport))
}

/// One complete alarm pass under a nonblocking queue lock. A busy or corrupt
/// recipient is retried later and cannot delay another recipient's alarm.
pub fn alarm_snapshot(root: &Path, uid: &str, now: f64) -> io::Result<(Vec<Value>, Option<Value>)> {
    let dir = directory(root, uid);
    match fs::metadata(&dir) {
        Ok(meta) if meta.is_dir() => {},
        Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "notification queue is not a directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), None)),
        Err(e) => return Err(e),
    }
    let _guard = lock_with(root, uid, true)?;
    let (events, _) = snapshot_locked(&dir, uid, true)?;
    for event in &events {
        let created = event["created_at"].as_f64().filter(|t| t.is_finite() && *t > 0.0);
        let updated = event.get("updated_at").map(|v| v.as_f64().filter(|t| t.is_finite() && *t > 0.0));
        let valid = created.is_some_and(|created| match updated {
            None => event["status"] != "observed" || created <= now,
            Some(Some(updated)) => updated >= created && (event["status"] != "observed" || updated <= now),
            Some(None) => false,
        });
        if !valid {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "untrusted notification chronology"));
        }
    }
    retire_unconfirmable_locked(&dir)?;
    snapshot_locked(&dir, uid, true)
}
/// Retire this recipient's submitted/uncertain events whose text lacks their
/// marker (published before `publish` enforced it): they were delivered but
/// can never be observed, so they would keep a stall-alarm episode open
/// forever. Pending ones are left alone (delivery does not need the marker,
/// so retiring them would drop a wake); once submitted they are retired on a
/// later pass. Marks them cancelled with `retired: "marker_missing"`; returns
/// how many.
pub fn retire_unconfirmable(root: &Path, uid: &str) -> io::Result<usize> {
    let dir = directory(root, uid);
    if !dir.is_dir() {
        return Ok(0);
    }
    let _guard = lock(root, uid)?;
    retire_unconfirmable_locked(&dir)
}

fn retire_unconfirmable_locked(dir: &Path) -> io::Result<usize> {
    let mut retired = 0;
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "json") || path.file_name().is_some_and(|n| n == "transport.json") {
            continue;
        }
        let Ok(Some(mut event)) = read(&path) else { continue };
        if !valid_census_event(&event) { continue; }
        let open = matches!(event["status"].as_str(), Some("submitted" | "uncertain"));
        let marker = event["marker"].as_str().unwrap_or("");
        let confirmable = !marker.is_empty() && event["text"].as_str().is_some_and(|t| t.contains(marker));
        if open && !confirmable {
            event["status"] = json!("cancelled");
            event["retired"] = json!("marker_missing");
            atomic_replace(&path, &event)?;
            retired += 1;
        }
    }
    Ok(retired)
}

/// Retire ambiguous receipts (`submitted` / `uncertain`, never observed)
/// older than `max_age` seconds (by `updated_at`, else `created_at`): they
/// will never be confirmed, and must not hold anything back for good (#24:
/// 8–17-day-old receipts blocked a rotation boundary). Marks them cancelled
/// with `retired: "stale_receipt"`; returns how many.
pub fn retire_stale(root: &Path, uid: &str, max_age: f64, now: f64) -> io::Result<usize> {
    let dir = directory(root, uid);
    if !dir.is_dir() {
        return Ok(0);
    }
    let _guard = lock(root, uid)?;
    let mut retired = 0;
    for entry in fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "json") || path.file_name().is_some_and(|n| n == "transport.json") {
            continue;
        }
        let Ok(Some(mut event)) = read(&path) else { continue };
        let open = matches!(event["status"].as_str(), Some("submitted" | "uncertain"));
        let at = event["updated_at"].as_f64().or_else(|| event["created_at"].as_f64()).unwrap_or(0.0);
        if open && now - at > max_age {
            event["status"] = json!("cancelled");
            event["retired"] = json!("stale_receipt");
            atomic_replace(&path, &event)?;
            retired += 1;
        }
    }
    Ok(retired)
}

/// Only unclaimed events can be rewritten or retracted. A submitted native
/// frame cannot be recalled; leave the receipt state intact.
pub fn update_pending(
    root: &Path,
    uid: &str,
    id: &str,
    text: Option<&str>,
) -> io::Result<Option<Value>> {
    let _guard = lock(root, uid)?;
    let path = path(root, uid, id);
    let Some(mut event) = read(&path)? else {
        return Ok(None);
    };
    if event["status"] == "pending" {
        if let Some(text) = text {
            if event["text"] == text {
                return Ok(Some(event));
            }
            event["text"] = json!(text);
        } else {
            event["status"] = json!("cancelled");
        }
        atomic_replace(&path, &event)?;
    }
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotation_alert_scan_rejects_fifo_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let uid = "manager";
        let id = "rotation-cap:worker:123.000000";
        fs::create_dir_all(directory(root, uid)).unwrap();
        let notice = path(root, uid, id);
        let cpath = std::ffi::CString::new(notice.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        assert!(ensure_level_nonblocking(root, uid, id, "[cap] notice", "[cap]").is_err());
        assert!(rotation_level_ids(root).unwrap().is_empty());
    }
    #[test]
    fn codex_reconcile_is_scoped_and_stop_retracts_only_pending() {
        let d = tempfile::tempdir().unwrap(); let root = d.path(); let uid = "uid";
        let dir = directory(root, uid); std::fs::create_dir_all(&dir).unwrap();
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        atomic_replace(&dir.join("transport.json"), &json!({"engine":"codex", "status":"ready", "thread_id":"thread", "updated_at":now})).unwrap();
        atomic_replace(&dir.join("codex-park"), &json!({"thread_id":"thread", "turn_id":"turn", "failed_at":now - 1.0})).unwrap();
        let scope = json!({"thread_id":"thread", "relay_turn_seq":7, "failed_at":now - 1.0});
        let event = publish_codex_recovery_if(root, uid, "reconcile", "[m] continue", "[m]", now - 1.0,
            &scope, true, || Ok(true), || true).unwrap().unwrap();
        assert_eq!(event["codex_scope"], scope);
        assert_eq!(read(&dir.join("codex-park")).unwrap().unwrap()["allowed_event"], "reconcile");
        stop_codex_recovery(root, uid, "reconcile").unwrap();
        assert_eq!(get(root, uid, "reconcile").unwrap().unwrap()["status"], "cancelled");
        assert!(read(&dir.join("codex-park")).unwrap().unwrap().get("allowed_event").is_none());
    }

    #[test]
    fn codex_reconcile_will_not_commit_over_an_uncertain_notification() {
        let d = tempfile::tempdir().unwrap(); let root = d.path(); let uid = "uid";
        let dir = directory(root, uid); std::fs::create_dir_all(&dir).unwrap();
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        atomic_replace(&dir.join("transport.json"), &json!({"engine":"codex", "status":"ready", "thread_id":"thread", "updated_at":now})).unwrap();
        publish(root, uid, "prior", "chat", "[prior] wake", "[prior]").unwrap();
        let event_path = path(root, uid, "prior");
        let mut prior = read(&event_path).unwrap().unwrap(); prior["status"] = json!("uncertain");
        atomic_replace(&event_path, &prior).unwrap();
        assert!(publish_codex_recovery_if(root, uid, "next", "[m] resume", "[m]", now - 1.0,
            &json!({"thread_id":"thread", "relay_turn_seq":1}), false,
            || panic!("uncertain earlier write must block commit"), || true).unwrap().is_none());
    }

    #[test]
    fn recovery_publication_requires_fresh_owned_transport_and_never_duplicates() {
        let tmp = tempfile::tempdir().unwrap(); let root = tmp.path(); let uid = "uid";
        let native = "93686392-56ae-455c-803d-6ce59cc55e29";
        set_recovery_enabled(root, true).unwrap();
        let dir = directory(root, uid); std::fs::create_dir_all(&dir).unwrap();
        let heartbeat = |at: f64, own: &str| json!({"status":"ready", "engine":"claude-code", "updated_at":at, "own_session_id":own, "bound_session_id":native});
        crate::messaging::atomic_replace(&dir.join("transport.json"), &heartbeat(1000.0, "wrong")).unwrap();
        assert!(publish_recovery_if(root, uid, "event", "[m] resume", "[m]", native, 900.0, 1001.0, &json!({}), || panic!("must not commit"), || true).unwrap().is_none());
        crate::messaging::atomic_replace(&dir.join("transport.json"), &heartbeat(1000.0, native)).unwrap();
        assert!(publish_recovery_if(root, uid, "event", "[m] resume", "[m]", native, 900.0, 1016.0, &json!({}), || panic!("stale health"), || true).unwrap().is_none());
        let event = publish_recovery_if(root, uid, "event", "[m] resume", "[m]", native, 900.0, 1001.0, &json!({}), || Ok(true), || true).unwrap().unwrap();
        assert_eq!(event["source"], "claude-limit-recovery");
        assert_eq!(event["version"], 2);
        assert_eq!(snapshot_strict(root, uid).unwrap().0.len(), 1);
        assert_eq!(alarm_snapshot(root, uid, 1001.0).unwrap().0.len(), 1);
        let event_file = path(root, uid, "event");
        let mut wrong = event.clone(); wrong["source"] = json!("chat");
        crate::messaging::atomic_replace(&event_file, &wrong).unwrap();
        assert!(snapshot_strict(root, uid).is_err());
        assert!(alarm_snapshot(root, uid, 1001.0).is_err());
        crate::messaging::atomic_replace(&event_file, &event).unwrap();
        assert!(publish_recovery_if(root, uid, "event", "[m] resume", "[m]", native, 900.0, 1001.0, &json!({}), || panic!("pending event"), || true).unwrap().is_none());
        assert_eq!(snapshot(root, uid).unwrap().0.len(), 1);
    }
    #[test]
    fn strict_census_rejects_corrupt_entries_and_non_directory_queue() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        publish(root, "uid", "good", "chat", "[ok] wake", "[ok]").unwrap();
        let dir = directory(root, "uid");
        let bad = dir.join("broken.json");
        fs::write(&bad, b"{").unwrap();
        assert_eq!(snapshot(root, "uid").unwrap().0.len(), 1);
        assert!(snapshot_strict(root, "uid").is_err());
        fs::write(&bad, b"{}").unwrap();
        assert!(snapshot_strict(root, "uid").is_err());
        fs::write(&bad, br#"{"id":"x","status":"bogus","created_at":1}"#).unwrap();
        assert!(snapshot_strict(root, "uid").is_err());
        fs::write(&bad, br#"{"id":"x","status":"submitted"}"#).unwrap();
        assert!(snapshot_strict(root, "uid").is_err());
        let corrupt_marker = br#"{"id":"x","status":"submitted","created_at":1,"text":"wake","marker":42}"#;
        fs::write(&bad, corrupt_marker).unwrap();
        assert!(alarm_snapshot(root, "uid", f64::MAX).is_err());
        assert_eq!(fs::read(&bad).unwrap(), corrupt_marker);
        fs::write(&bad, br#"{"version":1,"id":"x","recipient":"other","source":"chat","status":"observed","created_at":1,"text":"wake"}"#).unwrap();
        assert!(snapshot_strict(root, "uid").is_err());
        fs::remove_file(bad).unwrap();
        assert_eq!(snapshot_strict(root, "uid").unwrap().0.len(), 1);
        fs::write(dir.join("transport.json"), b"{").unwrap();
        assert!(snapshot_strict(root, "uid").is_err());
        fs::write(dir.join("transport.json"), b"[]").unwrap();
        assert!(snapshot_strict(root, "uid").is_err());
        assert_eq!(snapshot(root, "uid").unwrap().0.len(), 1);
        let other = directory(root, "file");
        fs::write(&other, b"not a directory").unwrap();
        assert!(snapshot_strict(root, "file").is_err());
    }
    #[test]
    fn notifications_idempotency_cancellation_and_no_retraction_after_claim() {
        let _env = crate::test_support::env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let event = publish(root, "uid", "event", "chat", "wake marker", "marker").unwrap();
        assert_eq!(
            publish(root, "uid", "event", "chat", "wake marker", "marker").unwrap(),
            event
        );
        assert!(publish(root, "uid", "event", "chat", "different marker", "marker").is_err());
        assert!(get(root, "other", "event").unwrap().is_none());
        assert_eq!(
            update_pending(root, "uid", "event", None).unwrap().unwrap()["status"],
            "cancelled"
        );
        let mut claimed = publish(root, "uid", "second", "chat", "wake marker", "marker").unwrap();
        claimed["status"] = json!("submitting");
        atomic_replace(&path(root, "uid", "second"), &claimed).unwrap();
        assert_eq!(
            update_pending(root, "uid", "second", None)
                .unwrap()
                .unwrap()["status"],
            "submitting"
        );
    }
    #[test]
    fn notifications_require_the_marker_in_the_text_and_retire_old_unconfirmable_events() {
        let _env = crate::test_support::env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let err = publish(root, "uid", "x", "owner", "no marker here", "[cm-x 1]").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(publish(root, "uid", "x", "owner", "text", "").is_err(), "an empty marker is refused");
        publish(root, "uid", "ok", "owner", "[cm-x 2] fine", "[cm-x 2]").unwrap();
        // An event written before the check (marker missing), stuck submitted.
        let mut stuck = get(root, "uid", "ok").unwrap().unwrap();
        stuck["id"] = json!("old");
        stuck["text"] = json!("Owner availability: away→focused");
        stuck["marker"] = json!("[cm-owner-availability r1]");
        stuck["status"] = json!("submitted");
        atomic_replace(&path(root, "uid", "old"), &stuck).unwrap();
        assert_eq!(retire_unconfirmable(root, "uid").unwrap(), 1);
        let old = get(root, "uid", "old").unwrap().unwrap();
        assert_eq!((old["status"].as_str(), old["retired"].as_str()), (Some("cancelled"), Some("marker_missing")));
        assert_eq!(get(root, "uid", "ok").unwrap().unwrap()["status"], "pending", "confirmable events untouched");
        assert_eq!(retire_unconfirmable(root, "uid").unwrap(), 0, "idempotent");
        // A pending marker-less event can still be delivered: left alone
        // until it is submitted.
        let mut pending = old.clone();
        pending["id"] = json!("old-pending");
        pending["status"] = json!("pending");
        atomic_replace(&path(root, "uid", "old-pending"), &pending).unwrap();
        assert_eq!(retire_unconfirmable(root, "uid").unwrap(), 0);
        assert_eq!(get(root, "uid", "old-pending").unwrap().unwrap()["status"], "pending");
        pending["status"] = json!("submitted");
        atomic_replace(&path(root, "uid", "old-pending"), &pending).unwrap();
        assert_eq!(retire_unconfirmable(root, "uid").unwrap(), 1);
        assert_eq!(retire_unconfirmable(root, "nobody").unwrap(), 0);
    }
    #[test]
    fn stale_ambiguous_receipts_are_retired_and_fresh_ones_kept() {
        let _env = crate::test_support::env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (id, status, age) in [("old-sub", "submitted", 9.0 * 86400.0), ("old-unc", "uncertain", 17.0 * 86400.0),
                                  ("fresh", "submitted", 60.0), ("waiting", "pending", 9.0 * 86400.0)] {
            let marker = format!("[m {id}]");
            publish(root, "uid", id, "chat", &format!("{marker} x"), &marker).unwrap();
            let mut e = get(root, "uid", id).unwrap().unwrap();
            e["status"] = json!(status);
            e["updated_at"] = json!(1_000_000.0 - age);
            atomic_replace(&path(root, "uid", id), &e).unwrap();
        }
        assert_eq!(retire_stale(root, "uid", 86400.0, 1_000_000.0).unwrap(), 2);
        assert_eq!(get(root, "uid", "old-sub").unwrap().unwrap()["retired"], "stale_receipt");
        assert_eq!(get(root, "uid", "fresh").unwrap().unwrap()["status"], "submitted");
        assert_eq!(get(root, "uid", "waiting").unwrap().unwrap()["status"], "pending", "a queued wake is not a receipt");
        // Holds round-trip.
        set_hold(root, "uid", 2e9).unwrap();
        assert!(held(root, "uid", 1e9) && !held(root, "uid", 3e9));
        clear_hold(root, "uid");
        assert!(!held(root, "uid", 1e9));
    }

    #[test]
    fn notifications_python_and_rust_share_queue_and_receipts() {
        let _env = crate::test_support::env_lock();
        let tmp = tempfile::tempdir().unwrap();
        publish(tmp.path(), "uid", "from-rust", "chat", "wake marker", "marker").unwrap();
        let output = std::process::Command::new("python3")
            .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap())
            .args(["-c", "from pathlib import Path; import sys; from mcp_server.notifications import Queue; q=Queue('uid',Path(sys.argv[1])); assert q.get('from-rust')['status']=='pending'; q.cancel('from-rust'); q.publish('from-python','session_monitor','worker done marker','marker')"])
            .arg(tmp.path()).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            get(tmp.path(), "uid", "from-rust").unwrap().unwrap()["status"],
            "cancelled"
        );
        assert_eq!(
            get(tmp.path(), "uid", "from-python").unwrap().unwrap()["source"],
            "session_monitor"
        );
    }
}
#[cfg(test)]
mod review_151_notifications_regressions {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn fixture() -> (tempfile::TempDir, f64) {
        let d = tempfile::tempdir().unwrap();
        let dir = directory(d.path(), "uid");
        std::fs::create_dir_all(&dir).unwrap();
        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        atomic_replace(&dir.join("transport.json"), &json!({
            "engine":"codex", "status":"ready", "thread_id":"thread", "updated_at":now
        })).unwrap();
        (d, now)
    }

    #[test]
    fn changed_boundary_must_not_leave_a_durable_claim_without_a_notice() {
        let (d, now) = fixture();
        let claimed = AtomicBool::new(false);
        let published = publish_codex_recovery_if(d.path(), "uid", "reconcile", "[m] continue", "[m]", now - 1.0,
            &json!({"thread_id":"thread", "relay_turn_seq":7}), false,
            || { claimed.store(true, Ordering::SeqCst); Ok(true) }, || false).unwrap();
        assert!(published.is_none());
        assert!(!claimed.load(Ordering::SeqCst), "a rejected final boundary still persisted the claim");
    }

    #[test]
    fn missing_quota_park_must_not_leave_a_durable_claim_without_a_notice() {
        let (d, now) = fixture();
        let claimed = AtomicBool::new(false);
        let published = publish_codex_recovery_if(d.path(), "uid", "reconcile", "[m] continue", "[m]", now - 1.0,
            &json!({"thread_id":"thread", "relay_turn_seq":7}), true,
            || { claimed.store(true, Ordering::SeqCst); Ok(true) }, || true).unwrap();
        assert!(published.is_none());
        assert!(!claimed.load(Ordering::SeqCst), "missing quota park still persisted the claim");
    }
}
