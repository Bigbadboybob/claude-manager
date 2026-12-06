//! Bounded observational audit. Request threads only update counters/try_send;
//! a dedicated writer owns every filesystem operation and fsync.
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

const CAPACITY: usize = 1024;
const MAX_BYTES: u64 = 10 * 1024 * 1024;
const INTERVAL: Duration = Duration::from_secs(3600);

#[derive(Clone, Default, Serialize)]
struct Counts {
    method: String,
    path: String,
    agreements: u64,
    no_item_fallback_agreements: u64,
    differences: u64,
}
#[derive(Default)]
struct Counters {
    total: BTreeMap<(String, String), Counts>,
    pending: BTreeMap<(String, String), Counts>,
}
#[derive(Default)]
struct Metrics {
    counts: Mutex<Counters>,
    dropped: AtomicU64,
    written: AtomicU64,
    write_errors: AtomicU64,
}
enum Event {
    Row(Value),
    #[cfg(test)]
    Flush(SyncSender<()>),
}
#[derive(Default)]
pub struct Audit {
    sender: OnceLock<SyncSender<Event>>,
    metrics: Arc<Metrics>,
}
impl Audit {
    pub fn observe(
        &self,
        root: &Path,
        method: &str,
        path: &str,
        fallback: bool,
        row: Option<Value>,
    ) {
        // Only the fixed method/path vocabulary reaches this function, so the
        // nine counter buckets cannot grow with caller or task cardinality.
        {
            let mut counts = self
                .metrics
                .counts
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Counters { total, pending } = &mut *counts;
            for map in [total, pending] {
                let c = map
                    .entry((method.into(), path.into()))
                    .or_insert_with(|| Counts {
                        method: method.into(),
                        path: path.into(),
                        ..Counts::default()
                    });
                if row.is_some() {
                    c.differences += 1;
                } else {
                    c.agreements += 1;
                    c.no_item_fallback_agreements += u64::from(fallback);
                }
            }
        }
        let sender = self.sender.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel(CAPACITY);
            let (root, metrics) = (root.to_owned(), self.metrics.clone());
            if std::thread::Builder::new()
                .name("task-object-audit".into())
                .spawn(move || {
                    let path = root.join("task-object-scope.jsonl");
                    let mut next = Instant::now() + INTERVAL;
                    loop {
                        match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                            Ok(Event::Row(row)) => write(&path, &row, MAX_BYTES, &metrics),
                            #[cfg(test)]
                            Ok(Event::Flush(done)) => {
                                let _ = done.send(());
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                        if Instant::now() >= next {
                            summary(&path, MAX_BYTES, &metrics);
                            next = Instant::now() + INTERVAL;
                        }
                    }
                })
                .is_err()
            {
                self.metrics.write_errors.fetch_add(1, Ordering::Relaxed);
            }
            tx
        });
        if let Some(row) = row {
            if sender.try_send(Event::Row(row)).is_err() {
                self.metrics.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    pub fn health(&self) -> Value {
        let counts = self
            .metrics
            .counts
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        json!({"counts":counts.total.values().collect::<Vec<_>>(),
            "dropped":self.metrics.dropped.load(Ordering::Relaxed),
            "written":self.metrics.written.load(Ordering::Relaxed),
            "write_errors":self.metrics.write_errors.load(Ordering::Relaxed),
            "queue_capacity":CAPACITY,"rotation_bytes":MAX_BYTES,"files_kept":3})
    }
    #[cfg(test)]
    pub fn flush(&self) {
        if let Some(sender) = self.sender.get() {
            let (tx, rx) = mpsc::sync_channel(0);
            sender.send(Event::Flush(tx)).unwrap();
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
        }
    }
}
fn summary(path: &Path, max: u64, metrics: &Metrics) {
    let counts = {
        let mut c = metrics.counts.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut c.pending)
            .into_values()
            .collect::<Vec<_>>()
    };
    if !counts.is_empty() {
        write(
            path,
            &json!({"type":"summary","at":chrono::Utc::now().to_rfc3339(),
            "interval_seconds":3600,"counts":counts,
            "dropped_total":metrics.dropped.load(Ordering::Relaxed),
            "write_errors_total":metrics.write_errors.load(Ordering::Relaxed)}),
            max,
            metrics,
        );
    }
}
fn write(path: &Path, row: &Value, max: u64, metrics: &Metrics) {
    if let Err(e) = append(path, row, max) {
        metrics.write_errors.fetch_add(1, Ordering::Relaxed);
        eprintln!("cm-daemon: task-object audit write failed: {e}; record={row}");
    } else {
        metrics.written.fetch_add(1, Ordering::Relaxed);
    }
}
fn append(path: &Path, row: &Value, max: u64) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut bytes = serde_json::to_vec(row)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > max {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let backup = |n| PathBuf::from(format!("{}.{n}", path.display()));
    if std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) + bytes.len() as u64 > max {
        match std::fs::remove_file(backup(2)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        match std::fs::rename(backup(1), backup(2)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        std::fs::rename(path, backup(1))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&bytes)?;
    file.sync_data()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn agreements_are_counters_and_hourly_summary_is_one_row() {
        let dir = tempfile::tempdir().unwrap();
        let audit = Audit::default();
        for _ in 0..1000 {
            audit.observe(dir.path(), "update_task", "native", true, None);
        }
        audit.flush();
        let path = dir.path().join("task-object-scope.jsonl");
        assert!(!path.exists());
        assert_eq!(
            audit.health()["counts"][0]["no_item_fallback_agreements"],
            1000
        );
        summary(&path, MAX_BYTES, &audit.metrics);
        summary(&path, MAX_BYTES, &audit.metrics);
        let rows = std::fs::read_to_string(path).unwrap();
        assert_eq!(rows.lines().count(), 1);
        let value: Value = serde_json::from_str(rows.trim()).unwrap();
        assert_eq!(value["type"], "summary");
        assert_eq!(value["counts"][0]["agreements"], 1000);
    }
    #[test]
    fn saturated_queue_never_writes_on_request_thread_and_counts_drops() {
        let dir = tempfile::tempdir().unwrap();
        let audit = Audit::default();
        let (tx, _rx) = mpsc::sync_channel(1);
        audit.sender.set(tx).ok().unwrap();
        audit.observe(
            dir.path(),
            "update_task",
            "native",
            false,
            Some(json!({"a":1})),
        );
        audit.observe(
            dir.path(),
            "update_task",
            "native",
            false,
            Some(json!({"a":2})),
        );
        assert_eq!(audit.health()["dropped"], 1);
        assert!(!dir.path().join("task-object-scope.jsonl").exists());
    }
    #[test]
    fn rotation_keeps_three_bounded_files_of_valid_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.jsonl");
        for n in 0..20 {
            append(&path, &json!({"n":n,"data":"x".repeat(30)}), 128).unwrap();
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
        for file in std::fs::read_dir(dir.path()).unwrap() {
            let file = file.unwrap();
            assert!(file.metadata().unwrap().len() <= 128);
            for row in std::fs::read_to_string(file.path()).unwrap().lines() {
                serde_json::from_str::<Value>(row).unwrap();
            }
        }
    }
}
