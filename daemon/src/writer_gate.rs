//! Process-wide PTY-writer gate. Restart hardening /
//! DESIGN_SEAMLESS_RESTART phase 4h (review finding R10, audit gap 6).
//!
//! ## Why this exists
//!
//! The restart barrier's other two halves cover the exit-status path
//! ([`crate::reap_gate`]) and the PTY **output** path
//! ([`crate::reader_gate`]). The PTY **input** path was the last
//! unfenced writer surface (audit gap 6): the coordinator's
//! `wait_quiesced` covers mutating RPC *bodies* via the in-flight
//! mutation counter, but every daemon-side byte that reaches a
//! session's PTY is written OUTSIDE that cover —
//!
//!   - the detached prompt-delivery threads
//!     (`control::methods::spawn_agent_prompt_delivery` /
//!     `spawn_persistent_prompt_delivery`: `start_session`
//!     auto-prompts, agent `send_input`, continuous fires, `/compact`
//!     fires, stuck-run investigator prompts) outlive their dispatch
//!     body by design;
//!   - attach-stream Input frames are written by `handle_connection`'s
//!     long-lived stream loop, which runs AFTER `dispatch_request`
//!     returned its streaming outcome (the P2d scope note);
//!   - the workflow poller's activation drainer
//!     (`workflow::finalize::advance_finalization` + the fresh-reset
//!     `/clear` writes) runs on the poller tick thread.
//!
//! At a re-exec, a thread mid-`write_all` is torn mid-byte-sequence,
//! and a delivery that wrote its prompt body but not its deferred
//! Enter leaves the prompt frozen unsubmitted in the composer —
//! corrupted terminal input no rehydrate can repair (R10). The
//! PTY writes are not idempotent. Normal restarts fence them; accepted
//! agent input has a durable receipt so an interrupted delivery is exposed
//! as uncertain and is never automatically replayed.
//!
//! ## The unit model
//!
//! Two permit shapes, matching the two write shapes in the daemon:
//!
//! - [`write_permit`] — one **single-write unit**: exactly one
//!   `write_all`+`flush`. Acquired *inside*
//!   `session::InputHandle::write_and_stamp`, so every production PTY
//!   write is covered structurally — a future input path cannot
//!   forget the gate any more than it can forget the activity stamp.
//!   This is the whole unit for attach-stream input, the bash
//!   `send_input` path, and each phase-write of the workflow
//!   activation drainer (whose *cross*-write recovery is the durable
//!   `PendingActivation.phase` record — see Scope below).
//! - [`unit_permit`] — one **multi-write delivery unit**: the whole
//!   body → gap → Enter sequence of `deliver_agent_body`. Held across
//!   the unit so a freeze can never land between the body and its
//!   Enter. Inside a held unit, nested [`write_permit`] calls are
//!   no-ops (tracked per-thread), so the funnel's internal
//!   acquisition cannot self-deadlock against a pending freeze.
//!
//! A delivery unit is seconds long (the Enter gap alone is 1.5s), so
//! unlike the twins' microsecond consume/push units, a blocking
//! freeze against a leisurely unit would stall the restart. The gate
//! therefore adds a **pause request** ([`request_pause`]): delivery
//! units check [`pause_requested`] at each step boundary and finish
//! PROMPTLY — after the body, prefer completing the Enter on a short
//! floor over parking mid-prompt; after the Enter, skip the
//! best-effort verify windows. A timed-out underlying PTY worker remains
//! registered even after its caller returns, until the worker exits.
//!
//! ## The freeze protocol (what [`perform_reexec`] does)
//!
//! 1. `wait_quiesced` first: in-flight mutating RPCs (which include
//!    the synchronous bash-input write) drain to zero.
//! 2. [`request_pause`]: new units park at the door (see below), and
//!    in-flight delivery units wrap up promptly at their next step
//!    boundary.
//! 3. [`freeze`]: poll `try_write` until every in-flight permit is
//!    released, bounded by a caller timeout — a wedged `write_all`
//!    (a child that stopped draining its stdin fills the ~64KiB
//!    kernel input buffer and blocks the writer indefinitely) must
//!    ABORT an ordinary restart with `restart_busy`, never hang it. An
//!    explicit forced restart may cross any active writer after the timeout;
//!    receipted input stays uncertain and unreceipted bytes may be lost.
//!    The force snapshot is persisted and exposed by daemon health. The
//!    freeze takes `&PauseGuard` by parameter: polling `try_write`
//!    does not queue as a writer, so WITHOUT the door a steady stream
//!    of fresh permits could starve the poll forever.
//!
//! While an ordinary freeze lives, no registered job or delivery unit is
//! active. A timed-out caller does not imply its worker has stopped.
//! [`write_permit`]/[`unit_permit`] callers arriving
//! under the freeze park (door or read-acquisition) and either
//! proceed after an abort or die with the old image at exec —
//! never-started, never torn. Whether a never-started delivery is
//! retried is its caller's contract: workflow activations re-drive
//! from the durable `PendingActivation.phase` record (the poller
//! re-drives them post-swap), while plain `send_input` auto-prompts
//! and continuous fires use their own receipt and monitor handling; the gate never replays prompt bytes.
//!
//! ## Lock ordering / deadlock-freedom
//!
//! - A permit holder may take: the session's writer mutex, activity
//!   cells, fanout subscriptions (bounded `recv_timeout`), and — on
//!   the poller path — workflow-run flocks *around but never across*
//!   its writes. A permit holder must NEVER acquire the reap gate,
//!   the reader gate, or (transitively) block on the `DaemonState`
//!   mutex while the restart sequence could hold it: the established
//!   `InputHandle` contract (clone the handle out under the state
//!   lock, DROP the lock, then write) is now load-bearing for restart
//!   deadlock-freedom, not just for RPC latency.
//! - The three gates' holder sets are pairwise disjoint (reapers take
//!   only reap permits, readers only reader permits, writers only
//!   writer permits; `handle_session_exit` — the reaper's `on_exit`
//!   body — performs no PTY writes), so the freeze acquisition order
//!   among them is arbitrary and safe. `perform_reexec` takes the
//!   writer freeze FIRST because it is the slow one (up to one
//!   delivery step), keeping the reader-freeze hold — whose duration
//!   bounds how long chatty children can block on full PTY output
//!   buffers — as short as ever.
//! - The door mutex and the pause counter are leaf locks: never held
//!   while acquiring `GATE`, the state mutex, or a writer mutex.
//!
//! ## Scope
//!
//! Covers the PTY **input** byte path only. Exempt by design:
//! - `DaemonSession::resize` — TIOCSWINSZ is an atomic ioctl, not a
//!   tearable byte stream.
//! - `DaemonSession::send_input` — the documented test-only
//!   convenience (all production writes route through `InputHandle`).
//! - manifest.watch / attach-stream *outbound* frames — daemon→client
//!   socket writes, not PTY input; connections drop at exec by
//!   contract.
//! - Workflow activation replay across a crash between a PTY write and
//!   phase persistence is a separate known issue, outside this gate change.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Condvar, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError};
use std::time::{Duration, Instant};

