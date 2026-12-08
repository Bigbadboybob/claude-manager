//! Crash-safe observations of asynchronous PTY input. Prompt bytes are never
//! stored or replayed. Written means a PTY write, not engine confirmation.
//!
//! Invariants: an ID is bound to exactly one pending delivery before its
//! queued receipt is persisted and before acceptance. That worker owns the
//! queued/submitting transitions; a missing worker or changed brain makes the
//! receipt uncertain. Only completed PTY writes become written, and only an
//! explicit inspected operator action resolves uncertainty. A pending token
//! AND the separate BoundedWriter job registry fence resolution: the latter
//! outlives a timed-out caller until the actual write thread stops. A per-root,
//! per-session lock serializes creation, completion, resolution and pruning.
//! Completion is fsynced before the unresolved file is removed. The writer
//! gate independently registers every PTY job until actual worker exit. Forced
//! restart snapshots active units and jobs under the gate mutex; unreceipted
//! writes crossed by force may be lost. Pruning never
//! touches unresolved evidence. Readers prefer completion if both files exist;
//! paged unresolved scans are bounded and weakly consistent under mutations.
//! DaemonState is not held while filesystem reads, scans or pruning run.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{io, path::{Path, PathBuf}, sync::{Arc, Mutex, OnceLock, Weak}, time::{SystemTime, UNIX_EPOCH}};

const RETAIN_DAYS: u64 = 7;
const LIST_LIMIT: usize = 100;
fn session_lock(root: &Path, uid: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<std::collections::HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let mut all = LOCKS.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    let key = dir(root, uid);
    if let Some(lock) = all.get(&key).and_then(Weak::upgrade) { return lock; }
    all.retain(|_, value| value.strong_count() > 0);
    let lock = Arc::new(Mutex::new(())); all.insert(key, Arc::downgrade(&lock)); lock
}
fn instance() -> &'static str {
    static INSTANCE: OnceLock<String> = OnceLock::new();
    INSTANCE.get_or_init(|| uuid::Uuid::new_v4().to_string())
}
fn day() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() / 86400 }
fn dir(root: &Path, uid: &str) -> PathBuf {
    root.join("input-deliveries").join(format!("{:x}", Sha256::digest(uid.as_bytes())))
}
fn parts(id: &str) -> io::Result<(u64, uuid::Uuid)> {
    let (d, id) = id.split_once('-').ok_or_else(|| io::Error::other("invalid delivery id"))?;
    let d = d.parse::<u64>().map_err(|_| io::Error::other("invalid delivery id"))?;
    let id = uuid::Uuid::parse_str(id).map_err(|_| io::Error::other("invalid delivery id"))?;
    Ok((d, id))
}
fn paths(root: &Path, uid: &str, id: &str) -> io::Result<(PathBuf, PathBuf)> {
    let (d, uuid) = parts(id)?;
    if format!("{d}-{uuid}") != id { return Err(io::Error::other("noncanonical delivery id")); }
    let base = dir(root, uid);
    Ok((base.join("unresolved").join(format!("{id}.json")), base.join("completed").join(d.to_string()).join(format!("{id}.json"))))
}
// Completed records expire by day bucket; unresolved records are never pruned.
// Only numeric directories made by this module are eligible for removal.
fn prune_completed(root: &Path, uid: &str, today: u64) -> io::Result<()> {
    let completed = dir(root, uid).join("completed");
    let entries = match std::fs::read_dir(completed) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let Ok(d) = entry.file_name().to_string_lossy().parse::<u64>() else { continue; };
        let old_enough = entry.metadata()?.modified()?.elapsed().unwrap_or_default().as_secs() >= RETAIN_DAYS * 86400;
        if d.saturating_add(RETAIN_DAYS) < today && old_enough && entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}
