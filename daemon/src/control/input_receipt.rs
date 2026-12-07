//! Crash-safe observations of asynchronous PTY input. Prompt bytes are never
//! stored or replayed. Written means a PTY write, not engine confirmation.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{io, path::{Path, PathBuf}, sync::OnceLock, time::{SystemTime, UNIX_EPOCH}};

const RETAIN_DAYS: u64 = 7;
const LIST_LIMIT: usize = 100;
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
pub(super) fn allocate_id() -> String { format!("{}-{}", day(), uuid::Uuid::new_v4()) }
pub(super) fn create(root: &Path, uid: &str, id: &str, sender: Option<&str>, pid: i64, incarnation: Option<u64>) -> io::Result<Value> {
    let today = day();
    // Retention is opportunistic; failure must not discard or refuse input.
    if let Err(e) = prune_completed(root, uid, today) { eprintln!("cm-daemon: input receipt retention failed for {uid}: {e}"); }
    let receipt = json!({"id":id,"session_uid":uid,"sender":sender,"pid":pid,
        "incarnation":incarnation,"brain_instance":instance(),"status":"queued"});
    crate::messaging::atomic_replace(&paths(root, uid, id)?.0, &receipt)?;
    Ok(receipt)
}
pub(super) fn update(root: &Path, uid: &str, receipt: &mut Value, status: &str) -> io::Result<()> {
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
pub(super) fn read(root: &Path, uid: &str, id: &str) -> io::Result<Value> {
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
pub(super) fn uncertain(root: &Path, uid: &str) -> Value {
    let entries = match std::fs::read_dir(dir(root, uid).join("unresolved")) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return json!({"items":[],"truncated":false}),
        Err(e) => return json!({"error": e.to_string()}),
    };
    let mut records = Vec::new(); let mut inspected = 0;
    for entry in entries {
        if inspected == LIST_LIMIT { return json!({"items":records,"truncated":true}); }
        inspected += 1;
        let Ok(entry) = entry else { return json!({"error":"receipt directory unreadable"}); };
        let name = entry.file_name(); let Some(name) = name.to_str() else { continue; };
        let Some(id) = name.strip_suffix(".json") else { continue; };
        match read(root, uid, id) {
            Ok(value) if value["status"] == "uncertain" => records.push(value),
            Ok(_) => {},
            Err(e) => return json!({"error":e.to_string()}),
        }
    }
    json!({"items":records,"truncated":false})
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