/// The gate. `()` payload — the lock IS the data. `const`-
/// constructible, so plain `static` storage with no lazy-init
/// machinery (the twins' idiom).
static GATE: RwLock<()> = RwLock::new(());

/// The door: parks NEW units while a pause is in effect so the
/// freeze's `try_write` poll cannot be starved by fresh permits.
/// `usize` because tests (and, defensively, overlapping restart
/// attempts) may nest pause requests.
#[derive(Clone)]
struct WriterInfo { uid: Option<String>, path: String, kind: String, receipt: Option<String>, started: Instant }
impl WriterInfo {
    fn json(&self) -> serde_json::Value {
        serde_json::json!({"uid":self.uid,"path":self.path,"kind":self.kind,"delivery_id":self.receipt,"age_ms":self.started.elapsed().as_millis() as u64})
    }
}
struct DoorState { pauses: usize, force_sealed: bool, next: u64, active: HashMap<u64, WriterInfo>, last_timeout: Vec<WriterInfo> }
static DOOR: std::sync::LazyLock<Mutex<DoorState>> = std::sync::LazyLock::new(|| Mutex::new(DoorState { pauses: 0, force_sealed: false, next: 0, active: HashMap::new(), last_timeout: Vec::new() }));
static DOOR_CV: Condvar = Condvar::new();

thread_local! {
    static UNIT_DEPTH: Cell<u32> = const { Cell::new(0) };
    static WRITE_DEPTH: Cell<u32> = const { Cell::new(0) };
    static RECEIPT: RefCell<Option<(String, Option<String>, String)>> = const { RefCell::new(None) };
    static ACTIVE_PATH: RefCell<Option<String>> = const { RefCell::new(None) };
}
/// A delivery worker sets this only after its receipt is durably created.
pub(crate) struct ReceiptScope(Option<(String, Option<String>, String)>);
pub(crate) fn receipt_scope(uid: &str, id: &str, path: &str) -> ReceiptScope {
    ReceiptScope(RECEIPT.with(|slot| slot.replace(Some((uid.to_owned(), Some(id.to_owned()), path.to_owned())))))
}
pub(crate) fn writer_scope(uid: &str, path: &str) -> ReceiptScope {
    ReceiptScope(RECEIPT.with(|slot| slot.replace(Some((uid.to_owned(), None, path.to_owned())))))
}
pub(crate) fn current_receipt() -> Option<String> { RECEIPT.with(|slot| slot.borrow().as_ref().and_then(|x| x.1.clone())) }
impl Drop for ReceiptScope {
    fn drop(&mut self) { RECEIPT.with(|slot| { slot.replace(self.0.take()); }); }
}
fn info(uid: Option<&str>, path: &str, kind: &str) -> WriterInfo {
    let context = RECEIPT.with(|slot| slot.borrow().clone());
    WriterInfo { uid: uid.map(str::to_owned).or_else(|| context.as_ref().map(|x|x.0.clone())),
        path: context.as_ref().map(|x| x.2.clone()).unwrap_or_else(|| path.to_owned()),
        kind: kind.to_owned(), receipt: context.and_then(|x|x.1), started: Instant::now() }
}
fn insert(state: &mut DoorState, writer: WriterInfo) -> u64 {
    state.next = state.next.wrapping_add(1); let id = state.next; state.active.insert(id, writer); id
}
fn door_paused() -> bool { DOOR.lock().unwrap_or_else(|p| p.into_inner()).pauses > 0 }
fn await_door(uid: Option<&str>, path: &str, kind: &str) -> u64 {
    let mut state = DOOR.lock().unwrap_or_else(|p| p.into_inner());
    while state.pauses > 0 { state = DOOR_CV.wait(state).unwrap_or_else(|p| p.into_inner()); }
    insert(&mut state, info(uid, path, kind))
}
fn leave_door(id: Option<u64>) {
    if let Some(id) = id { DOOR.lock().unwrap_or_else(|p| p.into_inner()).active.remove(&id); }
}
/// Registered before a job is queued and removed only after the actual
/// BoundedWriter thread exits write_all, even when its caller times out.
pub(crate) fn begin_job(uid: &str) -> u64 {
    let path = ACTIVE_PATH.with(|slot| slot.borrow().clone()).unwrap_or_else(|| std::thread::current().name().unwrap_or("unknown-input-path").to_owned());
    let mut state = DOOR.lock().unwrap_or_else(|p| p.into_inner());
    let has_permit = UNIT_DEPTH.with(|d| d.get()) > 0 || WRITE_DEPTH.with(|d| d.get()) > 0;
    while state.force_sealed || (state.pauses > 0 && !has_permit) {
        state = DOOR_CV.wait(state).unwrap_or_else(|p| p.into_inner());
    }
    insert(&mut state, info(Some(uid), &path, "pty_job"))
}
pub(crate) fn finish_job(id: u64) { leave_door(Some(id)); }
pub(crate) fn active_writers() -> Vec<serde_json::Value> {
    let state = DOOR.lock().unwrap_or_else(|p| p.into_inner());
    state.active.values().map(WriterInfo::json).collect()
}
/// The pause is held: atomically stop even existing units from starting a new
/// job and snapshot every writer crossed by force. Drop of the pause reopens
/// the door if persistence or a later restart stage aborts.
pub(crate) fn seal_for_force() -> Vec<serde_json::Value> {
    let mut state = DOOR.lock().unwrap_or_else(|p| p.into_inner());
    state.force_sealed = true;
    state.active.values().map(WriterInfo::json).collect()
}
pub(crate) fn persist_force_report(state: &std::sync::Arc<Mutex<crate::state::DaemonState>>, holder_epoch: Option<u64>) -> std::io::Result<Vec<serde_json::Value>> {
    let writers = seal_for_force();
    let root = state.lock().unwrap_or_else(|p| p.into_inner()).messaging_root.clone();
    let report = serde_json::json!({"writers":writers,"forced_at":crate::messaging::now(),"holder_epoch":holder_epoch});
    crate::messaging::atomic_replace(&root.join("restart-writer-report.json"), &report)?;
    for writer in &writers { eprintln!("cm-daemon: force crossing writer uid={} path={} kind={} age_ms={}", writer["uid"], writer["path"], writer["kind"], writer["age_ms"]); }
    Ok(writers)
}
pub(crate) fn last_force_report(root: &std::path::Path) -> Option<serde_json::Value> {
    let path = root.join("restart-writer-report.json");
    let data = std::fs::read(path).ok()?;
    if data.len() > 1024 * 1024 { return None; }
    serde_json::from_slice(&data).ok()
}
/// One forced split attempt owns this report until the old brain exits. A
/// normal return means the attempt aborted; process::exit skips Drop, leaving
/// a pending outcome for the next brain to classify. A superseded attempt
/// never overwrites a newer report.
static FORCE_REPORT_LOCK: Mutex<()> = Mutex::new(());