pub(crate) fn allocate_id() -> String { format!("{}-{}", day(), uuid::Uuid::new_v4()) }
// Called under session_lock, before acceptance and before removing unresolved
// evidence of a write. The latter also covers a write that started on an
// earlier day but finished after the Codex failure.
fn mark_input(root: &Path, uid: &str) -> io::Result<()> {
    let watermark = dir(root, uid).join("last-input.json");
    let previous = match std::fs::read(&watermark) {
        Ok(bytes) => {
            let value: Value = serde_json::from_slice(&bytes)?;
            if value["version"] != 1 || value["session_uid"] != uid { return Err(io::Error::other("invalid input watermark")); }
            value["at"].as_f64().filter(|at| at.is_finite() && *at > 0.0)
                .ok_or_else(|| io::Error::other("invalid input watermark timestamp"))?
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0.0,
        Err(e) => return Err(e),
    };
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(io::Error::other)?.as_secs_f64();
    crate::messaging::atomic_replace(&watermark, &json!({"version":1,"session_uid":uid,"at":now.max(previous)}))
}
pub(crate) fn create(root: &Path, uid: &str, id: &str, sender: Option<&str>, pid: i64, incarnation: Option<u64>) -> io::Result<Value> {
    let lock = session_lock(root, uid);
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    let (unresolved, _) = paths(root, uid, id)?;
    // Keep a durable high-water mark even after old completed buckets expire.
    // A crash can conservatively fence a turn, but cannot hide accepted input.
    mark_input(root, uid)?;
    let today = day();
    // Retention is opportunistic; failure must not discard or refuse input.
    if let Err(e) = prune_completed(root, uid, today) { eprintln!("cm-daemon: input receipt retention failed for {uid}: {e}"); }
    let receipt = json!({"id":id,"session_uid":uid,"sender":sender,"pid":pid,
        "incarnation":incarnation,"brain_instance":instance(),"status":"queued"});
    crate::messaging::atomic_replace(&unresolved, &receipt)?;
    Ok(receipt)
}
pub(crate) fn update(root: &Path, uid: &str, receipt: &mut Value, status: &str) -> io::Result<()> {
    let lock = session_lock(root, uid);
    let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    if status == "written" { mark_input(root, uid)?; }
    receipt["status"] = json!(status);
    let (unresolved, completed) = paths(root, uid, receipt["id"].as_str().unwrap())?;
    if matches!(status, "written" | "not_sent" | "resolved") {
        // Commit completion before removing the unresolved record. A crash
        // between these writes is resolved by preferring the completed file.
        crate::messaging::atomic_replace(&completed, receipt)?;
        match std::fs::remove_file(&unresolved) {
            Ok(()) => { if let Some(dir) = unresolved.parent() { std::fs::File::open(dir)?.sync_all()?; } },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {},
            Err(e) => return Err(e),
        }
        Ok(())
    } else { crate::messaging::atomic_replace(&unresolved, receipt) }
}
pub(crate) fn read(root: &Path, uid: &str, id: &str) -> io::Result<Value> {
    let (unresolved, completed) = paths(root, uid, id)?;
    let bytes = match std::fs::read(completed) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::read(unresolved)?,
        Err(e) => return Err(e),
    };
    let mut receipt: Value = serde_json::from_slice(&bytes)?;
    if receipt["session_uid"] != uid || receipt["id"] != id { return Err(io::Error::other("receipt identity mismatch")); }
    if matches!(receipt["status"].as_str(), Some("queued" | "submitting")) &&
        (receipt["brain_instance"] != instance() || !crate::claude_recovery::has_pending_delivery(id)) {
        receipt["status"] = json!("uncertain");
        receipt["reason"] = json!("worker_or_brain_changed_before_write_completed");
    }
    Ok(receipt)
}
/// Bounded, weakly consistent pages using the directory's opaque seek cookie.
/// Concurrent changes can repeat/skip entries; callers can restart from zero.
pub(super) fn uncertain_page(root: &Path, uid: &str, cursor: i64) -> Value {
    use std::os::unix::ffi::OsStrExt;
    if cursor < 0 { return json!({"error":"invalid cursor"}); }
    let path = dir(root, uid).join("unresolved");
    let cpath = match std::ffi::CString::new(path.as_os_str().as_bytes()) {
        Ok(v) => v, Err(_) => return json!({"error":"invalid receipt path"}),
    };
    let dirp = unsafe { libc::opendir(cpath.as_ptr()) };
    if dirp.is_null() {
        let e = io::Error::last_os_error();
        return if e.kind() == io::ErrorKind::NotFound { json!({"items":[],"truncated":false,"next_cursor":null}) }
            else { json!({"error":e.to_string()}) };
    }
    struct Close(*mut libc::DIR);
    impl Drop for Close { fn drop(&mut self) { unsafe { libc::closedir(self.0); } } }
    let _close = Close(dirp);
    unsafe { libc::seekdir(dirp, cursor as libc::c_long); }
    let mut records = Vec::new(); let mut inspected = 0;
    loop {
        if inspected == LIST_LIMIT {
            let next = unsafe { libc::telldir(dirp) };
            if next < 0 { return json!({"error":"could not save receipt page cursor"}); }
            return json!({"items":records,"truncated":true,"next_cursor":next});
        }
        let entry = unsafe { libc::readdir(dirp) };
        if entry.is_null() { return json!({"items":records,"truncated":false,"next_cursor":null}); }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        let Ok(name) = name.to_str() else { inspected += 1; continue; };
        if name == "." || name == ".." { continue; }
        inspected += 1;
        let Some(id) = name.strip_suffix(".json") else { continue; };
        match read(root, uid, id) {
            Ok(value) if value["status"] == "uncertain" => records.push(value),
            Ok(_) => {},
            Err(e) if e.kind() == io::ErrorKind::NotFound => {},
            Err(e) => return json!({"error":e.to_string()}),
        }
    }
}
pub(crate) fn uncertain(root: &Path, uid: &str) -> Value { uncertain_page(root, uid, 0) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn input_watermark_survives_completed_receipt_retention() {
        let root = tempfile::tempdir().unwrap(); let uid = "ts-watermark";
        let mut receipt = create(root.path(), uid, &allocate_id(), None, 1, Some(1)).unwrap();
        let path = dir(root.path(), uid).join("last-input.json");
        crate::messaging::atomic_replace(&path, &json!({"version":1,"session_uid":uid,"at":1.0})).unwrap();
        update(root.path(), uid, &mut receipt, "written").unwrap();
        let mark: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(mark["session_uid"], uid);
        assert!(mark["at"].as_f64().unwrap() > 1.0);
        std::fs::remove_dir_all(dir(root.path(), uid).join("completed")).unwrap();
        assert!(dir(root.path(), uid).join("last-input.json").exists());
    }
    #[test]
    fn receipt_distinguishes_written_from_abandoned_and_checks_identity() {
        let root = tempfile::tempdir().unwrap();
        let mut pending = crate::claude_recovery::reserve_pending_input("ts-target").unwrap();
        let mut value = create(root.path(), "ts-target", &allocate_id(), Some("ts-sender"), 42, Some(7)).unwrap();
        let id = value["id"].as_str().unwrap().to_owned();
        pending.bind_delivery(&id);
        assert_eq!(read(root.path(), "ts-target", &id).unwrap()["status"], "queued");
        value["brain_instance"] = json!("retired-brain");
        crate::messaging::atomic_replace(&paths(root.path(), "ts-target", &id).unwrap().0, &value).unwrap();
        assert_eq!(read(root.path(), "ts-target", &id).unwrap()["status"], "uncertain");
        assert_eq!(uncertain(root.path(), "ts-target")["items"].as_array().unwrap().len(), 1);
        assert!(read(root.path(), "ts-other", &id).is_err());
        update(root.path(), "ts-target", &mut value, "written").unwrap();
        assert_eq!(read(root.path(), "ts-target", &id).unwrap()["status"], "written");
        assert!(uncertain(root.path(), "ts-target")["items"].as_array().unwrap().is_empty());
    }
    #[test]
    fn many_completed_receipts_do_not_expand_uncertain_index_and_old_buckets_expire() {
        let root = tempfile::tempdir().unwrap(); let uid = "ts-many";
        let old = day().saturating_sub(RETAIN_DAYS + 2);
        let old_dir = dir(root.path(), uid).join("completed").join(old.to_string());
        let current_dir = dir(root.path(), uid).join("completed").join(day().to_string());
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&current_dir).unwrap();
        for n in 0..500 { std::fs::write(old_dir.join(format!("{n}.json")), b"{} ").unwrap(); }
        for n in 0..500 { std::fs::write(current_dir.join(format!("{n}.json")), b"{} ").unwrap(); }
        let old_time = SystemTime::now() - std::time::Duration::from_secs((RETAIN_DAYS + 1) * 86400);
        std::fs::File::open(&old_dir).unwrap().set_times(std::fs::FileTimes::new().set_modified(old_time)).unwrap();
        let mut unresolved = create(root.path(), uid, &allocate_id(), None, 1, Some(1)).unwrap();
        update(root.path(), uid, &mut unresolved, "uncertain").unwrap();
        assert!(!old_dir.exists());
        assert_eq!(std::fs::read_dir(current_dir).unwrap().count(), 500);
        assert_eq!(uncertain(root.path(), uid)["items"].as_array().unwrap().len(), 1);
        assert_eq!(read(root.path(), uid, unresolved["id"].as_str().unwrap()).unwrap()["status"], "uncertain");
    }
    #[test]
    fn abandoned_receipt_is_uncertain_while_another_delivery_is_still_pending() {
        let root = tempfile::tempdir().unwrap(); let uid = "ts-overlap";
        let mut first = create(root.path(), uid, &allocate_id(), None, 10, Some(1)).unwrap();
        let mut second = create(root.path(), uid, &allocate_id(), None, 10, Some(1)).unwrap();
        let mut a = crate::claude_recovery::reserve_pending_input(uid).unwrap();
        let mut b = crate::claude_recovery::reserve_pending_input(uid).unwrap();
        a.bind_delivery(first["id"].as_str().unwrap());
        b.bind_delivery(second["id"].as_str().unwrap());
        update(root.path(), uid, &mut first, "submitting").unwrap();
        update(root.path(), uid, &mut second, "submitting").unwrap();
        drop(a);
        assert_eq!(read(root.path(), uid, first["id"].as_str().unwrap()).unwrap()["status"], "uncertain");
        assert_eq!(read(root.path(), uid, second["id"].as_str().unwrap()).unwrap()["status"], "submitting");
        drop(b);
    }
    #[test]
    fn resolved_uncertainty_is_no_longer_listed_but_remains_retrievable() {
        let root = tempfile::tempdir().unwrap();
        let mut value = create(root.path(), "ts-resolve", &allocate_id(), None, 10, Some(1)).unwrap();
        update(root.path(), "ts-resolve", &mut value, "uncertain").unwrap();
        let id = value["id"].as_str().unwrap().to_owned();
        update(root.path(), "ts-resolve", &mut value, "resolved").unwrap();
        assert!(uncertain(root.path(), "ts-resolve")["items"].as_array().unwrap().is_empty());
        assert_eq!(read(root.path(), "ts-resolve", &id).unwrap()["status"], "resolved");
    }
    #[test]
    fn uncertainty_pages_cover_more_than_the_per_call_limit() {
        let root = tempfile::tempdir().unwrap(); let uid = "ts-pages";
        for _ in 0..205 {
            let mut value = create(root.path(), uid, &allocate_id(), None, 10, Some(1)).unwrap();
            update(root.path(), uid, &mut value, "uncertain").unwrap();
        }
        let mut cursor = 0; let mut ids = std::collections::HashSet::new(); let mut pages = 0;
        loop {
            let page = uncertain_page(root.path(), uid, cursor); pages += 1;
            for row in page["items"].as_array().unwrap() { ids.insert(row["id"].as_str().unwrap().to_owned()); }
            match page["next_cursor"].as_i64() { Some(next) => cursor = next, None => break }
            assert!(pages < 10);
        }
        assert_eq!(ids.len(), 205); assert_eq!(pages, 3);
    }
    #[test]
    fn pruning_and_old_delivery_completion_are_serialized() {
        let root = tempfile::tempdir().unwrap(); let uid = "ts-prune-race";
        let old = day().saturating_sub(RETAIN_DAYS + 2);
        let id = format!("{old}-{}", uuid::Uuid::new_v4());
        let mut receipt = create(root.path(), uid, &id, None, 10, Some(1)).unwrap();
        let bucket = dir(root.path(), uid).join("completed").join(old.to_string());
        std::fs::create_dir_all(&bucket).unwrap();
        let stale = SystemTime::now() - std::time::Duration::from_secs((RETAIN_DAYS + 1) * 86400);
        std::fs::File::open(&bucket).unwrap().set_times(std::fs::FileTimes::new().set_modified(stale)).unwrap();
        let root2 = root.path().to_path_buf();
        let worker = std::thread::spawn(move || update(&root2, uid, &mut receipt, "written").unwrap());
        let _ = create(root.path(), uid, &allocate_id(), None, 10, Some(1)).unwrap();
        worker.join().unwrap();
        assert_eq!(read(root.path(), uid, &id).unwrap()["status"], "written");
    }
}
