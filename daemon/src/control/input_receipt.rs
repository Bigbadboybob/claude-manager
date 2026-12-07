//! Crash-safe observations of asynchronous PTY input. No prompt bytes are
//! stored or replayed. "written" is a PTY write, not engine confirmation.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{io, path::{Path, PathBuf}, sync::OnceLock};

fn instance() -> &'static str {
    static INSTANCE: OnceLock<String> = OnceLock::new();
    INSTANCE.get_or_init(|| uuid::Uuid::new_v4().to_string())
}
fn dir(root: &Path, uid: &str) -> PathBuf {
    root.join("input-deliveries").join(format!("{:x}", Sha256::digest(uid.as_bytes())))
}
fn path(root: &Path, uid: &str, id: &str) -> io::Result<PathBuf> {
    let parsed = uuid::Uuid::parse_str(id).map_err(|_| io::Error::other("invalid delivery id"))?;
    Ok(dir(root, uid).join(format!("{parsed}.json")))
}
pub(super) fn create(root: &Path, uid: &str, sender: Option<&str>, pid: i64, incarnation: Option<u64>) -> io::Result<Value> {
    let id = uuid::Uuid::new_v4().to_string();
    let receipt = json!({"id":id,"session_uid":uid,"sender":sender,"pid":pid,
        "incarnation":incarnation,"brain_instance":instance(),"status":"queued"});
    crate::messaging::atomic_replace(&path(root, uid, &id)?, &receipt)?;
    Ok(receipt)
}
pub(super) fn update(root: &Path, uid: &str, receipt: &mut Value, status: &str) -> io::Result<()> {
    receipt["status"] = json!(status);
    crate::messaging::atomic_replace(&path(root, uid, receipt["id"].as_str().unwrap())?, receipt)
}
pub(super) fn read(root: &Path, uid: &str, id: &str) -> io::Result<Value> {
    let bytes = std::fs::read(path(root, uid, id)?)?;
    let mut receipt: Value = serde_json::from_slice(&bytes)?;
    if receipt["session_uid"] != uid || receipt["id"] != id { return Err(io::Error::other("receipt identity mismatch")); }
    if matches!(receipt["status"].as_str(), Some("queued" | "submitting")) &&
        (receipt["brain_instance"] != instance() || !crate::claude_recovery::has_pending_input(uid)) {
        receipt["status"] = json!("uncertain");
        receipt["reason"] = json!("worker_or_brain_changed_before_write_completed");
    }
    Ok(receipt)
}
pub(super) fn uncertain(root: &Path, uid: &str) -> Value {
    let entries = match std::fs::read_dir(dir(root, uid)) {
        Ok(v) => v,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return json!([]),
        Err(e) => return json!({"error": e.to_string()}),
    };
    let mut records = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { return json!({"error":"receipt directory unreadable"}); };
        let name = entry.file_name(); let Some(name) = name.to_str() else { continue; };
        let Some(id) = name.strip_suffix(".json") else { continue; };
        match read(root, uid, id) {
            Ok(value) if value["status"] == "uncertain" => records.push(value),
            Ok(_) => {},
            Err(e) => return json!({"error":e.to_string()}),
        }
    }
    records.sort_by(|a,b| a["id"].as_str().cmp(&b["id"].as_str()));
    json!(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn receipt_distinguishes_written_from_abandoned_and_checks_identity() {
        let root = tempfile::tempdir().unwrap();
        let _pending = crate::claude_recovery::reserve_pending_input("ts-target").unwrap();
        let mut value = create(root.path(), "ts-target", Some("ts-sender"), 42, Some(7)).unwrap();
        let id = value["id"].as_str().unwrap().to_owned();
        assert_eq!(read(root.path(), "ts-target", &id).unwrap()["status"], "queued");
        value["brain_instance"] = json!("retired-brain");
        crate::messaging::atomic_replace(&path(root.path(), "ts-target", &id).unwrap(), &value).unwrap();
        assert_eq!(read(root.path(), "ts-target", &id).unwrap()["status"], "uncertain");
        assert_eq!(uncertain(root.path(), "ts-target").as_array().unwrap().len(), 1);
        assert!(read(root.path(), "ts-other", &id).is_err());
        update(root.path(), "ts-target", &mut value, "written").unwrap();
        assert_eq!(read(root.path(), "ts-target", &id).unwrap()["status"], "written");
        assert!(uncertain(root.path(), "ts-target").as_array().unwrap().is_empty());
    }
}