pub(crate) struct ForceAttemptReport {
    root: std::path::PathBuf,
    report: serde_json::Value,
}
impl ForceAttemptReport {
    pub(crate) fn start(root: std::path::PathBuf, id: &str, epoch: Option<u64>,
        old_sha: Option<String>, target_sha: Option<String>) -> std::io::Result<Self> {
        let report = serde_json::json!({"attempt_id":id, "holder_epoch":epoch,
            "old_sha256":old_sha, "target_sha256":target_sha,
            "old_brain_pid":std::process::id(), "crossed":false,
            "writers":[], "mutations":[], "unpaused_subsystems":[],
            "outcome":"pending", "forced_at":crate::messaging::now()});
        let result = Self { root, report };
        let _lock = FORCE_REPORT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        result.save()?;
        if let Some(startup) = STARTUP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner()).as_mut().filter(|v| v.root == result.root) {
            startup.superseded = true;
        }
        Ok(result)
    }
    fn save_value(&self, report: &serde_json::Value) -> std::io::Result<()> {
        crate::messaging::atomic_replace(&self.root.join("restart-writer-report.json"), report)
    }
    fn save(&self) -> std::io::Result<()> { self.save_value(&self.report) }
    fn ensure_current(&self) -> std::io::Result<()> {
        if last_force_report(&self.root).as_ref().and_then(|r| r["attempt_id"].as_str())
            != self.report["attempt_id"].as_str() {
            return Err(std::io::Error::other("force report superseded by another attempt"));
        }
        Ok(())
    }
    pub(crate) fn record_admission(&mut self, snapshot: &[serde_json::Value]) -> std::io::Result<()> {
        let _lock = FORCE_REPORT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_current()?;
        let mut next = self.report.clone();
        next["admission_snapshot"] = serde_json::json!(snapshot);
        self.save_value(&next)?;
        self.report = next;
        Ok(())
    }
    pub(crate) fn cross_mutations(&mut self, mutations: Vec<serde_json::Value>, subsystems: Vec<String>) -> std::io::Result<()> {
        let _lock = FORCE_REPORT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_current()?;
        let mut next = self.report.clone();
        next["crossed"] = true.into();
        next["mutations"] = mutations.into();
        next["unpaused_subsystems"] = subsystems.into();
        self.save_value(&next)?;
        self.report = next;
        Ok(())
    }
    pub(crate) fn cross_writers(&mut self) -> std::io::Result<()> {
        let _lock = FORCE_REPORT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        self.ensure_current()?;
        let writers = seal_for_force();
        let mut next = self.report.clone();
        next["crossed"] = true.into();
        next["writers"] = writers.clone().into();
        self.save_value(&next)?;
        self.report = next;
        for writer in &writers {
            eprintln!("cm-daemon: force crossing writer uid={} path={} kind={} age_ms={}", writer["uid"], writer["path"], writer["kind"], writer["age_ms"]);
        }
        Ok(())
    }
}
impl Drop for ForceAttemptReport {
    fn drop(&mut self) {
        // Check under the same lock as start/update so a late failed attempt
        // cannot erase a newer one.
        let _lock = FORCE_REPORT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        if last_force_report(&self.root).as_ref().and_then(|r| r["attempt_id"].as_str())
            == self.report["attempt_id"].as_str() {
            self.report["outcome"] = "aborted".into();
            if let Err(e) = self.save() { eprintln!("cm-daemon: cannot record aborted force attempt: {e}"); }
        }
    }
}

