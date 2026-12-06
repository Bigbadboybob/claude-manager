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
    undurable: AtomicU64,
}
enum Event {
    Row(Value),
    Drain(SyncSender<()>),
    Resume,
    #[cfg(test)]
    Flush(SyncSender<()>),
}
#[derive(Default)]
pub struct Audit {
    sender: OnceLock<SyncSender<Event>>,
    metrics: Arc<Metrics>,
    admission: Mutex<u32>,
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
        let paused = self.admission.lock().unwrap_or_else(|p| p.into_inner());
        if *paused == 0 {
            // Publish before making pending counters visible to the writer.
            self.metrics.undurable.fetch_add(1, Ordering::Relaxed);
        }
        // Only the fixed method/path vocabulary reaches this function, so the
        // nine counter buckets cannot grow with caller or task cardinality.
        {
            let mut counts = self
                .metrics
                .counts
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Counters { total, pending } = &mut *counts;
            for (map, pending_only) in [(total, false), (pending, true)] {
                if pending_only && *paused > 0 {
                    continue;
                }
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
        if *paused > 0 {
            self.metrics.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let sender = self.sender.get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel(CAPACITY);
            let (root, metrics) = (root.to_owned(), self.metrics.clone());
            if std::thread::Builder::new()
                .name("task-object-audit".into())
                .spawn(move || {
                    let path = root.join("task-object-scope.jsonl");
                    coverage_resumed(&path, &metrics);
                    let mut next = Instant::now() + INTERVAL;
                    loop {
                        match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                            Ok(Event::Row(row)) => {
                                let ok = write(&path, &row, MAX_BYTES, &metrics);
                                let outstanding = complete(&metrics, 1);
                                if !ok {
                                    metrics.dropped.fetch_add(outstanding, Ordering::Relaxed);
                                }
                            }
                            Ok(Event::Drain(done)) => {
                                summary(&path, MAX_BYTES, &metrics, true);
                                let _ = done.send(());
                            }
                            Ok(Event::Resume) => coverage_resumed(&path, &metrics),
                            #[cfg(test)]
                            Ok(Event::Flush(done)) => {
                                let _ = done.send(());
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                        if Instant::now() >= next {
                            summary(&path, MAX_BYTES, &metrics, false);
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
                complete(&self.metrics, 1);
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
            "undurable":self.metrics.undurable.load(Ordering::Relaxed),
            "queue_capacity":CAPACITY,"rotation_bytes":MAX_BYTES,"files_kept":3})
    }
    pub fn quiesce(self: &Arc<Self>, timeout: Duration) -> DrainGuard {
        *self.admission.lock().unwrap_or_else(|p| p.into_inner()) += 1;
        let mut guard = DrainGuard {
            audit: self.clone(),
            completed: true,
            lost: 0,
        };
        let Some(sender) = self.sender.get() else {
            return guard;
        };
        let deadline = Instant::now() + timeout;
        let (tx, rx) = mpsc::sync_channel(1);
        let mut event = Event::Drain(tx);
        let sent = loop {
            match sender.try_send(event) {
                Ok(()) => break true,
                Err(mpsc::TrySendError::Full(returned)) => {
                    event = returned;
                    if Instant::now() >= deadline {
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => break false,
            }
        };
        guard.completed = sent
            && rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_ok();
        if !guard.completed {
            guard.lost = self.metrics.undurable.load(Ordering::Acquire);
            self.metrics
                .dropped
                .fetch_add(guard.lost, Ordering::Relaxed);
        }
        guard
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
pub struct DrainGuard {
    audit: Arc<Audit>,
    pub completed: bool,
    pub lost: u64,
}
impl Drop for DrainGuard {
    fn drop(&mut self) {
        let mut paused = self
            .audit
            .admission
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        *paused -= 1;
        if *paused == 0 {
            if let Some(sender) = self.audit.sender.get() {
                if sender.try_send(Event::Resume).is_err() {
                    self.audit.metrics.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}
/// Clone under state, then wait without it. Keep the guard until exec/exit or
/// abort; late auth-only requests are counted as dropped while paused.
pub fn checkpoint(state: &Arc<Mutex<crate::state::DaemonState>>) -> DrainGuard {
    let audit = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .task_object_audit
        .clone();
    let guard = audit.quiesce(Duration::from_secs(2));
    if !guard.completed {
        eprintln!(
            "cm-daemon: task-object audit drain timed out; dropped {} unconfirmed observations",
            guard.lost
        );
    }
    guard
}
fn complete(metrics: &Metrics, n: u64) -> u64 {
    let previous = metrics
        .undurable
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            Some(v.saturating_sub(n))
        })
        .unwrap();
    previous.min(n)
}

fn coverage_resumed(path: &Path, metrics: &Metrics) {
    use std::io::BufRead;
    let previous = std::fs::File::open(path)
        .ok()
        .and_then(|file| std::io::BufReader::new(file).lines().last())
        .and_then(Result::ok)
        .and_then(|line| serde_json::from_str::<Value>(&line).ok())
        .and_then(|row| {
            row["checkpoint_at"]
                .as_str()
                .or_else(|| row["previous_checkpoint_at"].as_str())
                .map(str::to_owned)
        });
    let started_at = chrono::Utc::now().to_rfc3339();
    write(
        path,
        &json!({"type":"coverage_resumed", "at":started_at,
        "started_at":started_at,"previous_checkpoint_at":previous}),
        MAX_BYTES,
        metrics,
    );
}
fn summary(path: &Path, max: u64, metrics: &Metrics, partial: bool) {
    let counts = {
        let mut c = metrics.counts.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut c.pending)
            .into_values()
            .collect::<Vec<_>>()
    };
    if !counts.is_empty() || partial {
        let agreements = counts.iter().map(|c| c.agreements).sum();
        let at = chrono::Utc::now().to_rfc3339();
        let ok = write(
            path,
            &json!({"type":"summary","at":at,
            "checkpoint_at":if partial { Some(&at) } else { None },
            "interval_seconds":if partial { None } else { Some(3600) },"partial":partial,"counts":counts,
            "dropped_total":metrics.dropped.load(Ordering::Relaxed),
            "write_errors_total":metrics.write_errors.load(Ordering::Relaxed)}),
            max,
            metrics,
        );
        let outstanding = complete(metrics, agreements);
        if !ok {
            metrics.dropped.fetch_add(outstanding, Ordering::Relaxed);
        }
    }
}
fn write(path: &Path, row: &Value, max: u64, metrics: &Metrics) -> bool {
    if let Err(e) = append(path, row, max) {
        metrics.write_errors.fetch_add(1, Ordering::Relaxed);
        eprintln!("cm-daemon: task-object audit write failed: {e}; record={row}");
        false
    } else {
        metrics.written.fetch_add(1, Ordering::Relaxed);
        true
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
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().lines().count(),
            1,
            "only the writer coverage marker, no per-agreement rows"
        );
        assert_eq!(
            audit.health()["counts"][0]["no_item_fallback_agreements"],
            1000
        );
        summary(&path, MAX_BYTES, &audit.metrics, false);
        summary(&path, MAX_BYTES, &audit.metrics, false);
        let rows = std::fs::read_to_string(path).unwrap();
        assert_eq!(rows.lines().count(), 2);
        let value: Value = serde_json::from_str(rows.lines().last().unwrap()).unwrap();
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
    fn planned_shutdown_drains_rows_and_partial_hour_and_abort_resumes_admission() {
        let dir = tempfile::tempdir().unwrap();
        let audit = Arc::new(Audit::default());
        audit.observe(dir.path(), "update_task", "native", true, None);
        audit.observe(
            dir.path(),
            "update_task",
            "native",
            false,
            Some(json!({"old_answer":true,"new_answer":false})),
        );
        let guard = audit.quiesce(Duration::from_secs(1));
        assert!(guard.completed);
        assert_eq!(audit.health()["undurable"], 0);
        let rows = std::fs::read_to_string(dir.path().join("task-object-scope.jsonl")).unwrap();
        assert_eq!(rows.lines().count(), 3);
        let summary: Value = serde_json::from_str(rows.lines().last().unwrap()).unwrap();
        assert_eq!(summary["counts"][0]["no_item_fallback_agreements"], 1);
        assert_eq!(summary["partial"], true);
        drop(guard); // an aborted restart must reopen the observation path
        audit.observe(dir.path(), "update_task", "native", true, None);
        assert!(audit.quiesce(Duration::from_secs(1)).completed);
        assert_eq!(audit.health()["dropped"], 0);
    }
    #[test]
    fn new_writer_records_previous_checkpoint_and_its_coverage_start() {
        let dir = tempfile::tempdir().unwrap();
        let old = Arc::new(Audit::default());
        old.observe(dir.path(), "update_task", "native", true, None);
        let stopped = old.quiesce(Duration::from_secs(1));
        assert!(stopped.completed);
        let path = dir.path().join("task-object-scope.jsonl");
        let before = std::fs::read_to_string(&path).unwrap();
        let checkpoint: Value = serde_json::from_str(before.lines().last().unwrap()).unwrap();
        assert!(checkpoint["checkpoint_at"].is_string());
        let new = Audit::default();
        new.observe(dir.path(), "update_task", "native", true, None);
        new.flush();
        let after = std::fs::read_to_string(&path).unwrap();
        let resumed: Value = serde_json::from_str(after.lines().last().unwrap()).unwrap();
        assert_eq!(resumed["type"], "coverage_resumed");
        assert_eq!(
            resumed["previous_checkpoint_at"],
            checkpoint["checkpoint_at"]
        );
        assert!(
            chrono::DateTime::parse_from_rfc3339(resumed["started_at"].as_str().unwrap()).unwrap()
                >= chrono::DateTime::parse_from_rfc3339(
                    checkpoint["checkpoint_at"].as_str().unwrap()
                )
                .unwrap()
        );
        drop(stopped);
        old.flush();
        let after_abort = std::fs::read_to_string(&path).unwrap();
        let resumed: Value = serde_json::from_str(after_abort.lines().last().unwrap()).unwrap();
        assert_eq!(resumed["type"], "coverage_resumed");
        assert_eq!(
            resumed["previous_checkpoint_at"],
            checkpoint["checkpoint_at"]
        );
    }
    #[test]
    fn checkpoint_releases_state_mutex_while_waiting_for_writer() {
        let state = Arc::new(Mutex::new(crate::state::DaemonState::default()));
        let audit = state.lock().unwrap().task_object_audit.clone();
        let (tx, rx) = mpsc::sync_channel(4);
        audit.sender.set(tx).ok().unwrap();
        let dir = tempfile::tempdir().unwrap();
        audit.observe(dir.path(), "update_task", "native", true, None);
        let other = state.clone();
        let thread = std::thread::spawn(move || checkpoint(&other));
        let Event::Drain(done) = rx.recv_timeout(Duration::from_secs(1)).unwrap() else {
            panic!("expected drain");
        };
        assert!(
            state.try_lock().is_ok(),
            "drain must never wait under daemon state"
        );
        done.send(()).unwrap();
        assert!(thread.join().unwrap().completed);
    }

    #[test]
    fn shutdown_drain_is_bounded_and_counts_queued_rows_and_partial_counters() {
        let dir = tempfile::tempdir().unwrap();
        let audit = Arc::new(Audit::default());
        let (tx, _rx) = mpsc::sync_channel(1);
        audit.sender.set(tx).ok().unwrap();
        audit.observe(dir.path(), "update_task", "native", true, None);
        audit.observe(
            dir.path(),
            "update_task",
            "native",
            false,
            Some(json!({"a":1})),
        );
        let start = Instant::now();
        let guard = audit.quiesce(Duration::from_millis(10));
        assert!(!guard.completed);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(guard.lost, 2);
        assert_eq!(audit.health()["dropped"], 2);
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
