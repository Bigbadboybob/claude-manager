//! One in-flight manifest write. The UI only snapshots typed state; JSON and
//! filesystem work (including fsync) belong to the worker. Completion, never
//! queue acceptance, makes remote sidebar receipts eligible for publication.
use super::*;
use serde_json::Value;
use std::thread::JoinHandle;

pub(super) const SAVE_INTERVAL: Duration = Duration::from_secs(1);
type Receipts = HashMap<String, cm_daemon::sidebar::Receipt>;
struct Completion {
    value: Option<Value>,
    receipts: Option<Receipts>,
    field_bytes: Option<Vec<(String, usize)>>,
    result: std::io::Result<bool>,
}
struct PersistDebug {
    since: Instant,
    pending: HashSet<String>,
    in_flight: HashSet<String>,
    dirty: HashMap<String, u64>,
    writes: HashMap<String, u64>,
    write_count: u64,
    field_bytes: Vec<(String, usize)>,
    initial_fields: Option<std::sync::mpsc::Receiver<Vec<(String, usize)>>>,
}
impl PersistDebug {
    fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let fields = dirs::home_dir().and_then(|p| std::fs::read(p.join(".cm/tui-sessions.json")).ok())
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|value| field_sizes(&value)).unwrap_or_default();
            let _ = tx.send(fields);
        });
        Self { since: Instant::now(), pending: HashSet::new(), in_flight: HashSet::new(),
            dirty: HashMap::new(), writes: HashMap::new(), write_count: 0, field_bytes: Vec::new(), initial_fields: Some(rx) }
    }
}
fn field_sizes(value: &Value) -> Option<Vec<(String, usize)>> {
    value.as_object().map(|fields| fields.iter().map(|(key, value)|
        (key.clone(), serde_json::to_vec(value).map_or(0, |v| v.len()))).collect())
}
pub(super) struct ManifestWriter {
    flight: Option<JoinHandle<Completion>>,
    last_started: Option<Instant>,
    value: Option<Value>,
    pub receipts: Receipts,
    debug: Option<PersistDebug>,
}
impl Default for ManifestWriter {
    fn default() -> Self {
        Self { flight: None, last_started: None, value: None, receipts: Receipts::new(),
            debug: std::env::var_os("CM_TUI_PERSIST_DEBUG").filter(|v| v == "1").map(|_| PersistDebug::new()) }
    }
}
impl ManifestWriter {
    pub fn new(receipts: Receipts) -> Self {
        Self {
            receipts,
            ..Self::default()
        }
    }
    pub fn ready(&self, now: Instant) -> bool {
        self.flight.is_none()
            && self
                .last_started
                .is_none_or(|t| now.duration_since(t) >= SAVE_INTERVAL)
    }
    pub fn note_dirty(&mut self, location: &'static std::panic::Location<'static>) {
        if let Some(debug) = &mut self.debug {
            let cause = format!("{}:{}", location.file(), location.line());
            *debug.dirty.entry(cause.clone()).or_default() += 1;
            debug.pending.insert(cause);
        }
    }
    pub fn report_debug(&mut self) {
        let Some(debug) = &mut self.debug else { return; };
        if debug.since.elapsed() < Duration::from_secs(60) { return; }
        if let Some(rx) = debug.initial_fields.take() {
            if let Ok(fields) = rx.try_recv() { if debug.field_bytes.is_empty() { debug.field_bytes = fields; } }
            else { debug.initial_fields = Some(rx); }
        }
        eprintln!("CM_TUI_PERSIST_DEBUG elapsed_s={:.1} writes={} dirty_calls={:?} writes_by_cause={:?} top_value_bytes={:?}",
            debug.since.elapsed().as_secs_f64(), debug.write_count, debug.dirty, debug.writes, debug.field_bytes);
        debug.since = Instant::now();
        debug.write_count = 0;
        debug.dirty.clear();
        debug.writes.clear();
    }
    pub fn start(&mut self, path: PathBuf, manifest: Manifest, now: Instant) {
        self.start_with(path, manifest, now, App::atomic_write_manifest);
    }
    fn start_with(
        &mut self,
        path: PathBuf,
        manifest: Manifest,
        now: Instant,
        write: impl FnOnce(&Path, &[u8]) -> std::io::Result<()> + Send + 'static,
    ) {
        assert!(self.flight.is_none());
        self.last_started = Some(now);
        let collect_debug = self.debug.is_some();
        if let Some(debug) = &mut self.debug { debug.in_flight = std::mem::take(&mut debug.pending); }
        let previous = self.value.take();
        self.flight = Some(
            std::thread::Builder::new()
                .name("cm-tui-manifest-write".into())
                .spawn(move || {
                    let previous = previous.or_else(|| {
                        std::fs::read(&path)
                            .ok()
                            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    });
                    let mut completion = Completion {
                        value: previous,
                        receipts: None,
                        field_bytes: None,
                        result: Ok(false),
                    };
                    let result = (|| {
                        // Value object keys are canonical: freshly built HashMaps have
                        // random iteration order, which must never manufacture changes.
                        let value =
                            serde_json::to_value(&manifest).map_err(std::io::Error::other)?;
                        if collect_debug {
                            completion.field_bytes = field_sizes(&value);
                        }
                        let changed = completion.value.as_ref() != Some(&value);
                        if changed {
                            let bytes =
                                serde_json::to_vec(&value).map_err(std::io::Error::other)?;
                            if let Some(parent) = path.parent() {
                                std::fs::create_dir_all(parent)?;
                            }
                            write(&path, &bytes)?;
                        }
                        completion.value = Some(value);
                        completion.receipts = Some(manifest.sidebar_receipts);
                        Ok(changed)
                    })();
                    completion.result = result;
                    completion
                })
                .expect("spawn manifest writer"),
        );
    }
    /// Joining is nonblocking during ticks. Only shutdown waits for slow IO.
    pub fn poll(&mut self, wait: bool) -> Option<std::io::Result<bool>> {
        if !wait && !self.flight.as_ref()?.is_finished() {
            return None;
        }
        let flight = self.flight.take()?;
        let done = match flight.join() {
            Ok(done) => done,
            Err(_) => {
                if let Some(debug) = &mut self.debug { debug.pending.extend(debug.in_flight.drain()); }
                return Some(Err(std::io::Error::other("manifest writer panicked")));
            }
        };
        if let Some(debug) = &mut self.debug {
            if let Some(fields) = done.field_bytes { debug.field_bytes = fields; }
            match &done.result {
                Ok(true) => {
                    debug.write_count += 1;
                    for cause in debug.in_flight.drain() { *debug.writes.entry(cause).or_default() += 1; }
                }
                Ok(false) => debug.in_flight.clear(),
                Err(_) => debug.pending.extend(debug.in_flight.drain()),
            }
        }
        self.value = done.value;
        if let Some(receipts) = done.receipts {
            self.receipts = receipts;
        }
        Some(done.result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(view: &str) -> Manifest {
        Manifest {
            view: Some(view.into()),
            ..Default::default()
        }
    }

    #[test]
    fn equal_snapshots_and_random_map_order_never_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut writer = ManifestWriter::default();
        let mut first = snapshot("task");
        first.bindings.insert("a".into(), "w1".into());
        first.bindings.insert("b".into(), "w2".into());
        writer.start(path.clone(), first, Instant::now());
        assert!(writer.poll(true).unwrap().unwrap());
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&path).unwrap().ino()
        };
        let mut equal = snapshot("task");
        equal.bindings.insert("b".into(), "w2".into());
        equal.bindings.insert("a".into(), "w1".into());
        writer.start(path.clone(), equal, Instant::now());
        assert!(!writer.poll(true).unwrap().unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&path).unwrap().ino(), inode);
        }
        // A fresh viewer also compares against its existing on-disk baseline.
        let mut restarted = ManifestWriter::default();
        let manifest = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        restarted.start(path, manifest, Instant::now());
        assert!(!restarted.poll(true).unwrap().unwrap());
    }

    #[test]
    fn diagnostics_count_only_physical_writes_and_keep_dirty_causes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let mut writer = ManifestWriter::default();
        writer.debug = Some(PersistDebug::new());
        writer.note_dirty(std::panic::Location::caller());
        writer.start(path.clone(), snapshot("task"), Instant::now());
        assert!(writer.poll(true).unwrap().unwrap());
        writer.note_dirty(std::panic::Location::caller());
        writer.start(path, snapshot("task"), Instant::now());
        assert!(!writer.poll(true).unwrap().unwrap());
        let debug = writer.debug.as_ref().unwrap();
        assert_eq!(debug.write_count, 1);
        assert_eq!(debug.writes.values().sum::<u64>(), 1);
        assert_eq!(debug.dirty.values().sum::<u64>(), 2);
        assert!(debug.field_bytes.iter().any(|(key, n)| key == "view" && *n > 0));
    }

    #[test]
    fn slow_disk_never_blocks_poll_or_allows_a_second_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let now = Instant::now();
        let ui_thread = std::thread::current().id();
        let mut writer = ManifestWriter::default();
        writer.start_with(path, snapshot("task"), now, move |path, bytes| {
            assert_ne!(std::thread::current().id(), ui_thread);
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            App::atomic_write_manifest(path, bytes)
        });
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            writer.poll(false).is_none(),
            "tick must not join blocked IO"
        );
        assert!(!writer.ready(now + Duration::from_secs(10)));
        release_tx.send(()).unwrap();
        assert!(writer.poll(true).unwrap().unwrap());
        assert!(!writer.ready(now + Duration::from_millis(999)));
        assert!(writer.ready(now + SAVE_INTERVAL));
    }

    #[test]
    fn failed_write_preserves_file_and_withholds_receipts_until_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let original = serde_json::to_vec(&snapshot("status")).unwrap();
        std::fs::write(&path, &original).unwrap();
        let mut writer = ManifestWriter::default();
        let mut changed = snapshot("task");
        changed.sidebar_receipts.insert(
            "w".into(),
            cm_daemon::sidebar::Receipt {
                request_id: "move-1".into(),
                status: "applied".into(),
            },
        );
        writer.start_with(path.clone(), changed.clone(), Instant::now(), |_, _| {
            Err(std::io::Error::other("simulated fsync failure"))
        });
        assert!(writer.poll(true).unwrap().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(writer.receipts.is_empty());
        writer.start(path, changed, Instant::now());
        assert!(writer.poll(true).unwrap().unwrap());
        assert_eq!(writer.receipts["w"].request_id, "move-1");
    }

    fn app() -> App {
        let mut app = App::new(crate::config::Config {
            api_url: String::new(),
            api_token: String::new(),
            gcp_project: String::new(),
            gcp_zone: String::new(),
            repos: HashMap::new(),
        });
        app.sessions_restored = true;
        app
    }

    #[test]
    fn dirty_burst_is_coalesced_and_quit_flushes_latest_snapshot() {
        let _lock = crate::test_support::home_lock();
        let dir = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        let mut app = app();
        app.sidebar_view = SidebarView::Status;
        for _ in 0..100 {
            app.save_session_manifest();
        }
        app.tick_session_manifest();
        // Complete without waiting in the UI loop; this wait is the test's
        // deterministic observation of the first worker result.
        app.complete_manifest_write(true).unwrap();
        assert_eq!(App::load_manifest().view.as_deref(), Some("status"));
        app.sidebar_view = SidebarView::Task;
        for _ in 0..100 {
            app.save_session_manifest();
            app.tick_session_manifest();
        }
        assert!(app.manifest_save_pending.get());
        assert_eq!(App::load_manifest().view.as_deref(), Some("status"));
        app.flush_session_manifest().unwrap();
        assert_eq!(App::load_manifest().view.as_deref(), Some("task"));
        assert!(!app.manifest_save_pending.get());
        drop(app);
        unsafe {
            match previous {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
    }

    #[test]
    fn quit_waits_for_inflight_then_writes_dirty_latest_state() {
        let _lock = crate::test_support::home_lock();
        let dir = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("HOME");
        unsafe {
            std::env::set_var("HOME", dir.path());
        }
        let mut app = app();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        app.manifest_writer.borrow_mut().start_with(
            dir.path().join(".cm/tui-sessions.json"),
            snapshot("status"),
            Instant::now(),
            move |path, bytes| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                App::atomic_write_manifest(path, bytes)
            },
        );
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        app.sidebar_view = SidebarView::Task;
        app.save_session_manifest();
        let release = std::thread::spawn(move || release_tx.send(()).unwrap());
        app.flush_session_manifest().unwrap();
        release.join().unwrap();
        assert_eq!(App::load_manifest().view.as_deref(), Some("task"));
        assert!(app.manifest_writer.borrow().flight.is_none());
        assert!(!app.manifest_save_pending.get());
        drop(app);
        unsafe {
            match previous {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
    }
}