pub(crate) fn executable_sha256(path: &std::path::Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 { break; }
        hash.update(&buf[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}
struct StartupOutcome {
    root: std::path::PathBuf,
    report: Option<serde_json::Value>,
    current: bool,
    read_error: Option<String>,
    persist_error: Option<String>,
    superseded: bool,
}
static STARTUP_OUTCOME: Mutex<Option<StartupOutcome>> = Mutex::new(None);

fn read_startup_report(root: &std::path::Path) -> std::io::Result<Option<serde_json::Value>> {
    let path = root.join("restart-writer-report.json");
    match std::fs::metadata(&path) {
        Ok(meta) if meta.len() > 1024 * 1024 => return Err(std::io::Error::other("force report exceeds size limit")),
        Ok(_) => {},
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    #[cfg(feature = "restart-test-hooks")]
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static FAILURES: std::sync::OnceLock<AtomicUsize> = std::sync::OnceLock::new();
        let failures = FAILURES.get_or_init(|| AtomicUsize::new(
            std::env::var("CM_TEST_OUTCOME_READ_FAILURES").ok().and_then(|v| v.parse().ok()).unwrap_or(0)));
        let released = std::env::var_os("CM_TEST_OUTCOME_READ_RELEASE").is_some_and(|p| std::path::Path::new(&p).exists());
        if !released && failures.fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_sub(1)).is_ok() {
            return Err(std::io::Error::other("injected outcome read failure"));
        }
    }
    let bytes = std::fs::read(path)?;
    serde_json::from_slice(&bytes).map(Some).map_err(std::io::Error::other)
}

fn classify_startup(mut report: serde_json::Value, epoch: Option<u64>, sha: Option<&str>, attempt: Option<&str>) -> (serde_json::Value, bool) {
    let current = match epoch {
        Some(epoch) => report["holder_epoch"].as_u64() == Some(epoch),
        None => attempt.is_some() && report["attempt_id"].as_str() == attempt,
    };
    report["outcome"] = force_outcome(&report, epoch, sha, attempt).into();
    report["observed_holder_epoch"] = serde_json::json!(epoch);
    report["observed_sha256"] = serde_json::json!(sha);
    (report, current)
}

/// Capture process identity once, then retry unreadable report and outcome
/// persistence with bounded backoff. Later attempts supersede this worker.
pub(crate) fn finalize_force_report(root: &std::path::Path, epoch: Option<u64>, attempt: Option<&str>) -> std::io::Result<()> {
    let _lock = FORCE_REPORT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let initial = read_startup_report(root);
    if matches!(&initial, Ok(None)) { return Ok(()); }
    if matches!(&initial, Ok(Some(r)) if r["outcome"] != "pending") { return Ok(()); }
    let sha = executable_sha256(std::path::Path::new("/proc/self/exe")).ok();
    let attempt = attempt.map(str::to_owned);
    let root = root.to_path_buf();
    let (initial_report, current, read_error) = match initial {
        Ok(Some(report)) => { let (r, c) = classify_startup(report, epoch, sha.as_deref(), attempt.as_deref()); (Some(r), c, None) },
        Err(e) => (None, false, Some(e.to_string())),
        Ok(None) => unreachable!(),
    };
    *STARTUP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner()) = Some(StartupOutcome {
        root: root.clone(), report: initial_report.clone(), current, read_error, persist_error: None, superseded: false,
    });
    let spawn = std::thread::Builder::new().name("cm-force-report-save".into()).spawn(move || {
        let mut report = initial_report;
        if report.is_none() {
            for attempt_no in 1..5 {
                std::thread::sleep(Duration::from_secs(1 << (attempt_no - 1)));
                let _lock = FORCE_REPORT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
                if STARTUP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner()).as_ref().is_some_and(|v| v.superseded) { return; }
                match read_startup_report(&root) {
                    Ok(Some(value)) if value["outcome"] == "pending" => {
                        let (value, current) = classify_startup(value, epoch, sha.as_deref(), attempt.as_deref());
                        if let Some(slot) = STARTUP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                            slot.report = Some(value.clone()); slot.current = current; slot.read_error = None;
                        }
                        report = Some(value); break;
                    }
                    Ok(_) => {
                        if let Some(slot) = STARTUP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner()).as_mut() { slot.read_error = None; }
                        return;
                    }
                    Err(e) => {
                        if let Some(slot) = STARTUP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner()).as_mut() { slot.read_error = Some(e.to_string()); }
                    }
                }
            }
            if report.is_none() {
                let error = STARTUP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner()).as_ref().and_then(|v| v.read_error.clone()).unwrap_or_else(|| "outcome read failed".into());
                eprintln!("cm-daemon: force outcome read failed after retries: {error}");
                return;
            }
        }
        let report = report.expect("classified report");
        #[cfg(feature = "restart-test-hooks")]
        let mut injected_failures: usize = std::env::var("CM_TEST_OUTCOME_PERSIST_FAILURES").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut last_error = None;
        for attempt_no in 0..5 {
            if attempt_no > 0 { std::thread::sleep(Duration::from_secs(1 << (attempt_no - 1))); }
            let result = {
                let _lock = FORCE_REPORT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
                if STARTUP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner()).as_ref().is_some_and(|v| v.superseded) { return; }
                let read_current = std::fs::read(root.join("restart-writer-report.json"))
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).map_err(std::io::Error::other));
                match read_current {
                    Err(error) => Err(error),
                    Ok(current) => {
                        if current["attempt_id"] != report["attempt_id"] { return; }
                        if current["outcome"] != "pending" && current["outcome"] != report["outcome"] { return; }
                        #[cfg(feature = "restart-test-hooks")]
                        if injected_failures > 0 {
                            injected_failures -= 1;
                            Err(std::io::Error::other("injected outcome persistence failure"))
                        } else { crate::messaging::atomic_replace(&root.join("restart-writer-report.json"), &report) }
                        #[cfg(not(feature = "restart-test-hooks"))]
                        { crate::messaging::atomic_replace(&root.join("restart-writer-report.json"), &report) }
                    }
                }
            };
            match result { Ok(()) => return, Err(e) => last_error = Some(e.to_string()) }
        }
        let message = last_error.unwrap_or_else(|| "outcome persistence failed".into());
        eprintln!("cm-daemon: force outcome persistence failed after retries: {message}");
        let mut slot = STARTUP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(current) = slot.as_mut().filter(|v| v.root == root && v.report.as_ref().is_some_and(|r| r["attempt_id"] == report["attempt_id"])) {
            current.persist_error = Some(message);
        }
    });
    if let Err(e) = spawn {
        let message = format!("cannot spawn outcome recovery worker: {e}");
        eprintln!("cm-daemon: {message}");
        if let Some(slot) = STARTUP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner()).as_mut() { slot.persist_error = Some(message); }
    }
    Ok(())
}

