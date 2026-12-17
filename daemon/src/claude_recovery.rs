//! Explicit, operator-confirmed recovery for Claude native background work.
//!
//! The daemon owns all host-local evidence.  Read-only Claude roster and
//! `/proc` probes run outside the global daemon mutex; an effect is admitted
//! only after a durable identity capture, a second identical probe, and a
//! durable checkpoint immediately before each external effect.  Unknown or
//! corrupt evidence is never treated as absence.
//!
//! These reservations serialize CM-controlled lifecycle and input only.
//! Independently launched Claude clients do not hold them: an external change
//! can still occur after the final probe and before `claude stop`. Immediate
//! revalidation and post-stop proof expose but cannot eliminate that window.

use crate::control::protocol::ErrorCode;
use crate::state::DaemonState;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_COMMAND_OUTPUT: u64 = 1024 * 1024;
const MAX_ANCESTRY: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub uid: String,
    pub task_id: Option<String>,
    pub workspace_id: String,
    pub canonical_cwd: String,
    pub daemon_id: String,
    #[serde(serialize_with = "serialize_native_id", deserialize_with = "deserialize_native_id")]
    pub native_session_id: String,
    pub transcript_generation: u64,
    pub holder_incarnation: Option<u64>,
    pub holder_pid: Option<u32>,
    pub holder_start_time: Option<u64>,
    pub child_pid: u32,
    pub child_start_time: u64,
    pub background_pid: u32,
    pub background_start_time: u64,
}

fn serialize_native_id<S: serde::Serializer>(id: &str, serializer: S) -> Result<S::Ok, S::Error> {
    if id.is_empty() { serializer.serialize_none() } else { serializer.serialize_str(id) }
}
fn deserialize_native_id<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Receipt {
    version: u32,
    identity: Identity,
    phase: String,
    updated_at: f64,
}