/// Use only the classification captured by this startup; report read errors
/// even if the disk record is temporarily unavailable.
pub(crate) fn force_report_health(root: &std::path::Path) -> (Option<serde_json::Value>, Option<String>, Option<String>) {
    let disk = last_force_report(root);
    let slot = STARTUP_OUTCOME.lock().unwrap_or_else(|p| p.into_inner());
    let startup = slot.as_ref().filter(|v| v.root == root && !v.superseded);
    let matches = startup.and_then(|v| v.report.as_ref()).is_some_and(|v| disk.as_ref().map_or(true, |r| r["attempt_id"] == v["attempt_id"]));
    let mut report = if matches { startup.and_then(|v| v.report.clone()) } else { disk };
    if let Some(value) = report.as_mut() { value["current"] = (matches && startup.is_some_and(|v| v.current)).into(); }
    let read_error = startup.and_then(|v| v.read_error.clone());
    let persist_error = if matches { startup.and_then(|v| v.persist_error.clone()) } else { None };
    (report, read_error, persist_error)
}

fn force_outcome(report: &serde_json::Value, epoch: Option<u64>, current: Option<&str>, attempt: Option<&str>) -> &'static str {
    let target = report["target_sha256"].as_str();
    let old = report["old_sha256"].as_str();
    let identity_matches = match epoch {
        Some(epoch) => report["holder_epoch"].as_u64() == Some(epoch),
        None => report["holder_epoch"].is_null() && attempt.is_some() && report["attempt_id"].as_str() == attempt,
    };
    if identity_matches && target.is_some() && old.is_some() && target != old && current == target { "committed" } else { "uncertain" }
}

pub(crate) fn note_timeout() {
    let mut state = DOOR.lock().unwrap_or_else(|p| p.into_inner());
    state.last_timeout = state.active.values().cloned().collect();
}
pub(crate) fn clear_timeout() { DOOR.lock().unwrap_or_else(|p| p.into_inner()).last_timeout.clear(); }
pub(crate) fn health() -> serde_json::Value {
    let state = DOOR.lock().unwrap_or_else(|p| p.into_inner());
    serde_json::json!({"active":state.active.values().map(WriterInfo::json).collect::<Vec<_>>(),
        "last_timeout":state.last_timeout.iter().map(WriterInfo::json).collect::<Vec<_>>()})
}

fn read_gate() -> RwLockReadGuard<'static, ()> {
    // Poisoning ignored (`into_inner`), same rationale as the twins:
    // the payload is `()`, so a panicking holder leaves nothing
    // inconsistent, and refusing to write over a poisoned gate would
    // wedge every prompt delivery forever — strictly worse.
    GATE.read().unwrap_or_else(|p| p.into_inner())
}

/// Is a restart pause in effect? Delivery units poll this at each
/// step boundary (post-body, post-gap, each verify window) and finish
/// promptly when set — see the module docs' unit model.
pub fn pause_requested() -> bool {
    door_paused()
}

/// RAII pause request. While any guard lives, [`pause_requested`] is
/// true and NEW units park at the door; in-flight units are asked (by
/// their own step-boundary polls) to wrap up promptly. Dropping the
/// last guard reopens the door and wakes every parked unit — the
/// abort path's "indistinguishable from before" restore.
pub struct PauseGuard {
    _private: (),
}

/// Request the pause. Taken by `perform_reexec` AFTER `wait_quiesced`
/// succeeds (taking it before would deadlock-shape the barrier: an
/// in-flight mutating dispatch parked at the door could never return,
/// so the counter could never reach zero) and held across the freeze
/// and the exec attempt.
pub fn request_pause() -> PauseGuard {
    let mut n = DOOR.lock().unwrap_or_else(|p| p.into_inner());
    n.pauses += 1;
    PauseGuard { _private: () }
}

impl Drop for PauseGuard {
    fn drop(&mut self) {
        let mut n = DOOR.lock().unwrap_or_else(|p| p.into_inner());
        n.pauses = n.pauses.saturating_sub(1);
        if n.pauses == 0 {
            n.force_sealed = false;
            DOOR_CV.notify_all();
        }
    }
}

/// Shared permit for one SINGLE-WRITE unit (one `write_all`+`flush`).
/// Acquired inside `InputHandle::write_and_stamp`; a no-op when the
/// calling thread already holds a [`unit_permit`] (see `UNIT_DEPTH`).
pub struct WritePermit {
    _guard: Option<RwLockReadGuard<'static, ()>>,
    registration: Option<u64>,
    previous_path: Option<String>,
}

/// Acquire a single-write permit. Parks at the door while a pause is
/// requested, then blocks while a [`freeze`] is held (that block is
/// the point — the write waits out the handoff window, then either
/// proceeds post-abort or dies with the old image at exec).
pub fn write_permit() -> WritePermit {
    write_permit_for(None, "single_write")
}
pub(crate) fn write_permit_for(uid: Option<&str>, path: &str) -> WritePermit {
    if UNIT_DEPTH.with(|d| d.get()) > 0 {
        return WritePermit { _guard: None, registration: None, previous_path: None };
    }
    let registration = await_door(uid, path, "permit");
    let guard = read_gate();
    WRITE_DEPTH.with(|d| d.set(d.get() + 1));
    let previous_path = ACTIVE_PATH.with(|slot| slot.replace(Some(path.to_owned())));
    WritePermit {
        _guard: Some(guard),
        registration: Some(registration),
        previous_path,
    }
}
impl Drop for WritePermit {
    fn drop(&mut self) {
        if self.registration.is_some() {
            WRITE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
            ACTIVE_PATH.with(|slot| { slot.replace(self.previous_path.take()); });
        }
        drop(self._guard.take()); leave_door(self.registration.take());
    }
}

/// Shared permit for one MULTI-WRITE delivery unit (body → gap →
/// Enter). Held by the delivery thread across the whole unit; nested
/// [`write_permit`] acquisitions on the same thread become no-ops.
pub struct WriterUnitPermit {
    _guard: Option<RwLockReadGuard<'static, ()>>,
    registration: Option<u64>,
    previous_path: Option<String>,
}

/// Acquire a delivery-unit permit. Same door/freeze semantics as
/// [`write_permit`]; nested acquisition on a thread already inside a
/// unit is a no-op (the outer unit's guard covers it).
///
/// The holder's obligation: poll [`pause_requested`] at every step
/// boundary and finish the unit promptly under a pause — never park
/// between the first and last byte (see `deliver_agent_body`).
pub fn unit_permit() -> WriterUnitPermit {
    unit_permit_for(None, "delivery_unit")
}
pub(crate) fn unit_permit_for(uid: Option<&str>, path: &str) -> WriterUnitPermit {
    if UNIT_DEPTH.with(|d| d.get()) > 0 {
        UNIT_DEPTH.with(|d| d.set(d.get() + 1));
        return WriterUnitPermit { _guard: None, registration: None, previous_path: None };
    }
    let registration = await_door(uid, path, "unit");
    let guard = read_gate();
    UNIT_DEPTH.with(|d| d.set(d.get() + 1));
    let previous_path = ACTIVE_PATH.with(|slot| slot.replace(Some(path.to_owned())));
    WriterUnitPermit {
        _guard: Some(guard),
        registration: Some(registration),
        previous_path,
    }
}

impl Drop for WriterUnitPermit {
    fn drop(&mut self) {
        UNIT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        if self.registration.is_some() { ACTIVE_PATH.with(|slot| { slot.replace(self.previous_path.take()); }); }
        drop(self._guard.take());
        leave_door(self.registration.take());
    }
}

/// Exclusive freeze held by the restart coordinator for the handoff
/// window. While it lives, no thread is between the first and last
/// byte of any PTY-input unit. Dropping it thaws the writers (abort
/// path; the commit path is the exec, which never returns).
#[derive(Debug)]
pub struct WriterFreeze {
    _guard: RwLockWriteGuard<'static, ()>,
}

/// [`freeze`] failure: some writer unit did not finish within the
/// timeout — most plausibly a `write_all` wedged against a full PTY
/// input buffer (child stopped draining stdin). Renders into the
/// design's `restart_busy` abort class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriterFreezeTimedOut {
    pub waited: Duration,
}

impl fmt::Display for WriterFreezeTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "restart_busy: PTY writer gate not quiesced after {:?} — a \
             prompt-delivery or input write is still in flight (possibly \
             wedged against a full PTY input buffer); the restart aborts \
             rather than tear a delivery unit (R10)",
            self.waited,
        )
    }
}

/// Poll interval for the freeze's `try_write` loop. Coarse enough to
/// be free, fine enough that an uncontended freeze lands promptly.
const FREEZE_POLL: Duration = Duration::from_millis(5);

/// The gate + door are process-global; tests (here AND in other
/// modules — the delivery-shape tests in `control::methods`, the
/// `perform_reexec` wiring test in `reexec`) that hold a pause or a
/// freeze, or assert their ABSENCE, serialize on this so they can't
/// race each other. Holds are kept short so concurrently-running
/// session tests in this binary are only briefly delayed — the
/// twins' idiom.
#[cfg(test)]
pub(crate) static TEST_SERIAL: Mutex<()> = Mutex::new(());