#[derive(Clone, Debug)]
struct Snapshot {
    identity: Identity,
    worktree: PathBuf,
    /// Native background work (shells, subagents, monitors, workflows).
    /// Session crons are not counted: they are not a native background
    /// session, and a restart hands them back to the agent (#114).
    background_jobs: usize,
    background_complete: bool,
    /// The session crons a restart loses, and the transcript their prompts
    /// are recovered from.
    crons: Vec<crate::agent_state::Cron>,
    transcript: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EffectStep {
    PreHolderRecheck,
    HolderKill,
    PreNativeRecheck,
    NativeStop,
    PostStopProof,
    Revive,
}

#[derive(Debug, PartialEq, Eq)]
enum EffectOutcome {
    Revived,
    Partial(String),
    Unknown(String),
}

fn execute_effect_sequence<C, E>(
    mut checkpoint: C,
    mut effect: E,
) -> EffectOutcome
where
    C: FnMut(&str) -> Result<(), String>,
    E: FnMut(EffectStep) -> Result<(), String>,
{
    if let Err(e) = checkpoint("confirmed") {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = effect(EffectStep::PreHolderRecheck) {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = effect(EffectStep::HolderKill) {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = checkpoint("holder_stopped") {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = checkpoint("native_stop_ready") {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = effect(EffectStep::PreNativeRecheck) {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = effect(EffectStep::NativeStop) {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = effect(EffectStep::PostStopProof) {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = checkpoint("native_stopped") {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = effect(EffectStep::Revive) {
        let _ = checkpoint("partial");
        return EffectOutcome::Partial(e);
    }
    if let Err(e) = checkpoint("revived") {
        return EffectOutcome::Unknown(e);
    }
    EffectOutcome::Revived
}

/// The effect order for a background host inside this session's own
/// process tree: prove and stop the native session while the holder child
/// still anchors its ancestry, prove it gone, then stop the holder and
/// revive. Receipt phases keep their meanings (`reconcile` accepts each of
/// them and re-proves the native stop), only their order differs:
/// `confirmed` → `native_stop_ready` → `native_stopped` → `holder_stopped`
/// → `revived` / `partial`.
fn execute_in_tree_sequence<C, E>(
    mut checkpoint: C,
    mut effect: E,
) -> EffectOutcome
where
    C: FnMut(&str) -> Result<(), String>,
    E: FnMut(EffectStep) -> Result<(), String>,
{
    if let Err(e) = checkpoint("confirmed") {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = effect(EffectStep::PreHolderRecheck) {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = checkpoint("native_stop_ready") {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = effect(EffectStep::NativeStop) {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = effect(EffectStep::PostStopProof) {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = checkpoint("native_stopped") {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = effect(EffectStep::HolderKill) {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = checkpoint("holder_stopped") {
        return EffectOutcome::Unknown(e);
    }
    if let Err(e) = effect(EffectStep::Revive) {
        let _ = checkpoint("partial");
        return EffectOutcome::Partial(e);
    }
    if let Err(e) = checkpoint("revived") {
        return EffectOutcome::Unknown(e);
    }
    EffectOutcome::Revived
}

fn run_sequence<C, E>(in_session_tree: bool, checkpoint: C, effect: E) -> EffectOutcome
where
    C: FnMut(&str) -> Result<(), String>,
    E: FnMut(EffectStep) -> Result<(), String>,
{
    if in_session_tree {
        execute_in_tree_sequence(checkpoint, effect)
    } else {
        execute_effect_sequence(checkpoint, effect)
    }
}

#[derive(Clone, Debug)]
struct BackgroundHost {
    pid: u32,
    start: u64,
    /// The host descends from this session's own CM child. Claude 2.1.3xx
    /// starts a `claude daemon run --origin transient` under the interactive
    /// process, so its bg-pty-host lives inside the CM holder's tree. A
    /// holder kill only SIGKILLs the child (the host is orphaned, not
    /// stopped), so these hosts are stopped BEFORE the holder: see
    /// `execute_in_tree_sequence`.
    in_session_tree: bool,
}

#[derive(Clone, Debug)]
struct Roster {
    rows: Value,
}

fn active() -> &'static Mutex<HashSet<String>> {
    static ACTIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ACTIVE.get_or_init(Default::default)
}

#[derive(Default)]
struct PendingInputs {
    entries: std::collections::HashMap<String, usize>,
    workflow_entries: std::collections::HashMap<String, usize>,
    delivery_ids: std::collections::HashSet<String>,
    sealed: bool,
    last_restart_timeout: Vec<String>,
}
fn pending_inputs() -> &'static Mutex<PendingInputs> {
    static PENDING: OnceLock<Mutex<PendingInputs>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(PendingInputs::default()))
}
pub(crate) struct PendingInput { uid: String, delivery_id: Option<String>, counted: bool }
impl PendingInput {
    pub(crate) fn bind_delivery(&mut self, id: &str) {
        pending_inputs().lock().unwrap_or_else(|p| p.into_inner()).delivery_ids.insert(id.to_owned());
        self.delivery_id = Some(id.to_owned());
    }
}
impl Drop for PendingInput {
    fn drop(&mut self) {
        let mut pending = pending_inputs().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(id) = self.delivery_id.as_ref() { pending.delivery_ids.remove(id); }
        let entries = if self.counted { &mut pending.entries } else { &mut pending.workflow_entries };
        if let Some(count) = entries.get_mut(&self.uid) {
            *count -= 1;
            if *count == 0 { entries.remove(&self.uid); }
        }
    }
}
pub(crate) fn reserve_pending_input(uid: &str) -> Result<PendingInput, &'static str> {
    let mut pending = pending_inputs().lock().unwrap_or_else(|p| p.into_inner());
    if pending.sealed { return Err("daemon restart in progress; retry input"); }
    *pending.entries.entry(uid.to_string()).or_default() += 1;
    Ok(PendingInput { uid: uid.to_string(), delivery_id: None, counted: true })
}
/// Workflow deliveries span deferred ticks. Their actual PTY writes are
/// writer-gated, but the observation period must not hold the restart drain.
pub(crate) fn reserve_workflow_delivery(uid: &str) -> Result<PendingInput, &'static str> {
    let mut pending = pending_inputs().lock().unwrap_or_else(|p| p.into_inner());
    if pending.sealed { return Err("daemon restart in progress; retry input"); }
    *pending.workflow_entries.entry(uid.to_string()).or_default() += 1;
    Ok(PendingInput { uid: uid.to_string(), delivery_id: None, counted: false })
}
pub(crate) fn has_pending_delivery(id: &str) -> bool {
    pending_inputs().lock().unwrap_or_else(|p| p.into_inner()).delivery_ids.contains(id)
}
pub(crate) fn has_pending_input(uid: &str) -> bool {
    let pending = pending_inputs().lock().unwrap_or_else(|p| p.into_inner());
    pending.entries.contains_key(uid) || pending.workflow_entries.contains_key(uid)
}
/// Once the dispatch/subsystem barrier is quiet, seal detached input
/// admission and wait for every previously accepted worker to finish. The
/// fence stays sealed through the writer freeze and is released on abort.
pub(crate) struct PendingInputFence<'a>(&'a Mutex<PendingInputs>);
impl Drop for PendingInputFence<'_> {
    fn drop(&mut self) { self.0.lock().unwrap_or_else(|p| p.into_inner()).sealed = false; }
}
pub(crate) fn restart_input_health() -> serde_json::Value {
    let pending = pending_inputs().lock().unwrap_or_else(|p| p.into_inner());
    serde_json::json!({"last_timeout_sessions":pending.last_restart_timeout,
        "force_available":true,"active_sessions":pending.entries.len()})
}
pub(crate) fn drain_pending_inputs(timeout: Duration, force: bool) -> Result<PendingInputFence<'static>, Vec<String>> {
    drain_registry(pending_inputs(), timeout, force)
}
fn drain_registry(registry: &Mutex<PendingInputs>, timeout: Duration, force: bool) -> Result<PendingInputFence<'_>, Vec<String>> {
    {
        let mut pending = registry.lock().unwrap_or_else(|p| p.into_inner());
        if pending.sealed { return Err(vec!["input admission already sealed".into()]); }
        pending.sealed = true;
    }
    let fence = PendingInputFence(registry);
    if force {
        eprintln!("cm-daemon: forced restart: unfinished input receipts may become uncertain; no body is replayed");
        return Ok(fence);
    }
    let deadline = Instant::now() + timeout;
    loop {
        let guard = registry.lock().unwrap_or_else(|p| p.into_inner());
        let mut pending: Vec<String> = guard.entries.keys().cloned().collect();
        drop(guard);
        if pending.is_empty() {
            registry.lock().unwrap_or_else(|p| p.into_inner()).last_restart_timeout.clear();
            return Ok(fence);
        }
        if Instant::now() >= deadline {
            pending.sort();
            registry.lock().unwrap_or_else(|p| p.into_inner()).last_restart_timeout = pending.clone();
            return Err(pending);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn gates() -> &'static Mutex<std::collections::HashMap<String, std::sync::Weak<RwLock<()>>>> {
    static GATES: OnceLock<Mutex<std::collections::HashMap<String, std::sync::Weak<RwLock<()>>>>> = OnceLock::new();
    GATES.get_or_init(Default::default)
}

pub(crate) fn lifecycle_gate(uid: &str) -> Arc<RwLock<()>> {
    let mut all = gates().lock().unwrap_or_else(|p| p.into_inner());
    if let Some(existing) = all.get(uid).and_then(std::sync::Weak::upgrade) {
        return existing;
    }
    all.retain(|_, value| value.strong_count() > 0);
    let value = Arc::new(RwLock::new(()));
    all.insert(uid.to_string(), Arc::downgrade(&value));
    value
}

thread_local! {
    static INTERNAL: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static READ_CONTEXT: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

pub(crate) struct Reservation {
    uid: String,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        active().lock().unwrap_or_else(|p| p.into_inner()).remove(&self.uid);
    }
}

pub(crate) struct InternalGuard {
    uid: String,
}

impl Drop for InternalGuard {
    fn drop(&mut self) {
        INTERNAL.with(|set| {
            set.borrow_mut().remove(&self.uid);
        });
    }
}

pub(crate) fn internal(uid: &str) -> InternalGuard {
    INTERNAL.with(|set| {
        set.borrow_mut().insert(uid.to_string());
    });
    InternalGuard { uid: uid.to_string() }
}

pub(crate) fn internal_active(uid: &str) -> bool {
    INTERNAL.with(|set| set.borrow().contains(uid))
}

pub(crate) struct ReadContextGuard {
    uid: String,
}

impl Drop for ReadContextGuard {
    fn drop(&mut self) {
        READ_CONTEXT.with(|set| {
            set.borrow_mut().remove(&self.uid);
        });
    }
}

pub(crate) fn read_context(uid: &str) -> ReadContextGuard {
    READ_CONTEXT.with(|set| {
        set.borrow_mut().insert(uid.to_string());
    });
    ReadContextGuard { uid: uid.to_string() }
}

pub(crate) fn read_context_active(uid: &str) -> bool {
    READ_CONTEXT.with(|set| set.borrow().contains(uid))
}

pub(crate) fn in_progress(uid: &str) -> bool {
    active().lock().unwrap_or_else(|p| p.into_inner()).contains(uid)
}

/// Lifecycle admissions call this before they mint/rebind a UID.  A durable
/// offered/confirmed/unknown receipt fences the UID after a daemon restart;
/// only an explicit operator reconciliation path may clear it later.
pub(crate) fn admission_blocked(uid: &str) -> bool {
    if in_progress(uid) {
        return true;
    }
    match load_receipt(uid) {
        Ok(Some(r)) => !matches!(r.phase.as_str(), "revived" | "failed"),
        Ok(None) => false,
        Err(_) => true,
    }
}

pub(crate) fn admission_refusal(uid: &str) -> Option<String> {
    if internal_active(uid) {
        return None;
    }
    admission_blocked(uid).then(|| {
        format!(
            "session '{}' has a pending or unknown native background recovery; reconcile it before lifecycle changes",
            uid
        )
    })
}

fn receipt_path(uid: &str) -> Option<PathBuf> {
    if uid.is_empty()
        || uid.len() > 128
        || !uid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(crate::path::dot_cm_dir().join(format!("daemon-claude-background-recovery-{uid}.json")))
}

fn load_receipt(uid: &str) -> io::Result<Option<Receipt>> {
    let Some(path) = receipt_path(uid) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid session uid"));
    };
    match fs::read(path) {
        Ok(bytes) => {
            let receipt: Receipt = serde_json::from_slice(&bytes)
                .map_err(|e| io::Error::other(format!("invalid recovery receipt: {e}")))?;
            if receipt.version != 1 || !receipt.updated_at.is_finite() {
                return Err(io::Error::other("unsupported recovery receipt"));
            }
            Ok(Some(receipt))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn save_receipt(uid: &str, receipt: &Receipt) -> io::Result<()> {
    let path = receipt_path(uid).ok_or_else(|| io::Error::other("invalid session uid"))?;
    crate::state::write_json_atomic(&path, &serde_json::to_string(receipt)?, true)
}

fn now() -> f64 {
    crate::control::methods::now_unix_f64()
}

fn daemon_identity() -> Result<String, String> {
    let path = crate::path::dot_cm_dir().join("daemon-identity");
    if let Ok(value) = fs::read_to_string(&path) {
        let value = value.trim().to_string();
        if !value.is_empty() {
            return Ok(value);
        }
    }
    fs::create_dir_all(path.parent().ok_or_else(|| "daemon identity has no parent".to_string())?)
        .map_err(|e| format!("create daemon identity directory: {e}"))?;
    let candidate = uuid::Uuid::new_v4().to_string();
    match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(mut file) => {
            use std::io::Write;
            file.write_all(candidate.as_bytes()).map_err(|e| format!("write daemon identity: {e}"))?;
            file.sync_all().map_err(|e| format!("sync daemon identity: {e}"))?;
            Ok(candidate)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => fs::read_to_string(&path)
            .map(|value| value.trim().to_string())
            .map_err(|e| format!("read daemon identity after race: {e}")),
        Err(e) => Err(format!("create daemon identity: {e}")),
    }
}

fn holder_root_pid() -> Option<u32> {
    crate::holder_mode::global().map(|_| unsafe { libc::getppid() as u32 })
}

fn holder_identity() -> (Option<u32>, Option<u64>) {
    let pid = holder_root_pid();
    let start = pid.and_then(|pid| proc_parts(pid).ok().map(|(_, start)| start));
    (pid, start)
}

fn exact_session_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).ok().is_some_and(|u| u.to_string() == id)
}

fn canonical(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path)
}

fn proc_parts(pid: u32) -> io::Result<(u32, u64)> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let tail = text
        .rsplit_once(") ")
        .ok_or_else(|| io::Error::other("invalid process stat"))?
        .1;
    let fields: Vec<_> = tail.split_whitespace().collect();
    let parent = fields
        .get(1)
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| io::Error::other("invalid process parent"))?;
    let start = fields
        .get(19)
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| io::Error::other("invalid process start"))?;
    Ok((parent, start))
}

fn proc_argv(pid: u32) -> io::Result<Vec<String>> {
    let file = fs::File::open(format!("/proc/{pid}/cmdline"))?;
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        return Err(io::Error::other("process argv too large"));
    }
    bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| {
            String::from_utf8(s.to_vec()).map_err(|_| io::Error::other("invalid process argv"))
        })
        .collect()
}

/// The first arguments of a process, read from at most 4 KiB of its
/// cmdline and decoded lossily. Enough to tell whether it could be a
/// Claude bg-pty-host when its full argv is unreadable.
fn argv_head(pid: u32) -> io::Result<Vec<String>> {
    let file = fs::File::open(format!("/proc/{pid}/cmdline"))?;
    let mut bytes = Vec::new();
    file.take(4096).read_to_end(&mut bytes)?;
    Ok(bytes
        .split(|b| *b == 0)
        .take(2)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect())
}

/// Could a process with these leading arguments be a Claude bg-pty-host?
fn could_be_host(head: &[String]) -> bool {
    is_host_head(head)
}

/// Does this argv start like a Claude bg-pty-host? Two shapes:
///   - `claude bg-pty-host …` as separate arguments;
///   - `"claude bg-pty-host" --bg-pty-host …`: Claude 2.1.3xx rewrites its
///     process title, so argv[0] is ONE string with a space. Missing this
///     shape made every A-R background preflight on a live host answer
///     "identity unavailable or ambiguous" (2026-11-13, Latent-Calibration).
fn is_host_head(argv: &[String]) -> bool {
    fn claude_exe(s: &str) -> bool {
        let exe = Path::new(s).file_name().and_then(|s| s.to_str()).unwrap_or("");
        exe == "claude" || exe.starts_with("claude-")
    }
    let Some(first) = argv.first() else { return false };
    if claude_exe(first) && argv.get(1).map(String::as_str) == Some("bg-pty-host") {
        return true;
    }
    let mut words = first.split_whitespace();
    matches!((words.next(), words.next(), words.next()),
        (Some(exe), Some("bg-pty-host"), None) if claude_exe(exe))
}

fn fresh_argv(argv: &[String]) -> bool {
    let Some(exe) = argv.first().and_then(|s| Path::new(s).file_name()).and_then(|s| s.to_str()) else { return false };
    (exe == "claude" || exe.starts_with("claude-")) && !argv.iter().skip(1).any(|arg| {
        matches!(arg.as_str(), "--resume" | "-r" | "--continue" | "-c")
            || arg.starts_with("--resume=") || arg.starts_with("--continue=")
    })
}

fn fresh_process(pid: u32) -> Result<bool, String> {
    #[cfg(test)]
    if tests::fake_fresh() { return Ok(true); }
    proc_argv(pid).map(|argv| fresh_argv(&argv)).map_err(|e| format!("fresh process argv unavailable: {e}"))
}

fn host_argv_matches(argv: &[String], id: &str) -> bool {
    if !exact_session_id(id) || argv.len() < 3 {
        return false;
    }
    if !is_host_head(argv) {
        return false;
    }
    let mut ids = Vec::new();
    for (n, arg) in argv.iter().enumerate() {
        if arg == "--session-id" {
            let Some(value) = argv.get(n + 1) else { return false };
            ids.push(value.as_str());
        }
        if let Some(value) = arg.strip_prefix("--session-id=") {
            ids.push(value);
        }
    }
    ids == [id]
}

/// Which matching bg-pty-hosts count as this session's background host:
/// `Some(false)` for one outside the CM holder (a detached native `/bg`),
/// `Some(true)` for one under this session's own CM child (Claude's
/// transient daemon), `None` for anything else inside the holder (another
/// session's tree) or without a `claude daemon run` ancestor.
fn accept_host(daemon_ancestor: bool, inside_holder: bool, under_child: bool) -> Option<bool> {
    match (daemon_ancestor, inside_holder, under_child) {
        (false, _, _) => None,
        (true, false, _) => Some(false),
        (true, true, true) => Some(true),
        (true, true, false) => None,
    }
}

fn host_proof(id: &str, holder_pid: Option<u32>, child: (u32, u64)) -> io::Result<BackgroundHost> {
    #[cfg(test)]
    if let Some(host) = tests::fake_host() { return Ok(host); }
    if !exact_session_id(id) {
        return Err(io::Error::other("invalid native session ID"));
    }
    let uid = unsafe { libc::geteuid() };
    let mut matches = Vec::new();
    for item in fs::read_dir("/proc")? {
        let item = item?;
        let Ok(pid) = item.file_name().to_string_lossy().parse::<u32>() else { continue };
        let metadata = match fs::metadata(item.path()) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if metadata.uid() != uid {
            continue;
        }
        let argv = match proc_argv(pid) {
            Ok(argv) => argv,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            // An unrelated process whose argv we cannot fully read (over
            // 64 KiB or not UTF-8) cannot be the host; skipping it keeps
            // one runaway `git grep $(for-each-ref …)` from blocking every
            // A-R on the box (2026-11-13). Only a process that LOOKS like
            // a bg-pty-host stays fatal, since then the proof is unreadable.
            Err(e) => {
                if argv_head(pid).is_ok_and(|head| could_be_host(&head)) {
                    return Err(e);
                }
                continue;
            }
        };
        if !host_argv_matches(&argv, id) {
            continue;
        }
        let (mut parent, start) = proc_parts(pid)?;
        let mut daemon_ancestor = false;
        let mut inside_holder = holder_pid == Some(pid);
        let mut under_child = false;
        for _ in 0..MAX_ANCESTRY {
            if parent <= 1 {
                break;
            }
            if holder_pid == Some(parent) {
                inside_holder = true;
            }
            if child.0 != 0 && parent == child.0 {
                under_child = proc_parts(parent)?.1 == child.1;
            }
            let parent_argv = proc_argv(parent)?;
            let exe = parent_argv
                .first()
                .and_then(|s| Path::new(s).file_name())
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if (exe == "claude" || exe.starts_with("claude-"))
                && parent_argv.get(1).map(String::as_str) == Some("daemon")
                && parent_argv.get(2).map(String::as_str) == Some("run")
            {
                daemon_ancestor = true;
            }
            parent = proc_parts(parent)?.0;
        }
        if let Some(in_session_tree) = accept_host(daemon_ancestor, inside_holder, under_child) {
            matches.push(BackgroundHost { pid, start, in_session_tree });
        }
    }
    if matches.len() != 1 {
        return Err(io::Error::other("background host identity unavailable or ambiguous"));
    }
    Ok(matches.remove(0))
}

fn run_command(cwd: &Path, args: &[&str]) -> io::Result<Vec<u8>> {
    struct ChildGuard(std::process::Child, bool);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if !self.1 {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
    }
    let mut file = tempfile::tempfile()?;
    let mut child = ChildGuard(Command::new("claude")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file.try_clone()?))
        .stderr(Stdio::null())
        .spawn()?, false);
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let status = loop {
        if file.metadata()?.len() > MAX_COMMAND_OUTPUT {
            return Err(io::Error::other("Claude command output too large"));
        }
        if let Some(status) = child.0.try_wait()? {
            child.1 = true;
            break status;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "Claude command timed out"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if !status.success() {
        return Err(io::Error::other("Claude command failed"));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.take(MAX_COMMAND_OUTPUT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_COMMAND_OUTPUT {
        return Err(io::Error::other("Claude command output too large"));
    }
    Ok(bytes)
}

fn roster(cwd: &Path) -> io::Result<Roster> {
    #[cfg(test)]
    if let Some(roster) = tests::fake_roster() { return Ok(roster); }
    let bytes = run_command(cwd, &["agents", "--json"])?;
    let rows: Value = serde_json::from_slice(&bytes)
        .map_err(|e| io::Error::other(format!("invalid Claude roster: {e}")))?;
    if !rows.is_array() {
        return Err(io::Error::other("invalid Claude roster"));
    }
    Ok(Roster { rows })
}

fn validated_roster(roster: &Roster) -> io::Result<Vec<(&str, &str, &str)>> {
    let rows = roster
        .rows
        .as_array()
        .ok_or_else(|| io::Error::other("invalid Claude roster"))?;
    let mut validated = Vec::new();
    for row in rows {
        let kind = row.get("kind").and_then(Value::as_str);
        if !matches!(kind, Some("background" | "interactive")) {
            return Err(io::Error::other("Claude roster contains unknown or malformed kind"));
        }
        if kind == Some("interactive") && !row.get("pid").and_then(Value::as_u64).is_some_and(|pid| pid > 0) {
            return Err(io::Error::other("Claude interactive roster PID is missing or invalid"));
        }
        let row_id = row.get("sessionId").and_then(Value::as_str)
            .filter(|id| exact_session_id(id))
            .ok_or_else(|| io::Error::other("Claude roster ID is missing or incomplete"))?;
        let path = row.get("cwd").and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| io::Error::other("Claude roster cwd is missing"))?;
        validated.push((kind.unwrap(), row_id, path));
    }
    Ok(validated)
}

/// The job ID `claude stop` accepts for a native session: Claude 2.1.3xx
/// answers "No job matching" for the full session UUID and wants the
/// roster row's short `id` (the UUID's first 8 hex digits, e.g. `60a104c9`).
/// Falls back to the full UUID when the roster has no such field (older
/// versions accepted it).
fn job_id_from_roster(roster: &Roster, id: &str) -> String {
    roster
        .rows
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row.get("sessionId").and_then(Value::as_str) == Some(id))
        .and_then(|row| row.get("id").and_then(Value::as_str))
        .filter(|job| !job.is_empty() && id.starts_with(*job))
        .unwrap_or(id)
        .to_string()
}

fn native_job_id(cwd: &Path, id: &str) -> String {
    roster(cwd).map(|r| job_id_from_roster(&r, id)).unwrap_or_else(|_| id.to_string())
}

fn roster_match(roster: &Roster, id: &str, cwd: &Path) -> io::Result<bool> {
    if !exact_session_id(id) {
        return Err(io::Error::other("invalid native session ID"));
    }
    let expected = canonical(cwd)?;
    let mut found = 0;
    for (kind, row_id, path) in validated_roster(roster)? {
        if kind != "background" { continue; }
        if row_id != id {
            continue;
        }
        if canonical(Path::new(path))? == expected {
            found += 1;
        } else {
            return Err(io::Error::other("native ID belongs to another workspace"));
        }
    }
    match found {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(io::Error::other("ambiguous background roster")),
    }
}

fn no_prior_native_identity(state: &DaemonState, uid: &str) -> Result<bool, String> {
    let record = crate::resume_identity::lookup_uid(state, uid)
        .map_err(|e| format!("resume identity archive unavailable: {e}"))?;
    Ok(record.is_some_and(|r| r.entry.generation == 0 && r.entry.transcript_id.is_none()
        && r.entry.transcript_path.is_none() && r.transcript_ids.is_empty()))
}

fn genuinely_fresh_live(state: &DaemonState, uid: &str, pid: u32) -> Result<bool, String> {
    if state.recently_exited.iter().any(|t| t.session_uid == uid) || !no_prior_native_identity(state, uid)? {
        return Ok(false);
    }
    let record = crate::resume_identity::lookup_uid(state, uid)
        .map_err(|e| format!("resume identity archive unavailable: {e}"))?;
    let Some(session) = state.sessions.get(uid) else { return Ok(false) };
    let input_seen = session.last_input_at.lock().unwrap_or_else(|p| p.into_inner()).is_some()
        || session.last_operator_input_at.lock().unwrap_or_else(|p| p.into_inner()).is_some();
    Ok(!input_seen && record.is_some_and(|r| r.entry.last_exit.is_none()) && fresh_process(pid)?)
}

fn fresh_roster_clear(roster: &Roster, child_pid: u32) -> io::Result<bool> {
    let rows = validated_roster(roster)?;
    if rows.iter().any(|(kind, _, _)| *kind == "background") { return Ok(false); }
    Ok(!roster.rows.as_array().unwrap().iter().any(|row|
        row["kind"] == "interactive" && row["pid"].as_u64() == Some(child_pid as u64)))
}

fn snapshot(state: &DaemonState, uid: &str) -> Result<Snapshot, String> {
    let Some(session) = state.sessions.get(uid) else {
        let tomb = state
            .recently_exited
            .iter()
            .find(|t| t.session_uid == uid);
        let Some(tomb) = tomb else {
            let record = crate::resume_identity::lookup_uid(state, uid)
                .map_err(|e| format!("resume identity archive unavailable: {e}"))?
                .ok_or_else(|| format!("session '{uid}' is not known on this daemon"))?;
            let entry = record.entry;
            if entry.session_type != "claude-code" {
                return Err("background recovery is only supported for Claude sessions".into());
            }
            if entry.workflow_run_id.is_some() || entry.continuous_task_id.is_some() {
                return Err("session lifecycle is owned by workflow/continuous supervision".into());
            }
            let cwd = canonical(&record.worktree_path).map_err(|e| format!("canonical cwd: {e}"))?;
            let native_session_id = match entry.transcript_id.clone() {
                Some(id) if exact_session_id(&id) => id,
                None if no_prior_native_identity(state, uid)? => String::new(),
                _ => return Err("archived session has no unambiguous native transcript identity".into()),
            };
            return Ok(Snapshot {
                identity: Identity {
                    uid: uid.to_string(), task_id: entry.task_id,
                    workspace_id: record.workspace_id, canonical_cwd: cwd.to_string_lossy().into_owned(),
                    daemon_id: daemon_identity()?, native_session_id,
                    transcript_generation: entry.generation, holder_incarnation: None,
                    holder_pid: None, holder_start_time: None, child_pid: 0, child_start_time: 0,
                    background_pid: 0, background_start_time: 0,
                },
                worktree: cwd, background_jobs: 0, background_complete: false,
                crons: Vec::new(), transcript: None,
            });
        };
        if tomb.session_type != "claude-code" {
            return Err("background recovery is only supported for Claude sessions".into());
        }
        let worktree = tomb
            .worktree_path
            .as_deref()
            .map(PathBuf::from)
            .ok_or_else(|| "exited session has no worktree".to_string())?;
        let cwd = canonical(&worktree).map_err(|e| format!("canonical cwd: {e}"))?;
        let native_session_id = tomb
            .transcript_path
            .as_deref()
            .and_then(crate::session::transcript_id_from_path);
        let native_session_id = match native_session_id {
            Some(id) => id,
            None if tomb.transcript_path.is_none() && no_prior_native_identity(state, uid)? => String::new(),
            _ => return Err("exited session has no unambiguous native transcript identity".into()),
        };
        return Ok(Snapshot {
            identity: Identity {
                uid: uid.to_string(),
                task_id: tomb.task_id.clone(),
                workspace_id: tomb.workspace_id.clone(),
                canonical_cwd: cwd.to_string_lossy().into_owned(),
                daemon_id: daemon_identity()?,
                native_session_id,
                transcript_generation: tomb.generation,
                holder_incarnation: tomb.incarnation,
                holder_pid: None,
                holder_start_time: None,
                child_pid: 0,
                child_start_time: 0,
                background_pid: 0,
                background_start_time: 0,
            },
            worktree: cwd,
            background_jobs: 0,
            background_complete: false,
            crons: Vec::new(),
            transcript: None,
        });
    };
    if session.session_type != "claude-code" {
        return Err("background recovery is only supported for Claude sessions".into());
    }
    let worktree = state
        .workspaces
        .get(&session.workspace_id)
        .and_then(|w| w.worktree_path.clone())
        .ok_or_else(|| "session workspace has no worktree".to_string())?;
    let cwd = canonical(&worktree).map_err(|e| format!("canonical cwd: {e}"))?;
    let native_session_id = session
        .transcript_path
        .as_deref()
        .and_then(crate::session::transcript_id_from_path);
    let native_session_id = match native_session_id {
        Some(id) => id,
        None if session.transcript_path.is_none() && session.generation == 0
            && genuinely_fresh_live(state, uid, session.pid as u32)? => String::new(),
        _ => return Err("session has no unambiguous native transcript identity".into()),
    };
    let child_start_time = crate::adopt::proc_starttime(session.pid as libc::pid_t)
        .map_err(|e| format!("child start time: {e}"))?;
    let (holder_pid, holder_start_time) = holder_identity();
    let agent = crate::agent_state::current(session);
    let identity = Identity {
        uid: uid.to_string(),
        task_id: session.task_id.clone(),
        workspace_id: session.workspace_id.clone(),
        canonical_cwd: cwd.to_string_lossy().into_owned(),
        daemon_id: daemon_identity()?,
        native_session_id,
        transcript_generation: session.generation,
        holder_incarnation: session.holder_incarnation,
        holder_pid,
        holder_start_time,
        child_pid: session.pid as u32,
        child_start_time,
        background_pid: 0,
        background_start_time: 0,
    };
    Ok(Snapshot { identity, worktree: cwd,
        background_jobs: agent.background.jobs.len(),
        background_complete: agent.background.complete && agent.background.observed_at.is_some(),
        transcript: session.transcript_path.clone().map(PathBuf::from),
        crons: agent.background.crons })
}

fn lifecycle_refusal(state: &DaemonState, uid: &str) -> Option<String> {
    if has_pending_input(uid) { return Some("session has an accepted input still being delivered".into()); }
    if state.draining || state.restarting {
        return Some("daemon is draining or restarting".into());
    }
    if let Some(busy) = crate::rotation::busy_message(uid) {
        return Some(busy);
    }
    if crate::handoff::in_progress(uid) && !internal_active(uid) {
        return Some("session handoff is already running".into());
    }
    if !internal_active(uid) && state.resume_claims.contains(&("uid".to_string(), uid.to_string())) {
        return Some("session is already being resumed".into());
    }
    if !internal_active(uid) {
        if let Ok(snap) = snapshot(state, uid) {
            if !snap.identity.native_session_id.is_empty()
                && state.resume_claims.contains(&("claude-code".into(), snap.identity.native_session_id)) {
                return Some("native conversation is already being resumed".into());
            }
        }
    }
    if let Err((_, reason)) = crate::continuous::adoption::session_available(uid) {
        return Some(reason);
    }
    let workflow_owns = |run: &crate::workflow::run::WorkflowRun| run.is_active()
        && run.role_sessions.values().any(|binding| binding.daemon_session_uid.as_deref() == Some(uid));
    if state.workflow_runs.values().any(workflow_owns) {
        return Some("workflow participant owns this lifecycle".into());
    }
    match crate::workflow::run::load_all_strict() {
        Ok(runs) if runs.iter().any(workflow_owns) => return Some("workflow participant owns this lifecycle".into()),
        Err(error) => return Some(format!("workflow ownership unavailable: {error}")),
        _ => {}
    }
    match crate::continuous::task::load_all_strict() {
        Ok(tasks) if tasks.iter().any(|task| task.current_session_uid.as_deref() == Some(uid)
            || task.investigator_uid.as_deref() == Some(uid)) => {
            return Some("continuous-task scheduler owns this lifecycle".into());
        }
        Err(error) => return Some(format!("continuous ownership unavailable: {error}")),
        _ => {}
    }
    if let Some(tomb) = state.recently_exited.iter().find(|t| t.session_uid == uid && !state.sessions.contains_key(uid)) {
        if tomb.workflow_run_id.is_some() || tomb.continuous_task_id.is_some() {
            return Some("session lifecycle is owned by workflow/continuous supervision".into());
        }
    }
    state.sessions.get(uid).and_then(|s| {
        if s.workflow_run_id.is_some() {
            Some("workflow participant owns this lifecycle".into())
        } else if s.continuous_task_id.is_some() {
            Some("continuous-task scheduler owns this lifecycle".into())
        } else {
            None
        }
    })
}

fn same_bound_identity(a: &Identity, b: &Identity) -> bool {
    a.uid == b.uid
        && a.task_id == b.task_id
        && a.workspace_id == b.workspace_id
        && a.canonical_cwd == b.canonical_cwd
        && a.daemon_id == b.daemon_id
        && a.native_session_id == b.native_session_id
        && a.transcript_generation == b.transcript_generation
        && a.holder_incarnation == b.holder_incarnation
        && a.holder_pid == b.holder_pid
        && a.holder_start_time == b.holder_start_time
        && a.child_pid == b.child_pid
        && a.child_start_time == b.child_start_time
}

fn same_stable_identity(a: &Identity, b: &Identity) -> bool {
    a.uid == b.uid
        && a.task_id == b.task_id
        && a.workspace_id == b.workspace_id
        && a.canonical_cwd == b.canonical_cwd
        && a.daemon_id == b.daemon_id
        && a.native_session_id == b.native_session_id
        && a.transcript_generation == b.transcript_generation
        && a.holder_incarnation == b.holder_incarnation
}

/// Called with the daemon state lock held through the holder signal.
pub(crate) fn validate_holder_effect(state: &DaemonState, identity: &Identity) -> Result<(), String> {
    if let Some(reason) = lifecycle_refusal(state, &identity.uid) {
        return Err(reason);
    }
    let current = snapshot(state, &identity.uid)?;
    if !same_bound_identity(&current.identity, identity) {
        return Err("CM session identity changed before holder stop".into());
    }
    Ok(())
}

fn revalidate_bound(state_arc: &Arc<Mutex<DaemonState>>, identity: &Identity) -> Result<(), String> {
    let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(reason) = lifecycle_refusal(&state, &identity.uid) {
        return Err(reason);
    }
    let current = snapshot(&state, &identity.uid)?;
    if !same_bound_identity(&current.identity, identity) {
        return Err("CM session identity changed during recovery".into());
    }
    Ok(())
}

fn revalidate_stable_bound(state_arc: &Arc<Mutex<DaemonState>>, identity: &Identity) -> Result<(), String> {
    let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(reason) = lifecycle_refusal(&state, &identity.uid) {
        return Err(reason);
    }
    let current = snapshot(&state, &identity.uid)?;
    if !same_stable_identity(&current.identity, identity) {
        return Err("durable CM session identity changed during recovery".into());
    }
    Ok(())
}

fn process_gone(pid: u32, start: u64) -> Result<bool, String> {
    match proc_parts(pid) {
        Ok((_, current)) if current == start => Ok(false),
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(format!("background process identity unreadable: {e}")),
    }
}

fn verify_native_stopped(identity: &Identity) -> Result<(), String> {
    if identity.native_session_id.is_empty() { return verify_no_native_background(identity); }
    #[cfg(test)]
    if let Some(result) = tests::fake_post_stop() { return result; }
    let cwd = Path::new(&identity.canonical_cwd);
    let roster = roster(cwd).map_err(|e| format!("Claude roster unavailable after stop: {e}"))?;
    match roster_match(&roster, &identity.native_session_id, cwd) {
        Ok(false) => {}
        Ok(true) => return Err("native background session is still listed after stop".into()),
        Err(e) => return Err(format!("Claude roster unreadable after stop: {e}")),
    }
    if !process_gone(identity.background_pid, identity.background_start_time)? {
        return Err("background host PID/start still exists after stop".into());
    }
    Ok(())
}

fn verify_no_native_background(identity: &Identity) -> Result<(), String> {
    let cwd = Path::new(&identity.canonical_cwd);
    let roster = roster(cwd).map_err(|e| format!("Claude roster unavailable: {e}"))?;
    if identity.native_session_id.is_empty() {
        return if fresh_roster_clear(&roster, identity.child_pid).map_err(|e| format!("Claude roster unreadable: {e}"))? {
            Ok(())
        } else { Err("native roster contains background work or a bound interactive session".into()) };
    }
    match roster_match(&roster, &identity.native_session_id, cwd)
        .map_err(|e| format!("Claude roster unreadable: {e}"))?
    {
        true => Err("native background appeared during guarded normal restart".into()),
        false => Ok(()),
    }
}

pub(crate) fn preflight(state_arc: &Arc<Mutex<DaemonState>>, uid: &str) -> Value {
    let uid = uid.trim();
    if uid.is_empty() {
        return json!({"status":"unavailable","identity":Value::Null,"message":"uid is required"});
    }
    let snap = {
        let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(reason) = lifecycle_refusal(&state, uid) {
            return json!({"status":"unavailable","identity":Value::Null,"message":reason});
        }
        if admission_blocked(uid) {
            return json!({"status":"unavailable","identity":Value::Null,"message":"a recovery receipt is already pending or unknown; reconcile it first"});
        }
        match snapshot(&state, uid) {
            Ok(snap) => snap,
            Err(message) => return json!({"status":"unavailable","identity":Value::Null,"message":message}),
        }
    };
    let roster = match roster(&snap.worktree) {
        Ok(roster) => roster,
        Err(e) => return json!({"status":"unavailable","identity":Value::Null,"message":format!("Claude roster unavailable: {e}")}),
    };
    if snap.identity.native_session_id.is_empty() {
        if snap.identity.child_pid == 0 || !snap.background_complete || snap.background_jobs != 0 {
            return json!({"status":"unavailable","identity":Value::Null,"message":"fresh session needs a complete empty daemon background census"});
        }
        if !fresh_roster_clear(&roster, snap.identity.child_pid).unwrap_or(false) {
            return json!({"status":"unavailable","identity":Value::Null,"message":"fresh session needs a valid native roster without background work"});
        }
        return json!({"status":"normal","identity":snap.identity,"message":"fresh session has no bound identity or background work; guarded restart"});
    }
    let listed = match roster_match(&roster, &snap.identity.native_session_id, &snap.worktree) {
        Ok(value) => value,
        Err(e) => return json!({"status":"unavailable","identity":Value::Null,"message":format!("Claude roster evidence unavailable: {e}")}),
    };
    if !listed {
        if snap.background_jobs != 0 {
            return json!({"status":"unavailable","identity":Value::Null,"message":"daemon reports background work but Claude roster does not prove its identity"});
        }
        return json!({"status":"normal","identity":snap.identity,"message":"no exact native background session is present; captured identity is required for a guarded restart"});
    }
    let host = match host_proof(&snap.identity.native_session_id, snap.identity.holder_pid, (snap.identity.child_pid, snap.identity.child_start_time)) {
        Ok(host) => host,
        Err(e) => return json!({"status":"unavailable","identity":Value::Null,"message":format!("background host evidence unavailable: {e}")}),
    };
    let mut identity = snap.identity;
    identity.background_pid = host.pid;
    identity.background_start_time = host.start;
    let message = if host.in_session_tree {
        "Claude native background work is active in this session's own process tree; confirming stops it first, then restarts the session"
    } else {
        "Claude native background work is active; explicit confirmation is required"
    };
    json!({"status":"offer","identity":identity,"message":message})
}

fn identity_from_value(value: &Value) -> Result<Identity, String> {
    serde_json::from_value(value.clone()).map_err(|e| format!("invalid recovery identity: {e}"))
}

fn mark(uid: &str, identity: &Identity, phase: &str) -> Result<(), String> {
    #[cfg(test)]
    if tests::fail_checkpoint(phase) { return Err(format!("injected checkpoint failure: {phase}")); }
    save_receipt(uid, &Receipt { version: 1, identity: identity.clone(), phase: phase.into(), updated_at: now() })
        .map_err(|e| format!("persist recovery checkpoint: {e}"))
}

fn wait_gone(state_arc: &Arc<Mutex<DaemonState>>, uid: &str) -> Result<(), String> {
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    loop {
        if !state_arc.lock().unwrap_or_else(|p| p.into_inner()).sessions.contains_key(uid) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("managed Claude holder did not exit before timeout".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(crate) fn confirm(
    state_arc: &Arc<Mutex<DaemonState>>,
    identity_value: &Value,
    confirmed: bool,
) -> Result<Value, (ErrorCode, String)> {
    confirm_with_pick(state_arc, identity_value, confirmed, None)
}

/// A model handoff owns this uid already. Use A-R's captured identity,
/// native-background stop/proof sequence and guarded revive for busy Claude.
pub(crate) fn restart_with_model(state: &Arc<Mutex<DaemonState>>, uid: &str, model: &str, effort: Option<&str>) -> Result<Value, (ErrorCode, String)> {
    let _internal = internal(uid);
    let offer = preflight(state, uid);
    if !matches!(offer["status"].as_str(), Some("normal" | "offer")) {
        return Err((ErrorCode::Conflict, offer["message"].as_str().unwrap_or("restart preflight unavailable").into()));
    }
    confirm_with_pick(state, &offer["identity"], true, Some((model, effort)))
}

fn confirm_with_pick(
    state_arc: &Arc<Mutex<DaemonState>>,
    identity_value: &Value,
    confirmed: bool,
    pick: Option<(&str, Option<&str>)>,
) -> Result<Value, (ErrorCode, String)> {
    if !confirmed {
        return Err((ErrorCode::InvalidParams, "explicit confirmation is required".into()));
    }
    let identity = identity_from_value(identity_value)
        .map_err(|e| (ErrorCode::InvalidParams, e))?;
    let uid = identity.uid.clone();
    let recovery_gate = lifecycle_gate(&uid);
    let _recovery_write = recovery_gate.write().unwrap_or_else(|p| p.into_inner());
    // Input handles and ordinary spawns already use this same per-UID gate.
    // Take it before checking identity and retain it through the guarded
    // revive; only the internal revive capability bypasses its own read.
    let input_gate = crate::continuous::retirement::gate(&uid);
    let _input_write = input_gate.write().unwrap_or_else(|p| p.into_inner());
    if let Some(receipt) = load_receipt(&uid)
        .map_err(|e| (ErrorCode::Conflict, format!("recovery receipt unavailable: {e}")))?
    {
        match receipt.phase.as_str() {
            "revived" if receipt.identity == identity => {
                return Ok(json!({"status":"revived","message":"recovery already completed"}));
            }
            "failed" if receipt.identity == identity => {
                return Ok(json!({"status":"partial","message":"recovery was already reconciled as failed"}));
            }
            "revived" | "failed" => { /* a new identity starts a new episode */ }
            phase => {
                return Err((ErrorCode::Conflict, format!("recovery is already journaled in phase '{phase}'")));
            }
        }
    }
    let reservation = {
        let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(reason) = lifecycle_refusal(&state, &uid) {
            return Err((ErrorCode::Conflict, reason));
        }
        let snap = snapshot(&state, &uid).map_err(|e| (ErrorCode::Conflict, e))?;
        if !same_bound_identity(&snap.identity, &identity) {
            return Err((ErrorCode::Conflict, "session identity changed since preflight".into()));
        }
        if in_progress(&uid) {
            return Err((ErrorCode::Conflict, "recovery is already in progress".into()));
        }
        active().lock().unwrap_or_else(|p| p.into_inner()).insert(uid.clone());
        (Reservation { uid: uid.clone() }, snap.crons, snap.transcript)
    };
    let (_reservation, crons, transcript) = reservation;
    let normal_restart = identity.background_pid == 0 && identity.background_start_time == 0;
    let mut in_session_tree = false;
    if !normal_restart {
        let roster_before = roster(Path::new(&identity.canonical_cwd))
            .map_err(|e| (ErrorCode::Conflict, format!("Claude roster unavailable before effect: {e}")))?;
        if !roster_match(&roster_before, &identity.native_session_id, Path::new(&identity.canonical_cwd))
            .map_err(|e| (ErrorCode::Conflict, format!("native identity unavailable before effect: {e}")))?
        {
            return Err((ErrorCode::Conflict, "native background identity disappeared before effect".into()));
        }
        let host = host_proof(&identity.native_session_id, identity.holder_pid, (identity.child_pid, identity.child_start_time))
            .map_err(|e| (ErrorCode::Conflict, format!("background host changed before effect: {e}")))?;
        if host.pid != identity.background_pid || host.start != identity.background_start_time {
            return Err((ErrorCode::Conflict, "background host identity changed before effect".into()));
        }
        in_session_tree = host.in_session_tree;
    }
    revalidate_bound(state_arc, &identity)
        .map_err(|e| (ErrorCode::Conflict, e))?;
    let outcome = run_sequence(
        in_session_tree,
        |phase: &str| mark(&uid, &identity, phase),
        |step: EffectStep| match step {
            EffectStep::PreHolderRecheck => {
                revalidate_bound(state_arc, &identity)?;
                if normal_restart {
                    if identity.native_session_id.is_empty() {
                        let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
                        let snap = snapshot(&state, &uid)?;
                        if !snap.background_complete || snap.background_jobs != 0 {
                            return Err("fresh session background census is incomplete or nonempty".into());
                        }
                    }
                    return verify_no_native_background(&identity);
                }
                let host = host_proof(&identity.native_session_id, identity.holder_pid, (identity.child_pid, identity.child_start_time))
                    .map_err(|e| e.to_string())?;
                if host.pid != identity.background_pid || host.start != identity.background_start_time {
                    return Err("holder/native identity changed before holder stop".into());
                }
                Ok(())
            }
            EffectStep::HolderKill => {
                let live = state_arc.lock().unwrap_or_else(|p| p.into_inner()).sessions.contains_key(&uid);
                if live {
                    crate::control::methods::kill_with_recovery_identity(state_arc, &identity, "background-recovery")?;
                    wait_gone(state_arc, &uid)?;
                }
                Ok(())
            }
            EffectStep::PreNativeRecheck => {
                if normal_restart {
                    revalidate_stable_bound(state_arc, &identity)?;
                    return verify_no_native_background(&identity);
                }
                let roster_after = roster(Path::new(&identity.canonical_cwd))
                    .map_err(|e| format!("native identity unreadable after holder stop: {e}"))?;
                let listed_after = roster_match(&roster_after, &identity.native_session_id, Path::new(&identity.canonical_cwd))
                    .map_err(|e| e.to_string())?;
                let host_after = host_proof(&identity.native_session_id, identity.holder_pid, (identity.child_pid, identity.child_start_time))
                    .map_err(|e| e.to_string())?;
                if !listed_after || host_after.pid != identity.background_pid || host_after.start != identity.background_start_time {
                    return Err("native identity changed after holder stop".into());
                }
                revalidate_stable_bound(state_arc, &identity)
            }
            EffectStep::NativeStop => {
                if normal_restart {
                    return Ok(());
                }
                #[cfg(test)]
                if let Some(result) = tests::fake_stop() { return result; }
                let cwd = Path::new(&identity.canonical_cwd);
                let job = native_job_id(cwd, &identity.native_session_id);
                run_command(cwd, &["stop", &job])
                    .map(|_| ())
                    .map_err(|e| format!("native stop outcome is unknown: {e}"))
            }
            EffectStep::PostStopProof => {
                if normal_restart { Ok(()) } else { verify_native_stopped(&identity) }
            }
            EffectStep::Revive => {
                let _internal = internal(&uid);
                let mut revive_params = json!({
                    "uid": uid,
                    "workspace_id": identity.workspace_id,
                    "worktree_path": identity.canonical_cwd,
                    "session_type": "claude-code",
                    "task_id": identity.task_id,
                    "transcript_id": if identity.native_session_id.is_empty() { Value::Null } else { json!(identity.native_session_id) },
                });
                if let Some((model, effort)) = pick {
                    revive_params["model"] = json!(model);
                    revive_params["model_source"] = json!("explicit");
                    revive_params["capacity_downgrade_owner_locked"] = json!(true);
                    if let Some(effort) = effort { revive_params["effort"] = json!(effort); }
                }
                #[cfg(test)]
                if let Some(result) = tests::fake_revive(&revive_params) { return result; }
                crate::control::methods::revive_session(state_arc, &revive_params)
                    .map(|_| ())
                    .map_err(|(_, e)| e)
            }
        },
    );
    if outcome == EffectOutcome::Revived {
        hand_back_crons(state_arc, &uid, &crons, transcript.as_deref());
    }
    Ok(match outcome {
        EffectOutcome::Revived if normal_restart => json!({"status":"revived","message":"session restarted under the captured CM identity"}),
        EffectOutcome::Revived => json!({"status":"revived","message":"native background stopped and session revived"}),
        EffectOutcome::Partial(message) if normal_restart => json!({"status":"partial","message":format!("guarded session restart failed to revive: {message}")}),
        EffectOutcome::Partial(message) => json!({"status":"partial","message":format!("native background stopped but revive failed: {message}")}),
        EffectOutcome::Unknown(message) => json!({"status":"unknown","message":message}),
    })
}

/// After a restart: the session crons the old process had are gone. Save
/// them (with prompts recovered from the transcript) and tell the agent to
/// re-create them, as a rotation does (#114).
fn hand_back_crons(state_arc: &Arc<Mutex<DaemonState>>, uid: &str, crons: &[crate::agent_state::Cron], transcript: Option<&Path>) {
    if crons.is_empty() {
        return;
    }
    let carried = crate::session_crons::with_prompts(crons, transcript);
    let file = crate::session_crons::save(&state_arc.lock().unwrap_or_else(|p| p.into_inner()), uid, "restart (A-R)", &carried);
    let text = format!(
        "[cm-restart] CM restarted this session (A-R); your conversation is unchanged.{}",
        crate::session_crons::notice(&carried, file.as_deref())
    );
    if !crate::rotation::deliver_resume(state_arc, uid, text) {
        eprintln!("cm-daemon: restart of {uid}: the cron notice was not delivered (session gone)");
    }
}

/// Explicit operator reconciliation.  Preflight is intentionally stateless;
/// only an unknown/partial effect can be cleared here, after fresh negative
/// roster and PID/start evidence. An unreadable source stays fenced for a
/// later operator investigation.
pub(crate) fn reconcile(
    uid: &str,
    identity_value: &Value,
    action: &str,
) -> Result<Value, (ErrorCode, String)> {
    if action != "clear" {
        return Err((ErrorCode::InvalidParams, "action must be clear".into()));
    }
    let identity = identity_from_value(identity_value)
        .map_err(|e| (ErrorCode::InvalidParams, e))?;
    let recovery_gate = lifecycle_gate(uid);
    let _recovery_write = recovery_gate.write().unwrap_or_else(|p| p.into_inner());
    if in_progress(uid) {
        return Err((ErrorCode::Conflict, "recovery effect is still running".into()));
    }
    if identity.uid != uid {
        return Err((ErrorCode::Conflict, "identity uid does not match request uid".into()));
    }
    let receipt = load_receipt(uid)
        .map_err(|e| (ErrorCode::Conflict, format!("recovery receipt unavailable: {e}")))?
        .ok_or_else(|| (ErrorCode::NotFound, "no recovery receipt exists".into()))?;
    if receipt.identity != identity {
        return Err((ErrorCode::Conflict, "recovery identity is stale".into()));
    }
    match (action, receipt.phase.as_str()) {
        ("clear", "confirmed" | "holder_stopped" | "native_stop_ready" | "native_stopped" | "unknown" | "partial") => {
            verify_native_stopped(&identity)
                .map_err(|e| (ErrorCode::Conflict, format!("fresh reconciliation evidence unavailable: {e}")))?;
            mark(uid, &identity, "failed").map_err(|e| (ErrorCode::Conflict, e))?;
            let message = if identity.background_pid == 0 {
                "operator reconciliation proved no matching native background session"
            } else {
                "operator reconciliation proved native work stopped"
            };
            Ok(json!({"status":"cleared","message":message}))
        }
        _ => Err((ErrorCode::Conflict, "receipt phase cannot be reconciled with this action".into())),
    }
}

pub(crate) fn status(uid: &str) -> Result<Value, (ErrorCode, String)> {
    let receipt = load_receipt(uid)
        .map_err(|e| (ErrorCode::Conflict, format!("recovery receipt unavailable: {e}")))?;
    Ok(match receipt {
        Some(receipt) => json!({"status": receipt.phase, "identity": receipt.identity, "message":"durable recovery receipt"}),
        None => json!({"status":"none", "identity":Value::Null, "message":"no durable recovery receipt"}),
    })
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn pending_input_fence_drains_or_aborts_without_losing_admission() {
        let registry = Arc::new(Mutex::new(PendingInputs::default()));
        registry.lock().unwrap().entries.insert("restart-fence-fixture".into(), 1);
        let timed_out = drain_registry(&registry, Duration::from_millis(20), false);
        assert!(matches!(timed_out, Err(ref ids) if ids.iter().any(|id| id == "restart-fence-fixture")));
        assert!(registry.lock().unwrap().last_restart_timeout.iter().any(|id| id == "restart-fence-fixture"));
        let forced = drain_registry(&registry, Duration::ZERO, true).unwrap();
        assert!(registry.lock().unwrap().sealed);
        drop(forced);
        // Timeout aborted the fence, so new work can be accepted again.
        assert!(!registry.lock().unwrap().sealed);
        let other = Arc::clone(&registry);
        let release = std::thread::spawn(move || { std::thread::sleep(Duration::from_millis(80)); other.lock().unwrap().entries.clear(); });
        let fence = drain_registry(&registry, Duration::from_secs(3), false).unwrap();
        assert!(registry.lock().unwrap().sealed);
        drop(fence);
        assert!(!registry.lock().unwrap().sealed);
        release.join().unwrap();

    }

    #[test]
    fn an_unreadable_unrelated_argv_does_not_block_the_host_scan() {
        let git = vec!["git".to_string(), "grep".to_string()];
        assert!(!could_be_host(&git));
        let host = vec!["/usr/bin/claude".to_string(), "bg-pty-host".to_string()];
        assert!(could_be_host(&host));
        let other_claude = vec!["claude".to_string(), "daemon".to_string()];
        assert!(!could_be_host(&other_claude));
        assert!(!could_be_host(&[]));
        let titled = vec!["claude bg-pty-host".to_string(), "--bg-pty-host".to_string()];
        assert!(could_be_host(&titled));
    }

    /// Claude 2.1.3xx's retitled host, argv copied from a live process.
    #[test]
    fn a_retitled_bg_pty_host_argv_matches_its_session() {
        let id = "60a104c9-6d00-49b2-aa8d-9032bf9de50f";
        let argv: Vec<String> = ["claude bg-pty-host", "--bg-pty-host", "/tmp/x/pty/60a104c9.sock",
            "324", "97", "--", "/home/u/.local/share/claude/versions/2.1.323", "--session-id", id,
            "--fork-session", "--resume", "/tmp/t.jsonl"].iter().map(|s| s.to_string()).collect();
        assert!(host_argv_matches(&argv, id));
        assert!(!host_argv_matches(&argv, "ae27c9c8-97ac-49fe-8cde-b39b646268e4"));
        let spare: Vec<String> = ["claude bg-pty-host", "--bg-pty-host", "/tmp/s.sock", "200", "50",
            "--", "/x/2.1.323", "--bg-spare"].iter().map(|s| s.to_string()).collect();
        assert!(!host_argv_matches(&spare, id));
    }

    struct FakeEffects {
        roster: Roster,
        host: BackgroundHost,
        fail_phase: Option<&'static str>,
        fail_stop: bool,
        fail_proof: bool,
        fail_revive: bool,
        real_revive: bool,
        stops: usize,
        revives: usize,
    }
    thread_local! {
        static FAKE: RefCell<Option<FakeEffects>> = const { RefCell::new(None) };
        static HOST_HOOK: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
        static REVIVE_PARAMS: RefCell<Value> = const { RefCell::new(Value::Null) };
    }
    pub(super) fn fake_roster() -> Option<Roster> { FAKE.with(|f| f.borrow().as_ref().map(|f| f.roster.clone())) }
    pub(super) fn fake_host() -> Option<BackgroundHost> {
        let host = FAKE.with(|f| f.borrow().as_ref().map(|f| f.host.clone()));
        if host.is_some() { HOST_HOOK.with(|hook| { if let Some(hook) = hook.borrow_mut().as_mut() { hook(); } }); }
        host
    }
    pub(super) fn fake_fresh() -> bool { FAKE.with(|f| f.borrow().is_some()) }
    pub(super) fn fail_checkpoint(phase: &str) -> bool { FAKE.with(|f| f.borrow().as_ref().is_some_and(|f| f.fail_phase == Some(phase))) }
    pub(super) fn fake_stop() -> Option<Result<(), String>> { FAKE.with(|f| f.borrow_mut().as_mut().map(|f| { f.stops += 1; if f.fail_stop { Err("injected timeout".into()) } else { Ok(()) } })) }
    pub(super) fn fake_post_stop() -> Option<Result<(), String>> { FAKE.with(|f| f.borrow().as_ref().map(|f| if f.fail_proof { Err("injected unreadable roster".into()) } else { Ok(()) })) }
    pub(super) fn fake_revive(params: &Value) -> Option<Result<(), String>> {
        REVIVE_PARAMS.with(|v| *v.borrow_mut() = params.clone());
        FAKE.with(|f| f.borrow_mut().as_mut().and_then(|f| { f.revives += 1; if f.real_revive { None } else if f.fail_revive { Some(Err("injected revive failure".into())) } else { Some(Ok(())) } }))
    }

    #[test]
    fn model_restart_uses_background_stop_proof_then_revives_with_the_owner_pick() {
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-model-background-switch";
        let state = archived_fixture(uid, dir.path());
        FAKE.with(|f| *f.borrow_mut() = Some(FakeEffects {
            roster:Roster { rows:json!([{"kind":"background", "sessionId":"123e4567-e89b-12d3-a456-426614174000", "cwd":dir.path()}]) },
            host:BackgroundHost { pid:123,start:456,in_session_tree:false },
            fail_phase:None,fail_stop:false,fail_proof:false,fail_revive:false,real_revive:false,stops:0,revives:0,
        }));
        let result = restart_with_model(&state, uid, "claude-sonnet-5-5", Some("high")).unwrap();
        assert_eq!(result["status"], "revived");
        FAKE.with(|f| { let f=f.borrow(); let f=f.as_ref().unwrap(); assert_eq!((f.stops,f.revives),(1,1)); });
        REVIVE_PARAMS.with(|v| {
            let v=v.borrow(); assert_eq!(v["uid"],uid);
            assert_eq!(v["model"],"claude-sonnet-5-5"); assert_eq!(v["effort"],"high");
            assert_eq!(v["model_source"],"explicit"); assert_eq!(v["capacity_downgrade_owner_locked"],true);
            assert_eq!(v["transcript_id"],"123e4567-e89b-12d3-a456-426614174000");
        });
        FAKE.with(|f| *f.borrow_mut()=None);
        fs::remove_file(receipt_path(uid).unwrap()).unwrap();
    }

    fn archived_fixture(uid: &str, dir: &Path) -> Arc<Mutex<DaemonState>> {
        let mut state = DaemonState::new();
        state.daemon_sessions_path = Some(dir.join("daemon-sessions.json"));
        let entry = serde_json::from_value(json!({"uid":uid, "label":"archive",
            "session_type":"claude-code", "transcript_id":"123e4567-e89b-12d3-a456-426614174000",
            "task_id":"task", "generation":7})).unwrap();
        crate::resume_identity::remember(&state, crate::resume_identity::Record {
            workspace_id:"workspace".into(), worktree_path:dir.to_path_buf(),
            entry, transcript_ids:Default::default(),
        }).unwrap();
        crate::resume_identity::persist(&state).unwrap();
        Arc::new(Mutex::new(state))
    }

    #[test]
    fn confirm_restart_retries_and_effect_failures_keep_durable_fence() {
        for (suffix, phase, stop_error, proof_error, revive_error, expected, receipt, stops, revives) in [
            ("success", None, false, false, false, "revived", "revived", 1, 1),
            ("holder_checkpoint", Some("holder_stopped"), false, false, false, "unknown", "confirmed", 0, 0),
            ("native_checkpoint", Some("native_stop_ready"), false, false, false, "unknown", "holder_stopped", 0, 0),
            ("stop_timeout", None, true, false, false, "unknown", "native_stop_ready", 1, 0),
            ("proof_error", None, false, true, false, "unknown", "native_stop_ready", 1, 0),
            ("crash_after_stop", Some("native_stopped"), false, false, false, "unknown", "native_stop_ready", 1, 0),
            ("revive_error", None, false, false, true, "partial", "partial", 1, 1),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let uid = format!("ts-recovery-{suffix}");
            let path = receipt_path(&uid).unwrap();
            let _ = fs::remove_file(&path);
            let state = archived_fixture(&uid, dir.path());
            FAKE.with(|f| *f.borrow_mut() = Some(FakeEffects {
                roster: Roster { rows: json!([{"kind":"background", "sessionId":"123e4567-e89b-12d3-a456-426614174000", "cwd":dir.path()}]) },
                host: BackgroundHost { pid: 123, start: 456, in_session_tree: false }, fail_phase:phase,
                fail_stop:stop_error, fail_proof:proof_error, fail_revive:revive_error, real_revive:false, stops:0, revives:0,
            }));
            let pre = preflight(&state, &uid);
            assert_eq!(pre["status"], "offer");
            let identity = pre["identity"].clone();
            let result = confirm(&state, &identity, true).unwrap();
            assert_eq!(result["status"], expected, "{suffix}");
            assert_eq!(load_receipt(&uid).unwrap().unwrap().phase, receipt);
            let mut restarted = DaemonState::new();
            restarted.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
            let retry = confirm(&Arc::new(Mutex::new(restarted)), &identity, true);
            if expected == "revived" { assert!(retry.is_ok()); } else { assert!(retry.is_err()); }
            FAKE.with(|f| { let f = f.borrow(); let f = f.as_ref().unwrap(); assert_eq!(f.stops, stops); assert_eq!(f.revives, revives); });
            if expected != "revived" {
                assert!(admission_blocked(&uid));
                FAKE.with(|f| { let mut f = f.borrow_mut(); let f = f.as_mut().unwrap(); f.fail_proof = false; f.fail_phase = None; });
                assert_eq!(reconcile(&uid, &identity, "clear").unwrap()["status"], "cleared");
                assert!(!admission_blocked(&uid));
            }
            FAKE.with(|f| *f.borrow_mut() = None);
            let _ = fs::remove_file(path);
        }
    }

    #[test]
    fn live_confirm_signals_only_captured_holder_and_really_revives() {
        for (uid, mutation) in [("ts-abc1-0", "none"), ("ts-abc2-0", "rebind"),
            ("ts-abc3-0", "workflow"), ("ts-abc4-0", "tomb_rebind")] {
            let dir = tempfile::tempdir().unwrap();
            assert!(std::process::Command::new("git").args(["init", "-q"])
                .current_dir(dir.path()).status().unwrap().success());
            let receipt = receipt_path(uid).unwrap();
            let _ = fs::remove_file(&receipt);
            let mut daemon = DaemonState::new();
            daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
            let mut workspace = crate::manifest::ManifestWorkspace::default();
            workspace.id = "w".into();
            workspace.worktree_path = Some(dir.path().to_path_buf());
            daemon.workspaces.insert("w".into(), workspace);
            let state = Arc::new(Mutex::new(daemon));
            let native_id = "123e4567-e89b-12d3-a456-426614174000";
            let transcript = dir.path().join(format!("{native_id}.jsonl"));
            crate::control::methods::start_session(&state, &json!({
                "uid":uid, "workspace_id":"w", "label":"recovery test",
                "argv":["/bin/sleep", "60"], "session_type":"claude-code",
                "model":"test-model", "effort":"xhigh", "working_dir":dir.path(),
                "transcript_path":transcript,
            })).unwrap();
            let old_pid = state.lock().unwrap().sessions[uid].pid;
            FAKE.with(|f| *f.borrow_mut() = Some(FakeEffects {
                roster:Roster { rows:json!([{"kind":"background", "sessionId":native_id, "cwd":dir.path()}]) },
                host:BackgroundHost { pid: 123, start: 456, in_session_tree: false }, fail_phase:None, fail_stop:false,
                fail_proof:false, fail_revive:false, real_revive:true, stops:0, revives:0,
            }));
            crate::control::methods::recovery_test_restore_program(true);
            let pre = preflight(&state, uid);
            assert_eq!(pre["status"], "offer", "{mutation}: {pre}");
            if mutation != "none" {
                let state_for_hook = Arc::clone(&state);
                let uid_for_hook = uid.to_string();
                let calls = std::cell::Cell::new(1usize); // preflight already probed once
                HOST_HOOK.with(|hook| *hook.borrow_mut() = Some(Box::new(move || {
                    let n = calls.get() + 1;
                    calls.set(n);
                    let mut state = state_for_hook.lock().unwrap();
                    if n == 3 && mutation == "rebind" {
                        let session = state.sessions.get_mut(&uid_for_hook).unwrap();
                        session.transcript_path = Some("/tmp/changed-transcript.jsonl".into());
                        session.generation += 1;
                    } else if n == 3 && mutation == "workflow" {
                        state.sessions.get_mut(&uid_for_hook).unwrap().workflow_run_id = Some("new-owner".into());
                    } else if n == 4 && mutation == "tomb_rebind" {
                        state.recently_exited.iter_mut().find(|t| t.session_uid == uid_for_hook).unwrap().generation += 1;
                    }
                })));
            }
            let result = confirm(&state, &pre["identity"], true).unwrap();
            HOST_HOOK.with(|hook| *hook.borrow_mut() = None);
            if mutation == "none" {
                assert_eq!(result["status"], "revived", "{result}");
                let state = state.lock().unwrap();
                let session = &state.sessions[uid];
                assert_ne!(session.pid, old_pid);
                assert_eq!(session.workspace_id, "w");
                assert_eq!(session.transcript_path.as_deref().and_then(crate::session::transcript_id_from_path).as_deref(), Some(native_id));
            } else {
                assert_eq!(result["status"], "unknown", "{mutation}: {result}");
                FAKE.with(|f| assert_eq!(f.borrow().as_ref().unwrap().stops, 0));
                if mutation != "tomb_rebind" {
                    assert_eq!(state.lock().unwrap().sessions[uid].pid, old_pid);
                }
            }
            crate::control::methods::recovery_test_restore_program(false);
            if let Some(session) = state.lock().unwrap().sessions.get_mut(uid) { let _ = session.kill(); }
            FAKE.with(|f| *f.borrow_mut() = None);
            let _ = fs::remove_file(receipt);
        }
    }

    #[test]
    fn host_argv_requires_exact_single_session_id() {
        let id = "123e4567-e89b-12d3-a456-426614174000";
        assert!(host_argv_matches(&vec!["claude".into(), "bg-pty-host".into(), "--session-id".into(), id.into()], id));
        assert!(!host_argv_matches(&vec!["claude".into(), "bg-pty-host".into(), "--session-id".into(), id.into(), "--session-id".into(), id.into()], id));
        assert!(!host_argv_matches(&vec!["claude".into(), "bg-pty-host".into(), "--session-id".into(), "other".into()], id));
        assert!(fresh_argv(&["claude".into(), "--verbose".into()]));
        assert!(!fresh_argv(&["claude".into(), "--resume".into(), id.into()]));
        assert!(!fresh_argv(&["claude".into(), "--continue".into()]));
        assert!(!fresh_argv(&["sh".into()]));
    }

    #[test]
    fn roster_match_rejects_other_workspace_and_accepts_one_exact_row() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("cwd");
        fs::create_dir_all(&cwd).unwrap();
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let roster = Roster { rows: json!([{"kind":"background","sessionId":id,"cwd":cwd}]) };
        assert!(roster_match(&roster, id, &cwd).unwrap());
        let interactive = Roster { rows: json!([{"kind":"interactive","sessionId":id,"cwd":cwd,"pid":123}]) };
        assert!(!roster_match(&interactive, id, &cwd).unwrap());
        let other = dir.path().join("other");
        fs::create_dir_all(&other).unwrap();
        let roster = Roster { rows: json!([{"kind":"background","sessionId":id,"cwd":other}]) };
        assert!(roster_match(&roster, id, &cwd).is_err());
    }

    #[test]
    fn malformed_roster_cannot_prove_negative_background_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let roster = Roster { rows: json!([{}]) };
        assert!(roster_match(&roster, id, dir.path()).is_err());
        for row in [
            json!({"kind":"unknown", "sessionId":id, "cwd":dir.path()}),
            json!({"kind":"background", "sessionId":&id[..8], "cwd":dir.path()}),
        ] {
            assert!(roster_match(&Roster { rows: json!([row]) }, id, dir.path()).is_err());
        }
    }

    #[test]
    fn fresh_unbound_restart_requires_empty_native_roster_and_preserves_null_id() {
        let dir = tempfile::tempdir().unwrap();
        let identity = Identity { uid:"ts-fresh-proof".into(), task_id:None,
            workspace_id:"w".into(), canonical_cwd:dir.path().to_string_lossy().into_owned(),
            daemon_id:"d".into(), native_session_id:String::new(), transcript_generation:0,
            holder_incarnation:None, holder_pid:None, holder_start_time:None,
            child_pid:10, child_start_time:11, background_pid:0, background_start_time:0 };
        let serialized = serde_json::to_value(&identity).unwrap();
        assert!(serialized["native_session_id"].is_null());
        assert_eq!(identity_from_value(&serialized).unwrap(), identity);
        FAKE.with(|f| *f.borrow_mut() = Some(FakeEffects {
            roster:Roster { rows:json!([]) }, host:BackgroundHost { pid: 1, start: 1, in_session_tree: false },
            fail_phase:None, fail_stop:false, fail_proof:false, fail_revive:false, real_revive:false, stops:0, revives:0,
        }));
        assert!(verify_no_native_background(&identity).is_ok());
        FAKE.with(|f| f.borrow_mut().as_mut().unwrap().roster.rows = json!([
            {"kind":"interactive", "sessionId":"123e4567-e89b-12d3-a456-426614174000", "cwd":dir.path(), "pid":123}
        ]));
        assert!(verify_no_native_background(&identity).is_ok());
        for rows in [json!([{}]), json!([{"kind":"unknown"}]),
            json!([{"kind":"background", "sessionId":"123e4567-e89b-12d3-a456-426614174000", "cwd":dir.path()}])] {
            FAKE.with(|f| f.borrow_mut().as_mut().unwrap().roster.rows = rows);
            assert!(verify_no_native_background(&identity).is_err());
        }
        FAKE.with(|f| *f.borrow_mut() = None);
    }

    #[test]
    fn preflight_fresh_live_requires_complete_census_and_no_prior_identity() {
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-fresh-preflight-fixture";
        let mut params = crate::session::SpawnParams::new(uid, "fresh", "/bin/sleep");
        params.args = vec!["60".into()];
        params.workspace_id = "w".into();
        params.session_type = "claude-code".into();
        let session = crate::session::PendingSession::spawn(params).unwrap().arm_reaper(None).unwrap();
        let mut state = DaemonState::new();
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut workspace = crate::manifest::ManifestWorkspace::default();
        workspace.id = "w".into();
        workspace.worktree_path = Some(dir.path().to_path_buf());
        state.workspaces.insert("w".into(), workspace);
        let entry = session.to_manifest_entry();
        crate::resume_identity::remember(&state, crate::resume_identity::Record {
            workspace_id:"w".into(), worktree_path:dir.path().to_path_buf(), entry,
            transcript_ids:Default::default(),
        }).unwrap();
        state.sessions.insert(uid.into(), session);
        let state = Arc::new(Mutex::new(state));
        FAKE.with(|f| *f.borrow_mut() = Some(FakeEffects {
            roster:Roster { rows:json!([]) }, host:BackgroundHost { pid: 1, start: 1, in_session_tree: false },
            fail_phase:None, fail_stop:false, fail_proof:false, fail_revive:false, real_revive:false, stops:0, revives:0,
        }));
        assert_eq!(preflight(&state, uid)["status"], "unavailable");
        let observed_at = crate::agent_state::unix_now();
        crate::control::methods::session_agent_report(&state, &json!({
            "session_uid":uid, "kind":"hook", "event":"Stop",
            "payload":{"observed_at":observed_at,
                "background":{"complete":true, "observed_at":observed_at, "jobs":[], "crons":[]}}
        }), Some(uid)).unwrap();
        let pre = preflight(&state, uid);
        assert_eq!(pre["status"], "normal");
        assert!(pre["identity"]["native_session_id"].is_null());
        *state.lock().unwrap().sessions[uid].last_input_at.lock().unwrap() = Some(Instant::now());
        assert_eq!(preflight(&state, uid)["status"], "unavailable");
        *state.lock().unwrap().sessions[uid].last_input_at.lock().unwrap() = None;
        FAKE.with(|f| f.borrow_mut().as_mut().unwrap().roster.rows = json!([
            {"kind":"interactive", "sessionId":"123e4567-e89b-12d3-a456-426614174000",
             "cwd":dir.path(), "pid":pre["identity"]["child_pid"]}
        ]));
        assert_eq!(preflight(&state, uid)["status"], "unavailable");
        FAKE.with(|f| f.borrow_mut().as_mut().unwrap().roster.rows = json!([{"kind":"unknown"}]));
        assert_eq!(preflight(&state, uid)["status"], "unavailable");
        state.lock().unwrap().sessions.get_mut(uid).unwrap().kill().unwrap();
        FAKE.with(|f| *f.borrow_mut() = None);
    }

    /// EP (2026-11-07): an interactive Claude session with two session crons
    /// and no background jobs was refused A-R ("daemon reports background
    /// work but Claude roster does not prove its identity"). Crons are not a
    /// native background session: they do not block, and the snapshot keeps
    /// them for the restart notice (#114).
    #[test]
    fn session_crons_alone_do_not_block_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-cron-preflight-fixture";
        let native_id = "650fb958-1e42-4428-b4aa-33e4f7061ba5";
        let mut params = crate::session::SpawnParams::new(uid, "ep", "/bin/sleep");
        params.args = vec!["60".into()];
        params.workspace_id = "w".into();
        params.session_type = "claude-code".into();
        let mut session = crate::session::PendingSession::spawn(params).unwrap().arm_reaper(None).unwrap();
        session.transcript_path = Some(dir.path().join(format!("{native_id}.jsonl")).to_string_lossy().into_owned());
        let child_pid = session.pid;
        let mut state = DaemonState::new();
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut workspace = crate::manifest::ManifestWorkspace::default();
        workspace.id = "w".into();
        workspace.worktree_path = Some(dir.path().to_path_buf());
        state.workspaces.insert("w".into(), workspace);
        state.sessions.insert(uid.into(), session);
        let state = Arc::new(Mutex::new(state));
        FAKE.with(|f| *f.borrow_mut() = Some(FakeEffects {
            roster:Roster { rows:json!([{"kind":"interactive", "sessionId":native_id, "cwd":dir.path(), "pid":child_pid}]) },
            host:BackgroundHost { pid: 1, start: 1, in_session_tree: false },
            fail_phase:None, fail_stop:false, fail_proof:false, fail_revive:false, real_revive:false, stops:0, revives:0,
        }));
        let report = |jobs: Value| {
            let observed_at = crate::agent_state::unix_now();
            crate::control::methods::session_agent_report(&state, &json!({
                "session_uid":uid, "kind":"hook", "event":"Stop",
                "payload":{"observed_at":observed_at,
                    "background":{"complete":true, "observed_at":observed_at, "jobs":jobs,
                        "crons":[{"id":"aa502fcc","schedule":"17 * * * *","recurring":true},
                                 {"id":"38aa2766","schedule":"43 */3 * * *","recurring":true}]}}
            }), Some(uid)).unwrap();
        };
        report(json!([]));
        let pre = preflight(&state, uid);
        assert_eq!(pre["status"], "normal", "{pre}");
        assert_eq!(pre["identity"]["native_session_id"], native_id);
        let snap = snapshot(&state.lock().unwrap(), uid).unwrap();
        assert_eq!(snap.background_jobs, 0);
        assert_eq!(snap.crons.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["38aa2766", "aa502fcc"]);
        // Real native background work the roster cannot prove still refuses.
        report(json!([{"id":"job1","kind":"shell","label":"sleep","first_seen_at":1.0,"wakes_agent":true}]));
        let pre = preflight(&state, uid);
        assert_eq!(pre["status"], "unavailable", "{pre}");
        state.lock().unwrap().sessions.get_mut(uid).unwrap().kill().unwrap();
        FAKE.with(|f| *f.borrow_mut() = None);
    }

    #[test]
    fn snapshot_uses_durable_archive_after_tombstone_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = DaemonState::new();
        state.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let uid = "ts-archive-recovery";
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let entry = serde_json::from_value(json!({
            "uid":uid, "label":"archive", "session_type":"claude-code",
            "transcript_id":id, "task_id":"task", "generation":7
        })).unwrap();
        crate::resume_identity::remember(&state, crate::resume_identity::Record {
            workspace_id:"workspace".into(), worktree_path:dir.path().to_path_buf(),
            entry, transcript_ids:Default::default(),
        }).unwrap();
        crate::resume_identity::persist(&state).unwrap();
        let mut restarted = DaemonState::new();
        restarted.daemon_sessions_path = state.daemon_sessions_path.clone();
        let snap = snapshot(&restarted, uid).unwrap();
        assert_eq!(snap.identity.native_session_id, id);
        assert_eq!(snap.identity.transcript_generation, 7);
        assert_eq!(snap.identity.workspace_id, "workspace");
        assert_eq!(snap.identity.task_id.as_deref(), Some("task"));
        assert_eq!(snap.identity.child_pid, 0);
    }

    #[test]
    fn lifecycle_writer_excludes_ordinary_admission() {
        let uid = "ts-recovery-gate-test";
        let gate = lifecycle_gate(uid);
        let read = gate.read().unwrap();
        assert!(gate.try_write().is_err(), "effect writer must fence a lifecycle reader");
        drop(read);
        let write = gate.write().unwrap();
        assert!(gate.try_read().is_err(), "effect writer must fence new readers");
        drop(write);
        assert!(gate.try_read().is_ok());
    }

    #[test]
    fn hosts_inside_the_holder_count_only_under_this_sessions_own_child() {
        assert_eq!(accept_host(true, false, false), Some(false), "detached /bg host");
        assert_eq!(accept_host(true, true, true), Some(true), "transient daemon under our child");
        assert_eq!(accept_host(true, true, false), None, "another session's tree");
        assert_eq!(accept_host(false, false, false), None, "no claude daemon ancestor");
        assert_eq!(accept_host(false, true, true), None);
    }

    #[test]
    fn claude_stop_gets_the_rosters_short_job_id() {
        let id = "60a104c9-6d00-49b2-aa8d-9032bf9de50f";
        let roster = Roster { rows: json!([
            {"kind":"background","id":"60a104c9","sessionId":id,"cwd":"/w"},
            {"kind":"background","id":"ae27c9c8","sessionId":"ae27c9c8-97ac-49fe-8cde-b39b646268e4","cwd":"/w"}]) };
        assert_eq!(job_id_from_roster(&roster, id), "60a104c9");
        let old = Roster { rows: json!([{"kind":"background","sessionId":id,"cwd":"/w"}]) };
        assert_eq!(job_id_from_roster(&old, id), id, "no short id: full UUID");
        let wrong = Roster { rows: json!([{"kind":"background","id":"ffffffff","sessionId":id,"cwd":"/w"}]) };
        assert_eq!(job_id_from_roster(&wrong, id), id, "an id that is not this UUID's prefix is ignored");
    }

    /// An in-tree host is stopped and proven gone BEFORE the holder is
    /// touched: a holder kill would only orphan it.
    #[test]
    fn in_tree_sequence_stops_native_work_before_the_holder() {
        let mut checkpoints = Vec::new();
        let mut effects = Vec::new();
        let outcome = execute_in_tree_sequence(
            |phase| { checkpoints.push(phase.to_string()); Ok(()) },
            |step| { effects.push(step); Ok(()) },
        );
        assert_eq!(outcome, EffectOutcome::Revived);
        assert_eq!(checkpoints, ["confirmed", "native_stop_ready", "native_stopped", "holder_stopped", "revived"]);
        assert_eq!(effects, [EffectStep::PreHolderRecheck, EffectStep::NativeStop, EffectStep::PostStopProof, EffectStep::HolderKill, EffectStep::Revive]);
    }

    #[test]
    fn in_tree_sequence_never_kills_the_holder_without_a_proven_stop() {
        for failing in [EffectStep::PreHolderRecheck, EffectStep::NativeStop, EffectStep::PostStopProof] {
            let mut effects = Vec::new();
            let outcome = execute_in_tree_sequence(
                |_| Ok(()),
                |step| { effects.push(step); if step == failing { Err("injected".into()) } else { Ok(()) } },
            );
            assert!(matches!(outcome, EffectOutcome::Unknown(_)), "{failing:?}");
            assert!(!effects.contains(&EffectStep::HolderKill), "{failing:?}: holder killed");
            assert!(!effects.contains(&EffectStep::Revive), "{failing:?}: revived");
        }
        for phase in ["confirmed", "native_stop_ready", "native_stopped"] {
            let mut effects = Vec::new();
            let _ = execute_in_tree_sequence(
                |p| if p == phase { Err("crash".into()) } else { Ok(()) },
                |step| { effects.push(step); Ok(()) },
            );
            assert!(!effects.contains(&EffectStep::HolderKill), "{phase}: holder killed");
        }
    }

    #[test]
    fn confirm_recovers_an_in_tree_host_native_first() {
        for (suffix, phase, stop_error, expected, receipt, stops, revives) in [
            ("in-tree-success", None, false, "revived", "revived", 1, 1),
            ("in-tree-stop-timeout", None, true, "unknown", "native_stop_ready", 1, 0),
            // Distinguishes the order: the old sequence crashes here with
            // the stop still undone (receipt `confirmed`, no stop).
            ("in-tree-holder-checkpoint", Some("holder_stopped"), false, "unknown", "native_stopped", 1, 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let uid = format!("ts-recovery-{suffix}");
            let _ = fs::remove_file(receipt_path(&uid).unwrap());
            let state = archived_fixture(&uid, dir.path());
            FAKE.with(|f| *f.borrow_mut() = Some(FakeEffects {
                roster: Roster { rows: json!([{"kind":"background", "sessionId":"123e4567-e89b-12d3-a456-426614174000", "cwd":dir.path()}]) },
                host: BackgroundHost { pid: 123, start: 456, in_session_tree: true }, fail_phase: phase,
                fail_stop: stop_error, fail_proof: false, fail_revive: false, real_revive: false, stops: 0, revives: 0,
            }));
            let pre = preflight(&state, &uid);
            assert_eq!(pre["status"], "offer", "{suffix}");
            let result = confirm(&state, &pre["identity"], true).unwrap();
            assert_eq!(result["status"], expected, "{suffix}");
            assert_eq!(load_receipt(&uid).unwrap().unwrap().phase, receipt, "{suffix}");
            FAKE.with(|f| {
                let f = f.borrow();
                let f = f.as_ref().unwrap();
                assert_eq!((f.stops, f.revives), (stops, revives), "{suffix}");
            });
            FAKE.with(|f| *f.borrow_mut() = None);
            let _ = fs::remove_file(receipt_path(&uid).unwrap());
        }
    }

    #[test]
    fn injected_effect_success_has_one_stop_and_one_revive() {
        let mut checkpoints = Vec::new();
        let mut effects = Vec::new();
        let outcome = execute_effect_sequence(
            |phase| { checkpoints.push(phase.to_string()); Ok(()) },
            |step| { effects.push(step); Ok(()) },
        );
        assert_eq!(outcome, EffectOutcome::Revived);
        assert_eq!(checkpoints, ["confirmed", "holder_stopped", "native_stop_ready", "native_stopped", "revived"]);
        assert_eq!(effects, [EffectStep::PreHolderRecheck, EffectStep::HolderKill, EffectStep::PreNativeRecheck, EffectStep::NativeStop, EffectStep::PostStopProof, EffectStep::Revive]);
    }

    #[test]
    fn injected_effect_crash_checkpoints_never_replay_stop() {
        for phase in ["confirmed", "holder_stopped", "native_stop_ready", "native_stopped"] {
            let mut checkpoints = Vec::new();
            let mut stop_calls = 0;
            let outcome = execute_effect_sequence(
                |checkpoint| {
                    checkpoints.push(checkpoint.to_string());
                    if checkpoint == phase { Err("crash".into()) } else { Ok(()) }
                },
                |step| {
                    if step == EffectStep::NativeStop { stop_calls += 1; }
                    Ok(())
                },
            );
            assert!(matches!(outcome, EffectOutcome::Unknown(_)), "crash at {phase}");
            assert!(stop_calls <= 1);
        }
    }

    #[test]
    fn injected_effect_stop_success_revive_failure_is_partial() {
        let outcome = execute_effect_sequence(
            |_| Ok(()),
            |step| if step == EffectStep::Revive { Err("revive failed".into()) } else { Ok(()) },
        );
        assert!(matches!(outcome, EffectOutcome::Partial(_)));
    }

    #[test]
    fn native_stop_checkpoint_failure_never_invokes_native_stop() {
        let mut effects = Vec::new();
        let outcome = execute_effect_sequence(
            |phase| if phase == "native_stop_ready" { Err("fsync failed".into()) } else { Ok(()) },
            |step| { effects.push(step); Ok(()) },
        );
        assert!(matches!(outcome, EffectOutcome::Unknown(_)));
        assert!(!effects.contains(&EffectStep::NativeStop));
    }

    #[test]
    fn production_effect_sequence_aborts_after_every_failed_effect() {
        let steps = [EffectStep::PreHolderRecheck, EffectStep::HolderKill,
            EffectStep::PreNativeRecheck, EffectStep::NativeStop,
            EffectStep::PostStopProof, EffectStep::Revive];
        for failed in steps {
            let mut seen = Vec::new();
            let mut saved = Vec::new();
            let outcome = execute_effect_sequence(
                |phase| { saved.push(phase.to_string()); Ok(()) },
                |step| { seen.push(step); if step == failed { Err("injected failure".into()) } else { Ok(()) } },
            );
            assert_eq!(seen.last(), Some(&failed));
            assert_eq!(seen, steps[..=steps.iter().position(|x| *x == failed).unwrap()]);
            if failed == EffectStep::Revive {
                assert!(matches!(outcome, EffectOutcome::Partial(_)));
                assert_eq!(saved.last().map(String::as_str), Some("partial"));
            } else {
                assert!(matches!(outcome, EffectOutcome::Unknown(_)));
                assert!(!saved.iter().any(|p| p == "revived"));
            }
        }
    }

    #[test]
    fn workflow_context_refuses_while_recovery_has_uid_reservation() {
        let uid = "ts-recovery-workflow-test";
        let gate = lifecycle_gate(uid);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let _write = gate.write().unwrap();
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        ready_rx.recv().unwrap();
        let state = Arc::new(Mutex::new(DaemonState::new()));
        let result = crate::control::methods::set_workflow_context(&state, &json!({
            "uid":uid, "workflow_run_id":"run", "workflow_role":"worker"
        }));
        assert!(matches!(result, Err((ErrorCode::Conflict, _))));
        release_tx.send(()).unwrap();
        holder.join().unwrap();
    }

    #[test]
    fn attached_operator_input_refuses_reservation_and_unknown_receipt_but_passive_replies_flow() {
        let uid = "ts-recovery-attached-input";
        let path = receipt_path(uid).unwrap();
        let _ = fs::remove_file(&path);
        let (handle, writes) = crate::session::InputHandle::test_handle_capturing();
        let handle = handle.test_with_uid(uid);
        let gate = crate::continuous::retirement::gate(uid);
        let write = gate.write().unwrap();
        assert!(handle.write_and_stamp_operator(b"command").is_err());
        assert!(handle.write_and_stamp_operator(b"\x1b[A").is_err());
        assert!(handle.write_and_stamp_operator(b"\x1b[<0;10;20M").is_err());
        handle.write_and_stamp_operator(b"\x1b[6;20;10t").unwrap();
        handle.write_and_stamp_operator(b"\x1b[13;20R").unwrap();
        drop(write);
        handle.write_and_stamp_operator(b"normal").unwrap();
        let identity = Identity { uid:uid.into(), task_id:None, workspace_id:"w".into(), canonical_cwd:"/tmp".into(),
            daemon_id:"d".into(), native_session_id:"123e4567-e89b-12d3-a456-426614174000".into(),
            transcript_generation:0, holder_incarnation:None, holder_pid:None, holder_start_time:None,
            child_pid:1, child_start_time:1, background_pid:2, background_start_time:2 };
        save_receipt(uid, &Receipt { version:1, identity, phase:"unknown".into(), updated_at:1.0 }).unwrap();
        assert!(handle.write_and_stamp_operator(b"after unknown").is_err());
        assert!(handle.write_and_stamp_operator(b"\x1b[H").is_err());
        handle.write_and_stamp_operator(b"\x1b[6;20;10t").unwrap();
        assert_eq!(writes.lock().unwrap().len(), 4);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn ordinary_send_and_kill_refuse_reserved_uid() {
        let uid = "ts-recovery-ordinary-methods";
        let gate = lifecycle_gate(uid);
        let _write = gate.write().unwrap();
        let state = Arc::new(Mutex::new(DaemonState::new()));
        assert!(matches!(crate::control::methods::kill_session(&state, &json!({"session_uid":uid}), None),
            Err((ErrorCode::Conflict, _))));
        let input_gate = crate::continuous::retirement::gate(uid);
        let _input_write = input_gate.write().unwrap();
        assert!(matches!(crate::control::methods::send_input(&state, &json!({"session_uid":uid,"text":"test"}), None),
            Err((ErrorCode::Conflict, _))));
    }

    #[test]
    fn existing_uid_resume_claim_refuses_recovery_and_pending_receipt_refuses_claim() {
        let uid = "ts-recovery-resume-claim";
        let path = receipt_path(uid).unwrap();
        let _ = fs::remove_file(&path);
        let state = Arc::new(Mutex::new(DaemonState::new()));
        let claim = crate::resume_identity::claim_uid(&state, uid).unwrap();
        assert!(lifecycle_refusal(&state.lock().unwrap(), uid).unwrap().contains("resumed"));
        drop(claim);
        let identity = Identity { uid:uid.into(), task_id:None, workspace_id:"w".into(), canonical_cwd:"/tmp".into(),
            daemon_id:"d".into(), native_session_id:"123e4567-e89b-12d3-a456-426614174000".into(),
            transcript_generation:0, holder_incarnation:None, holder_pid:None, holder_start_time:None,
            child_pid:0, child_start_time:0, background_pid:2, background_start_time:2 };
        save_receipt(uid, &Receipt { version:1, identity, phase:"unknown".into(), updated_at:1.0 }).unwrap();
        assert!(crate::resume_identity::claim_uid(&state, uid).is_err());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn conversation_resume_claim_refuses_actual_confirm_before_effect_and_resume_then_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(dir.path()).status().unwrap().success());
        let uid = "ts-abca-0";
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let state = archived_fixture(uid, dir.path());
        let path = dir.path().join(format!("{id}.jsonl"));
        fs::write(&path, b"").unwrap();
        FAKE.with(|f| *f.borrow_mut() = Some(FakeEffects {
            roster:Roster { rows:json!([{"kind":"background","sessionId":id,"cwd":dir.path()}]) },
            host:BackgroundHost { pid: 123, start: 456, in_session_tree: false }, fail_phase:None, fail_stop:false,
            fail_proof:false, fail_revive:false, real_revive:false, stops:0, revives:0,
        }));
        let pre = preflight(&state, uid);
        assert_eq!(pre["status"], "offer");
        let (claim, saved) = crate::resume_identity::resolve_and_claim(&state, "claude-code", id).unwrap();
        assert_eq!(saved.unwrap().entry.uid, uid);
        assert!(confirm(&state, &pre["identity"], true).is_err());
        FAKE.with(|f| assert_eq!(f.borrow().as_ref().unwrap().stops, 0));
        assert!(load_receipt(uid).unwrap().is_none());
        drop(claim);
        crate::control::methods::recovery_test_restore_program(true);
        crate::control::methods::recovery_test_transcript(Some(path.clone()));
        let result = crate::control::methods::add_session(&state, &json!({
            "uid":"ts-abcb-0", "workspace_id":"workspace", "label":"resume", "engine":"claude-code", "resume_id":id,
            "model":"test-model", "effort":"xhigh"
        })).unwrap();
        assert_eq!(result["session_uid"], uid);
        let restored = state.lock().unwrap().sessions[uid].org.clone().unwrap();
        assert_eq!(restored["owner_revived_uid"], uid);
        let _ = state.lock().unwrap().sessions.get_mut(uid).unwrap().kill();
        crate::control::methods::recovery_test_restore_program(false);
        crate::control::methods::recovery_test_transcript(None);
        FAKE.with(|f| *f.borrow_mut() = None);
    }

    #[test]
    fn accepted_detached_send_blocks_actual_confirm_until_delivery_releases() {
        let dir = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(dir.path()).status().unwrap().success());
        let uid = "ts-abc9-0";
        let native = "123e4567-e89b-12d3-a456-426614174000";
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut workspace = crate::manifest::ManifestWorkspace::default();
        workspace.id = "w".into(); workspace.worktree_path = Some(dir.path().to_path_buf());
        daemon.workspaces.insert("w".into(), workspace);
        let state = Arc::new(Mutex::new(daemon));
        crate::control::methods::start_session(&state, &json!({"uid":uid,"workspace_id":"w",
            "label":"queued", "argv":["/bin/sleep","60"], "session_type":"claude-code",
            "model":"test-model", "effort":"xhigh", "working_dir":dir.path(),
            "transcript_path":dir.path().join(format!("{native}.jsonl"))})).unwrap();
        FAKE.with(|f| *f.borrow_mut() = Some(FakeEffects {
            roster:Roster { rows:json!([{"kind":"background","sessionId":native,"cwd":dir.path()}]) },
            host:BackgroundHost { pid: 123, start: 456, in_session_tree: false }, fail_phase:None, fail_stop:false,
            fail_proof:false, fail_revive:false, real_revive:false, stops:0, revives:0,
        }));
        let pre = preflight(&state, uid);
        assert_eq!(pre["status"], "offer");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let latch = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let hook_latch = Arc::clone(&latch);
        crate::control::methods::set_queued_input_test_hook(uid, Some(Arc::new(move || {
            entered_tx.send(()).unwrap();
            let (lock, cv) = &*hook_latch;
            let mut release = lock.lock().unwrap();
            while !*release { release = cv.wait(release).unwrap(); }
        })));
        assert!(crate::control::methods::send_input(&state, &json!({"session_uid":uid,"text":"queued"}), None).is_ok());
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(confirm(&state, &pre["identity"], true).is_err());
        assert!(state.lock().unwrap().sessions.get_mut(uid).unwrap().try_wait().is_none());
        FAKE.with(|f| assert_eq!(f.borrow().as_ref().unwrap().stops, 0));
        crate::control::methods::set_queued_input_test_hook(uid, None);
        { let (lock, cv) = &*latch; *lock.lock().unwrap() = true; cv.notify_all(); }
        let deadline = Instant::now() + Duration::from_secs(15);
        while has_pending_input(uid) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        assert!(!has_pending_input(uid));
        let _ = state.lock().unwrap().sessions.get_mut(uid).unwrap().kill();
        FAKE.with(|f| *f.borrow_mut() = None);
    }

    #[test]
    fn initial_launch_delivery_blocks_actual_confirm_until_worker_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let uid = "ts-abcd-1";
        let native = "123e4567-e89b-12d3-a456-426614174000";
        let mut daemon = DaemonState::new();
        daemon.daemon_sessions_path = Some(dir.path().join("daemon-sessions.json"));
        let mut workspace = crate::manifest::ManifestWorkspace::default();
        workspace.id = "w".into(); workspace.worktree_path = Some(dir.path().to_path_buf());
        daemon.workspaces.insert("w".into(), workspace);
        let state = Arc::new(Mutex::new(daemon));
        crate::control::methods::start_session(&state, &json!({"uid":uid,"workspace_id":"w",
            "label":"initial", "argv":["/bin/sleep","60"], "session_type":"claude-code",
            "model":"test-model", "effort":"xhigh", "working_dir":dir.path(),
            "transcript_path":dir.path().join(format!("{native}.jsonl"))})).unwrap();
        FAKE.with(|f| *f.borrow_mut() = Some(FakeEffects {
            roster:Roster { rows:json!([{"kind":"background","sessionId":native,"cwd":dir.path()}]) },
            host:BackgroundHost { pid: 123, start: 456, in_session_tree: false }, fail_phase:None, fail_stop:false,
            fail_proof:false, fail_revive:false, real_revive:false, stops:0, revives:0,
        }));
        let pre = preflight(&state, uid);
        assert_eq!(pre["status"], "offer");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let latch = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let hook_latch = Arc::clone(&latch);
        crate::control::methods::set_queued_input_test_hook(uid, Some(Arc::new(move || {
            entered_tx.send(()).unwrap();
            let (lock, cv) = &*hook_latch;
            let mut release = lock.lock().unwrap();
            while !*release { release = cv.wait(release).unwrap(); }
        })));
        let _ticket = crate::control::methods::recovery_test_queue_initial(Arc::clone(&state), uid);
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(confirm(&state, &pre["identity"], true).is_err());
        assert!(state.lock().unwrap().sessions.get_mut(uid).unwrap().try_wait().is_none());
        FAKE.with(|f| assert_eq!(f.borrow().as_ref().unwrap().stops, 0));
        crate::control::methods::set_queued_input_test_hook(uid, None);
        let _ = state.lock().unwrap().sessions.get_mut(uid).unwrap().kill();
        { let (lock, cv) = &*latch; *lock.lock().unwrap() = true; cv.notify_all(); }
        let deadline = Instant::now() + Duration::from_secs(10);
        while has_pending_input(uid) && Instant::now() < deadline { std::thread::sleep(Duration::from_millis(20)); }
        assert!(!has_pending_input(uid));
        FAKE.with(|f| *f.borrow_mut() = None);
    }

    #[test]
    fn confirm_rejects_persisted_interrupted_checkpoint_without_replaying_stop() {
        let uid = "ts-recovery-interrupted-confirm";
        let path = receipt_path(uid).unwrap();
        let _ = fs::remove_file(&path);
        let identity = Identity { uid: uid.into(), task_id: None, workspace_id: "w".into(), canonical_cwd: "/tmp".into(), daemon_id: "d".into(), native_session_id: "123e4567-e89b-12d3-a456-426614174000".into(), transcript_generation: 1, holder_incarnation: None, holder_pid: None, holder_start_time: None, child_pid: 0, child_start_time: 0, background_pid: 2, background_start_time: 2 };
        save_receipt(uid, &Receipt { version: 1, identity: identity.clone(), phase: "native_stop_ready".into(), updated_at: 1.0 }).unwrap();
        let state = Arc::new(Mutex::new(DaemonState::default()));
        let result = confirm(&state, &serde_json::to_value(identity).unwrap(), true);
        assert!(result.is_err());
        assert_eq!(load_receipt(uid).unwrap().unwrap().phase, "native_stop_ready");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn corrupt_or_pending_receipt_blocks_admission() {
        let uid = "ts-recovery-receipt-test";
        let path = receipt_path(uid).unwrap();
        let _ = fs::remove_file(&path);
        let identity = Identity { uid: uid.into(), task_id: None, workspace_id: "w".into(), canonical_cwd: "/tmp".into(), daemon_id: "d".into(), native_session_id: "123e4567-e89b-12d3-a456-426614174000".into(), transcript_generation: 0, holder_incarnation: None, holder_pid: None, holder_start_time: None, child_pid: 1, child_start_time: 1, background_pid: 2, background_start_time: 2 };
        save_receipt(uid, &Receipt { version: 1, identity, phase: "unknown".into(), updated_at: 1.0 }).unwrap();
        assert!(admission_blocked(uid));
        assert!(crate::continuous::retirement::ensure_open(uid).is_err());
        fs::write(&path, b"not-json").unwrap();
        assert!(load_receipt(uid).is_err());
        assert!(crate::continuous::retirement::ensure_open(uid).is_err());
        let _ = fs::remove_file(path);
    }

    #[test]
    fn offer_identity_recheck_ignores_only_the_effect_specific_host_pid() {
        let mut a = Identity { uid: "u".into(), task_id: Some("t".into()), workspace_id: "w".into(), canonical_cwd: "/tmp".into(), daemon_id: "d".into(), native_session_id: "123e4567-e89b-12d3-a456-426614174000".into(), transcript_generation: 2, holder_incarnation: Some(4), holder_pid: Some(5), holder_start_time: Some(6), child_pid: 10, child_start_time: 11, background_pid: 20, background_start_time: 21 };
        let b = a.clone();
        assert!(same_bound_identity(&a, &b));
        a.background_pid = 99;
        a.background_start_time = 100;
        assert!(same_bound_identity(&a, &b));
        a.child_start_time = 12;
        assert!(!same_bound_identity(&a, &b));
    }
}