/// Acquire the exclusive freeze, bounded by `timeout`.
///
/// Requires the caller's live [`PauseGuard`] by reference: the door
/// is what guarantees the `try_write` poll converges (new units park;
/// in-flight units — pause-aware by contract — finish within one
/// step window, ~3s worst case). Unlike the twins' blocking
/// `freeze()`, this one is bounded, because a writer unit is NOT
/// structurally bounded: a child that stopped reading its stdin
/// blocks `write_all` indefinitely, and the design's failure-class
/// contract demands `restart_busy` abort-not-hang.
pub fn freeze(
    _pause: &PauseGuard,
    timeout: Duration,
) -> Result<WriterFreeze, WriterFreezeTimedOut> {
    let start = Instant::now();
    loop {
        match GATE.try_write() {
            Ok(g) => {
                if DOOR.lock().unwrap_or_else(|p| p.into_inner()).active.is_empty() {
                    return Ok(WriterFreeze { _guard: g });
                }
                drop(g);
            },
            Err(TryLockError::Poisoned(p)) => {
                let g = p.into_inner();
                if DOOR.lock().unwrap_or_else(|p| p.into_inner()).active.is_empty() {
                    return Ok(WriterFreeze { _guard: g });
                }
                drop(g);
            }
            Err(TryLockError::WouldBlock) => {}
        }
        let waited = start.elapsed();
        if waited >= timeout {
            return Err(WriterFreezeTimedOut { waited });
        }
        std::thread::sleep(FREEZE_POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        TEST_SERIAL.lock().unwrap_or_else(|p| p.into_inner())
    }

    #[test]
    fn startup_health_serves_once_classified_outcome_until_persisted() {
        let root = tempfile::tempdir().unwrap();
        let pending = serde_json::json!({"attempt_id":"startup-a", "outcome":"pending"});
        crate::messaging::atomic_replace(&root.path().join("restart-writer-report.json"), &pending).unwrap();
        let mut classified = pending.clone(); classified["outcome"] = "committed".into();
        let previous = STARTUP_OUTCOME.lock().unwrap().replace(StartupOutcome {
            root: root.path().to_owned(), report: Some(classified), current: true, read_error: None, persist_error: Some("injected".into()), superseded: false,
        });
        let (shown, _, error) = force_report_health(root.path());
        assert_eq!(shown.as_ref().unwrap()["outcome"], "committed");
        assert_eq!(shown.unwrap()["current"], true);
        assert_eq!(error.as_deref(), Some("injected"));
        let later = serde_json::json!({"attempt_id":"later", "outcome":"aborted"});
        crate::messaging::atomic_replace(&root.path().join("restart-writer-report.json"), &later).unwrap();
        let (shown, _, error) = force_report_health(root.path());
        assert_eq!(shown.as_ref().unwrap()["outcome"], "aborted");
        assert_eq!(shown.unwrap()["current"], false);
        assert!(error.is_none());
        *STARTUP_OUTCOME.lock().unwrap() = previous;
    }

    #[test]
    fn force_outcome_requires_distinct_target_sha_and_matching_epoch() {
        let mut r = serde_json::json!({"holder_epoch": 2, "old_sha256":"old", "target_sha256":"new"});
        assert!(classify_startup(r.clone(), Some(2), Some("new"), None).1);
        assert!(!classify_startup(r.clone(), Some(3), Some("new"), None).1);
        assert_eq!(force_outcome(&r, Some(2), Some("new"), None), "committed");
        assert_eq!(force_outcome(&r, Some(2), Some("old"), None), "uncertain");
        assert_eq!(force_outcome(&r, Some(3), Some("new"), None), "uncertain");
        r["old_sha256"] = "new".into();
        assert_eq!(force_outcome(&r, Some(2), Some("new"), None), "uncertain");
    }

    #[test]
    fn startup_read_distinguishes_missing_from_malformed_report() {
        let root = tempfile::tempdir().unwrap();
        assert!(read_startup_report(root.path()).unwrap().is_none());
        std::fs::write(root.path().join("restart-writer-report.json"), b"not-json").unwrap();
        assert!(read_startup_report(root.path()).is_err());
    }

    #[test]
    fn review146_split_orphan_must_be_historical() {
        let report = serde_json::json!({"attempt_id":"a", "holder_epoch":2, "old_sha256":"old", "target_sha256":"new"});
        let (result, current) = classify_startup(report, Some(3), Some("new"), None);
        assert_eq!(result["outcome"], "uncertain");
        assert!(!current, "later split brain must label orphan historical");
    }

    #[test]
    fn monolith_outcome_requires_matching_one_shot_attempt() {
        let r = serde_json::json!({"attempt_id":"attempt-a", "holder_epoch": null, "old_sha256":"old", "target_sha256":"new"});
        assert_eq!(force_outcome(&r, None, Some("new"), Some("attempt-a")), "committed");
        assert_eq!(force_outcome(&r, None, Some("new"), None), "uncertain");
        assert_eq!(force_outcome(&r, None, Some("new"), Some("different")), "uncertain");
        let (_, current) = classify_startup(r, None, Some("new"), None);
        assert!(!current);
    }

    #[test]
    fn force_report_abort_preserves_crossing_and_attempt_identity() {
        let root = tempfile::tempdir().unwrap();
        {
            let mut report = ForceAttemptReport::start(root.path().to_owned(), "attempt-a", Some(2), Some("old".into()), Some("new".into())).unwrap();
            report.cross_mutations(vec![serde_json::json!({"uid":"ts-a", "method":"send_key", "kind":"mutation", "age_ms":42})], vec![]).unwrap();
        }
        let report = last_force_report(root.path()).unwrap();
        assert_eq!(report["attempt_id"], "attempt-a");
        assert_eq!(report["outcome"], "aborted");
        assert_eq!(report["crossed"], true);
        assert_eq!(report["mutations"][0]["uid"], "ts-a");
    }

    #[test]
    fn late_aborted_attempt_does_not_overwrite_newer_report() {
        let root = tempfile::tempdir().unwrap();
        let mut a = ForceAttemptReport::start(root.path().to_owned(), "a", Some(2), None, None).unwrap();
        let b = ForceAttemptReport::start(root.path().to_owned(), "b", Some(2), None, None).unwrap();
        assert!(a.cross_mutations(vec![], vec![]).is_err());
        drop(a);
        assert_eq!(last_force_report(root.path()).unwrap()["attempt_id"], "b");
        assert_eq!(last_force_report(root.path()).unwrap()["outcome"], "pending");
        drop(b);
        assert_eq!(last_force_report(root.path()).unwrap()["outcome"], "aborted");
    }

    #[test]
    fn forced_snapshot_reports_receipted_and_unreceipted_units() {
        let _serial = serial();
        for tracked in [false, true] {
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let _scope = tracked.then(|| receipt_scope("ts-fixture", "durable-fixture", "send_input"));
                let _unit = unit_permit_for(Some("ts-fixture"), "attach_input");
                ready_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            ready_rx.recv().unwrap();
            let pause = request_pause();
            let writers = seal_for_force();
            let entry = writers.iter().find(|w| w["uid"] == "ts-fixture").unwrap();
            assert_eq!(entry["kind"], "unit");
            assert_eq!(entry["delivery_id"].is_string(), tracked);
            release_tx.send(()).unwrap();
            worker.join().unwrap();
            drop(pause);
        }
    }

    /// Permits are shared: concurrent units/writes never serialize
    /// against each other in normal operation.
    #[test]
    fn permits_are_concurrent() {
        let _s = serial();
        let a = unit_permit();
        let t = std::thread::spawn(|| {
            let _b = write_permit();
            let _c = unit_permit();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !t.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            t.is_finished(),
            "second permit blocked while first was held — permits must be shared"
        );
        t.join().unwrap();
        drop(a);
    }

    /// Deliverable: the freeze BLOCKS while a unit is in flight and
    /// is admitted once the unit finishes. (The permit guard is
    /// `!Send`, so the in-flight unit lives on its own thread and is
    /// released by flag.)
    #[test]
    fn freeze_waits_for_in_flight_unit_then_admits() {
        let _s = serial();
        let held = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let held_c = Arc::clone(&held);
        let release_c = Arc::clone(&release);
        let t = std::thread::spawn(move || {
            let _unit = unit_permit();
            held_c.store(true, Ordering::SeqCst);
            while !release_c.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            // `_unit` drops here — the unit finishes.
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !held.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(held.load(Ordering::SeqCst), "unit thread never started");

        let pause = request_pause();
        // With the unit held, a short-bounded freeze must time out.
        let err = freeze(&pause, Duration::from_millis(100))
            .expect_err("freeze must not be granted over an in-flight unit");
        assert!(err.to_string().contains("restart_busy"), "{}", err);

        // Unit finishes; a generous freeze then lands.
        release.store(true, Ordering::SeqCst);
        let frozen = freeze(&pause, Duration::from_secs(10))
            .expect("freeze admitted once the unit dropped");
        t.join().unwrap();
        drop(frozen);
        drop(pause);
    }

    /// Deliverable: the freeze EXCLUDES new units — a unit requested
    /// under a live freeze is not granted until the freeze drops.
    #[test]
    fn freeze_excludes_new_units_until_dropped() {
        let _s = serial();
        let pause = request_pause();
        let frozen = freeze(&pause, Duration::from_secs(5)).expect("uncontended freeze");

        let acquired = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&acquired);
        let t = std::thread::spawn(move || {
            let _p = unit_permit();
            flag.store(true, Ordering::SeqCst);
        });

        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !acquired.load(Ordering::SeqCst),
            "unit_permit() granted while the freeze (and pause door) was held"
        );

        drop(frozen);
        drop(pause); // reopen the door — the abort path's restore
        let deadline = Instant::now() + Duration::from_secs(5);
        while !acquired.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            acquired.load(Ordering::SeqCst),
            "unit_permit() still blocked after freeze + pause dropped"
        );
        t.join().unwrap();
    }

    /// The pause door alone (no freeze yet — the acquisition window)
    /// parks new units, and dropping the pause releases them: the
    /// starvation guard for the freeze's try_write poll, and the
    /// abort path's restore.
    #[test]
    fn pause_parks_new_units_at_the_door() {
        let _s = serial();
        let pause = request_pause();
        assert!(pause_requested());

        let acquired = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&acquired);
        let t = std::thread::spawn(move || {
            let _p = write_permit();
            flag.store(true, Ordering::SeqCst);
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(
            !acquired.load(Ordering::SeqCst),
            "write_permit() passed the door while a pause was requested"
        );

        drop(pause);
        assert!(!pause_requested());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !acquired.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(acquired.load(Ordering::SeqCst), "door never reopened");
        t.join().unwrap();
    }

    /// The reentrancy contract: a thread inside a held unit gets a
    /// NO-OP write_permit — even with a pause requested and a freeze
    /// pending, the nested acquisition must neither park at the door
    /// nor queue behind the pending writer (the self-deadlock this
    /// design exists to rule out: `deliver_agent_body` holds the unit
    /// and every one of its writes goes through `write_and_stamp`,
    /// which acquires internally).
    #[test]
    fn nested_write_permit_inside_unit_is_noop_under_pending_freeze() {
        let _s = serial();
        let unit = unit_permit();
        let pause = request_pause();

        // A freeze attempt is pending on another thread (it will time
        // out — the unit is held for the whole test).
        let freezer = std::thread::spawn(move || {
            let err = freeze(&pause, Duration::from_millis(400))
                .expect_err("unit held for the whole window");
            (pause, err)
        });

        // Nested acquisitions on the unit-holding thread must return
        // immediately despite the door being closed.
        let start = Instant::now();
        let inner_write = write_permit();
        let inner_unit = unit_permit();
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "nested permits must be no-ops inside a held unit"
        );
        drop(inner_unit);
        drop(inner_write);

        let (pause, _err) = freezer.join().unwrap();
        drop(pause);
        drop(unit);
    }

    /// Dropping the outer unit clears the thread-local depth: a LATER
    /// write_permit on the same thread takes a real guard again
    /// (i.e. the no-op path is scoped to the unit, not the thread's
    /// lifetime).
    #[test]
    fn unit_depth_unwinds_on_drop() {
        let _s = serial();
        {
            let _u = unit_permit();
            assert!(UNIT_DEPTH.with(|d| d.get()) == 1);
        }
        assert!(UNIT_DEPTH.with(|d| d.get()) == 0);
        // A real (non-noop) permit is taken now — provable via the
        // freeze being blocked by it.
        let w = write_permit();
        let pause = request_pause();
        let err = freeze(&pause, Duration::from_millis(80))
            .expect_err("post-unit write_permit must hold a real guard");
        assert!(err.waited >= Duration::from_millis(80));
        drop(w);
        drop(pause);
    }
}
