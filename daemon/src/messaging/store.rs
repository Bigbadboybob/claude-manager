use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::{
        fs::{DirBuilderExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;
use uuid::Uuid;

mod operations;
mod owner_sync;
mod private_sync;
mod replication;
mod receipt_map;
mod lazy_event;
mod rebuild;
mod checkpoint;
mod journal_fold;
pub use journal_fold::rehydrate_offline as rehydrate_journal_fold;
pub(crate) use journal_fold::start_periodic as start_journal_fold;
mod projection;
mod read_model;
mod search;
pub(crate) use search::evidence_overlap;
mod reactions;
use read_model::{ReadState, ReadModel, ReadCursor};
mod task_subscriptions;
pub use replication::ChangeSignal;
pub use task_subscriptions::TaskBinding;
mod personal;
mod memory;
pub(crate) use memory::StoreMemorySnapshot;
#[cfg(test)]
mod tests_b;
#[cfg(test)]
mod attestations_tests;
#[cfg(test)]
mod tests_alloc56;
mod wake_intents;
pub use wake_intents::WakeIntent;
mod norms;
pub use norms::textual_diff as norms_diff;
mod channels;
mod membership;
mod availability;
mod maintenance;
mod inbox;
mod mentions;
mod successors;
mod member_continuity;
mod preferences;
mod watches;
use membership::mention_recipients;
use personal::Personal;

pub fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn uuid() -> String {
    Uuid::new_v4().to_string()
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn err(code: &str, message: impl Into<String>) -> ChatError {
    ChatError {
        code: code.into(),
        message: message.into(),
    }
}
/// Ordinary events stay within 64 KiB. A host directory event lists every
/// live agent on its host (peers may report up to 512), so it gets more room:
/// at 64 KiB it overflowed near 200 agents and broke that host's link.
const MAX_EVENT_BYTES: usize = 64 * 1024;
const MAX_HOST_DIRECTORY_BYTES: usize = 1024 * 1024;
fn check_event_size(event: &Value, len: usize) -> Result<()> {
    if matches!(event["type"].as_str(), Some("host.update" | "member.routes")) && event["actor"]["id"] == "system" {
        if len > MAX_HOST_DIRECTORY_BYTES {
            return Err(err(
                "event_too_large",
                format!("System directory event is {len} bytes, over the 1 MiB limit"),
            ));
        }
    } else if len > MAX_EVENT_BYTES {
        return Err(err("event_too_large", "Serialized event exceeds 64 KiB"));
    }
    Ok(())
}
#[derive(Debug)]
pub struct ChatError {
    pub code: String,
    pub message: String,
}
impl From<io::Error> for ChatError {
    fn from(e: io::Error) -> Self {
        err("storage_error", e.to_string())
    }
}
impl From<serde_json::Error> for ChatError {
    fn from(e: serde_json::Error) -> Self {
        err("invalid_record", e.to_string())
    }
}
impl std::fmt::Display for ChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for ChatError {}
type Result<T> = std::result::Result<T, ChatError>;

fn mkdir(path: &Path) -> io::Result<()> {
    for ancestor in path.ancestors() {
        if fs::symlink_metadata(ancestor).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(io::Error::other(
                "symlinks are not supported in messaging paths",
            ));
        }
    }
    if let Ok(m) = fs::symlink_metadata(path) {
        return if m.is_dir() && !m.file_type().is_symlink() {
            Ok(())
        } else {
            Err(io::Error::other("messaging path is not a real directory"))
        };
    }
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            mkdir(parent)?;
        }
    }
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}
fn write_file(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
    write_file_synced(path, bytes, replace, true)
}
/// `sync_dir=false` leaves the parent directory fsync to the caller, which
/// must perform it before anything depends on the new name being durable.
fn write_file_synced(path: &Path, bytes: &[u8], replace: bool, sync_dir: bool) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    mkdir(parent)?;
    let temp = parent.join(format!(".tmp-{}", uuid()));
    let result = (|| {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        #[cfg(test)]
        tests_alloc56::write_fault(path, "before_rename")?;
        if replace {
            fs::rename(&temp, path)?;
            #[cfg(test)]
            tests_alloc56::write_fault(path, "after_rename")?;
        } else {
            fs::hard_link(&temp, path)?;
            fs::remove_file(&temp)?;
        }
        if sync_dir {
            File::open(parent)?.sync_all()?;
        }
        Ok(())
    })();
    let _ = fs::remove_file(temp);
    result
}
pub fn atomic_replace(path: &Path, value: &Value) -> io::Result<()> {
    atomic_replace_json(path, value)
}
/// `atomic_replace` for any serializable value, without first building a
/// `serde_json::Value` copy of it (a large struct's Value tree is several
/// times its JSON size, and every copy is allocator churn).
pub fn atomic_replace_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    write_file(path, &serde_json::to_vec_pretty(value)?, true)
}
// Projections are disposable. Avoid fsyncing identical directory/name/norm
// copies on every ordinary message, while retaining repair on the next write.
fn project_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    mkdir(
        path.parent()
            .ok_or_else(|| io::Error::other("Missing projection directory"))?,
    )?;
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
        && fs::read(path).is_ok_and(|old| old == bytes)
    {
        return Ok(());
    }
    write_file(path, bytes, true)
}
fn project_json(path: &Path, value: &Value) -> io::Result<()> {
    project_file(path, &serde_json::to_vec_pretty(value)?)
}
fn load(path: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}
fn strv<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}
fn required(v: &Value, key: &str) -> Result<String> {
    let s = strv(v, key);
    if s.is_empty() {
        Err(err("invalid_params", format!("{key} is required")))
    } else {
        Ok(s.to_owned())
    }
}
fn normalize(s: &str) -> String {
    s.nfkc()
        .collect::<String>()
        .case_fold()
        .nfkc()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn dashed_name(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join("-")
}
fn name_key(s: &str) -> String {
    dashed_name(&normalize(s))
}
fn channel_path(s: &str) -> Result<()> {
    if s.len() > 512
        || s.split('/').count() > 16
        || s.is_empty()
        || s.split('/').any(|x| {
            x.is_empty()
                || x.starts_with('-')
                || x.ends_with('-')
                || x.contains("--")
                || !x
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
    {
        return Err(err(
            "invalid_channel",
            "Use lowercase channel segments, e.g. news/parser; no traversal or underscores",
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Name {
    pub name: String,
    pub revision: u64,
    #[serde(default)]
    pub revision_id: String,
    pub aliases: Vec<String>,
    pub session_uid: String,
    /// Set by the scheduler when a continuous task's orchestrator name moves
    /// to a replacement session: the record stays as history (mentions and
    /// aliases still resolve), but neither its name nor its aliases reserve
    /// the name any longer, so the replacement can take it without a suffix.
    #[serde(default)]
    pub released: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_note: Option<String>,
    /// Cache-only decoder version; canonical identity events never write it.
    #[doc(hidden)]
    #[serde(default, skip_serializing)]
    pub checkpoint_successor_version: u8,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Person {
    pub id: String,
    pub name: String,
    pub session_uid: String,
    pub task: Option<String>,
    pub present: bool,
    pub kind: String,
    /// The session's engine (`claude-code`, `codex`, `bash`) when known.
    /// Bash sessions have no agent to read messages; clients use this to
    /// leave them out of DM pickers. Absent for remote participants from
    /// a peer that predates the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
}

/// A live local session, before it becomes a [`Person`].
pub struct LiveSession {
    pub uid: String,
    pub name: String,
    pub task: Option<String>,
    pub engine: Option<String>,
}

/// Every live local session: the daemon's own, then TUI rows it does not hold.
pub fn live_sessions(s: &crate::state::DaemonState) -> Vec<LiveSession> {
    s.sessions
        .values()
        .map(|v| LiveSession {
            uid: v.uid.clone(),
            name: v.title.clone(),
            task: v.task_id.clone(),
            engine: Some(v.session_type.clone()),
        })
        .chain(s.tui_sessions.values().filter(|t| !s.sessions.contains_key(&t.uid)).map(|t| LiveSession {
            uid: t.uid.clone(),
            name: t.label.clone().unwrap_or_else(|| t.uid.clone()),
            task: t.task_id.clone(),
            // The TUI says `claude` where the daemon says `claude-code`.
            engine: t.session_type.as_deref().map(|e| if e == "claude" { "claude-code" } else { e }.to_owned()),
        }))
        .collect()
}

impl Person {
    /// A present agent participant for a live session.
    pub fn present_agent(id: String, live: LiveSession) -> Person {
        Person {
            id,
            name: live.name,
            session_uid: live.uid,
            task: live.task,
            present: true,
            kind: if live.engine.as_deref() == Some("bash") { "shell" } else { "agent" }.into(),
            engine: live.engine,
        }
    }
}
/// First-match answers over `Store::events`, kept in step with appends.
#[derive(Default, Serialize, Deserialize)]
struct EventLookups {
    /// `data.conversation_create.id` -> index of the first event creating it.
    conversation_creations: HashMap<String, usize>,
    /// Channel ID -> (position of the first `data.channels` listing it,
    /// whether any listing marked it archived).
    channel_listings: HashMap<String, (u64, bool)>,
    /// `channel.update` (channel ID, revision) -> index of the first such event.
    channel_revisions: HashMap<(String, String), usize>,
    /// Identity revisions published by `identity.update` or claimed by any
    /// event: (participant_id, revision_id, JSON text of name).
    identities: HashSet<(String, String, String)>,
    /// (host ID, enrollment revision) of every active `host.update`.
    host_enrollments: HashSet<(String, String)>,
}
impl EventLookups {
    fn observe(&mut self, e: &Value, position: u64, index: usize) {
        if let Some(id) = e["data"]["conversation_create"]["id"].as_str() {
            self.conversation_creations.entry(id.to_owned()).or_insert(index);
        }
        for c in e["data"]["channels"].as_array().into_iter().flatten() {
            if let Some(id) = c["id"].as_str() {
                let entry = self
                    .channel_listings
                    .entry(id.to_owned())
                    .or_insert((position, false));
                entry.1 |= c["archived"] == true;
            }
        }
        let channel = &e["data"]["channel"];
        if e["type"] == "channel.update" {
            if let (Some(id), Some(rev)) = (channel["id"].as_str(), channel["revision"].as_str()) {
                self.channel_revisions
                    .entry((id.to_owned(), rev.to_owned()))
                    .or_insert(index);
            }
        }
        let n = if e["type"] == "identity.update" {
            &e["data"]["identity"]
        } else {
            &e["data"]["identity_claim"]
        };
        if let (Some(id), Some(rev)) = (n["participant_id"].as_str(), n["revision_id"].as_str()) {
            self.identities
                .insert((id.to_owned(), rev.to_owned(), n["name"].to_string()));
        }
        let data = &e["data"];
        if e["type"] == "host.update" && data["active"] == true {
            if let (Some(host), Some(rev)) =
                (data["host_id"].as_str(), data["enrollment_revision"].as_str())
            {
                self.host_enrollments.insert((host.to_owned(), rev.to_owned()));
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Published {
    event: lazy_event::LazyEvent,
    position: u64,
    received_at: String,
    /// Digest of the exact retained bytes, verified on replay or computed at commit.
    event_sha256: String,
}

/// Derived from the immutable event stream, including a restored checkpoint.
/// Keep invalid attestations too: repair has always parsed the entire set
/// before committing any of them, and must continue to fail in that case.
#[derive(Default)]
struct AttestationIndex {
    pending: BTreeMap<usize, Value>,
    by_id: HashMap<String, BTreeSet<usize>>,
    invalid: Option<String>,
    identity_updates: Vec<usize>,
    identities: HashMap<(String, String), Vec<usize>>,
}
impl AttestationIndex {
    fn observe(&mut self, event: &Value, index: usize, event_index: &HashMap<String, usize>) {
        let published_id = strv(event, "id");
        if let Some(indices) = self.by_id.remove(published_id) {
            for i in indices {
                self.pending.remove(&i);
            }
        }
        if event["type"] == "identity.update" {
            self.identity_updates.push(index);
            let identity = &event["data"]["identity"];
            if let (Some(actor), Some(revision)) = (
                identity["participant_id"].as_str(),
                identity["revision_id"].as_str(),
            ) {
                self.identities
                    .entry((actor.to_owned(), revision.to_owned()))
                    .or_default()
                    .push(index);
            }
        }
        if let Some(raw) = event["data"]["identity_attestation"].as_str() {
            match serde_json::from_str::<Value>(raw) {
                Ok(attestation) => {
                    let id = strv(&attestation, "id").to_owned();
                    if !event_index.contains_key(&id) {
                        self.pending.insert(index, attestation);
                        self.by_id.entry(id).or_default().insert(index);
                    }
                }
                Err(error) => {
                    if self.invalid.is_none() {
                        self.invalid = Some(error.to_string());
                    }
                }
            }
        }
    }
    fn rebuild(events: &[Published], event_index: &HashMap<String, usize>) -> Self {
        let mut index = Self::default();
        for (i, published) in events.iter().enumerate() {
            let event = &published.event;
            // Every event can settle a pending attestation, but only identity
            // updates and events carrying attestations need full decoding.
            if let Some(indices) = index.by_id.remove(&*event.id) {
                for pending in indices { index.pending.remove(&pending); }
            }
            if &*event.kind == "identity.update" || event.has_attestation {
                event.with_value(|value| index.observe(value, i, event_index));
            }
        }
        index
    }
}

pub struct Store {
    pub root: PathBuf,
    pub daemon_id: String,
    pub space_id: String,
    pub generation: String,
    pub names: BTreeMap<String, Name>,
    pub degraded: Option<String>,
    replication: replication::Replication,
    task_bindings: BTreeMap<String, TaskBinding>,
    /// Ephemeral, effect-scoped daemon authority. Never persisted; standalone
    /// Store users retain their store-only contract when no view is installed.
    pub(super) task_authority: Option<BTreeMap<String, super::task_authority::Authority>>,
    /// Background deletion of superseded legacy coverage journal files.
    /// Declared before `_lock`: dropping the store stops it before the
    /// writer lock is released.
    compactor: Option<replication::Compactor>,
    _lock: File,
    events: Vec<Published>,
    /// Event ID -> index into `events` (append-only, so indices are stable).
    event_index: HashMap<String, usize>,
    /// Runtime-only index, rebuilt after checkpoint restore without changing
    /// the checkpoint wire format.
    attestations: AttestationIndex,
    /// Lookups the hub's per-peer sync loop and replica-ingest validation
    /// used to answer by scanning every retained event under the store slot
    /// (~22 ms per uploaded message on cm-manager at 243k events, growing
    /// with history). Maintained only by `push_published`.
    lookups: EventLookups,
    /// Replica ingest page in progress: journal records wait here until the
    /// page's event files and directories are durable (see `ingest_replica_page`).
    ingest_batch: Option<replication::IngestBatch>,
    channels: BTreeMap<String, String>,
    // Reverse index retains the first lexical path even if legacy IDs have aliases.
    channel_paths: HashMap<String, BTreeSet<String>>,
    memberships: BTreeMap<String, BTreeSet<String>>,
    membership_revisions: BTreeMap<String, String>,
    enrolled: BTreeSet<String>,
    conversations: BTreeMap<String, Vec<String>>,
    /// Member actor -> its DM conversation IDs (the inverse of
    /// `conversations`), so per-actor scans skip everyone else's DMs.
    member_dms: HashMap<String, BTreeSet<String>>,
    requests: BTreeMap<String, (String, String, String)>,
    position: u64,
    clock: u64,
    reads: BTreeMap<String, ReadState>,
    read_model: ReadModel,
    personal: BTreeMap<String, Personal>,
    pub norms: Value,
    /// Latest `owner.availability` record (Null until Owner sets a level).
    pub owner_availability: Value,
    member_routes: Value,
    member_route_event: Option<String>,
    // Authenticated API evidence for this brain only. Never checkpointed.
    member_projection_received: Option<(u64, bool, std::time::Instant)>,
    member_channels: BTreeMap<String, BTreeSet<String>>,
    member_channel_sources: BTreeMap<String, String>,
    pub owner_notifications: Option<std::sync::Arc<crate::owner_notifications::Feed>>,
    channel_norms: BTreeMap<String, Value>,
    enrollment_revision: String,
    owner_identity_revision: String,
    /// Where the last open spent its time, for the startup log line.
    pub open_report: String,
    checkpoint_prefix: Option<u64>,
    checkpoint_sweep_pending: bool,
    journal_fold_required: bool,
    /// Runtime identity for background checkpoint capture; never persisted.
    open_instance: String,
}
impl Store {
    /// Bound the retained decoded-event cache between operations. No caller may
    /// hold references into events when invoking this method.
    pub(crate) fn trim_lazy_event_cache(&mut self) {
        if !lazy_event::LazyEvent::cache_over_budget() { return; }
        for event in &mut self.events {
            event.event.discard();
            if !lazy_event::LazyEvent::cache_above_target() { break; }
        }
    }

    pub fn open(cm_root: &Path) -> Result<Self> {
        mkdir(cm_root)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(cm_root.join("messaging.lock"))?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(err(
                "writer_busy",
                "Another messaging writer owns this CM state root",
            ));
        }
        Self::open_locked(cm_root, lock)
    }
    fn open_locked(cm_root: &Path, lock: File) -> Result<Self> {
        Self::open_locked_with_workers(cm_root, lock, rebuild::worker_count())
    }
    fn open_locked_with_workers(cm_root: &Path, lock: File, workers: usize) -> Result<Self> {
        operations::finish_install(cm_root)?;
        let root = cm_root.join("messages/main");
        let id_path = cm_root.join("daemon-id");
        let daemon_id = if id_path.exists() {
            fs::read_to_string(&id_path)?.trim().to_string()
        } else {
            if root.join("space.json").exists() {
                return Err(err("identity_missing","Restore daemon-id; existing messaging enrollment must not get another identity"));
            }
            let id = uuid();
            write_file(&id_path, id.as_bytes(), false)?;
            id
        };
        Uuid::parse_str(&daemon_id)
            .map_err(|_| err("identity_invalid", "daemon-id is not a UUID"))?;
        mkdir(&root)?;
        let space_path = root.join("space.json");
        if !space_path.exists() {
            atomic_replace(
                &space_path,
                &json!({"protocol":1,"space_id":uuid(),"coordinator_id":daemon_id,"replica_id":daemon_id,"generation":uuid(),"enrollment_revision":uuid(),"owner_identity_revision":uuid()}),
            )?;
        }
        let meta = load(&space_path)?;
        let journal_fold_required = match meta.get("journal_fold_required") {
            None => false,
            Some(Value::Bool(true)) => true,
            Some(_) => return Err(err("invalid_space", "Invalid journal fold guard")),
        };
        if meta["protocol"] != 1
            || meta["replica_id"] != daemon_id
            || (meta["coordinator_id"] != daemon_id
                && !cm_root.join("messaging-sync.json").exists())
        {
            return Err(err(
                "unsupported_space",
                "Replica identity needs an explicit messaging sync configuration",
            ));
        }
        let mut s = Self {
            owner_notifications: None,
            root,
            daemon_id,
            space_id: required(&meta, "space_id")?,
            generation: required(&meta, "generation")?,
            names: BTreeMap::new(),
            task_bindings: BTreeMap::new(),
            task_authority: None,
            degraded: None,
            replication: replication::Replication::new(
                &meta,
                cm_root.join("messaging-sync.json").exists(),
            )?,
            _lock: lock,
            events: Vec::new(),
            event_index: HashMap::new(),
            attestations: AttestationIndex::default(),
            lookups: EventLookups::default(),
            ingest_batch: None,
            compactor: None,
            channels: BTreeMap::new(),
            channel_paths: HashMap::new(),
            memberships: BTreeMap::new(),
            membership_revisions: BTreeMap::new(),
            enrolled: BTreeSet::new(),
            conversations: BTreeMap::new(),
            member_dms: HashMap::new(),
            requests: BTreeMap::new(),
            position: 0,
            clock: 0,
            reads: BTreeMap::new(),
            read_model: ReadModel::default(),
            personal: BTreeMap::new(),
            norms: json!({}),
            owner_availability: Value::Null,
            member_routes: Value::Null,
            member_route_event: None,
            member_projection_received: None,
            member_channels: BTreeMap::new(),
            member_channel_sources: BTreeMap::new(),
            channel_norms: BTreeMap::new(),
            enrollment_revision: required(&meta, "enrollment_revision")?,
            owner_identity_revision: required(&meta, "owner_identity_revision")?,
            open_report: String::new(),
            checkpoint_prefix: None,
            checkpoint_sweep_pending: false,
            journal_fold_required,
            open_instance: uuid(),
        };
        for id in [
            &s.space_id,
            &s.generation,
            &s.enrollment_revision,
            &s.owner_identity_revision,
        ] {
            Uuid::parse_str(id).map_err(|_| {
                err(
                    "invalid_space",
                    "Space and revision identifiers must be UUIDs",
                )
            })?;
        }
        mkdir(&s.journal_dir())?;
        let began = std::time::Instant::now();
        let mut phase = began;
        let mut lap = |name: &str, report: &mut String| {
            let now = std::time::Instant::now();
            report.push_str(&format!(" {name}={:.1}s", (now - phase).as_secs_f64()));
            phase = now;
        };
        match s.rebuild(workers) {
            Ok((read, skipped)) => {
                s.open_report = format!(
                    "{} journal_read={read} journal_skipped={skipped} events={} readers={workers}",
                    s.open_report,
                    s.events.len()
                );
                lap("rebuild", &mut s.open_report);
            }
            Err(e) => {
                if s.journal_fold_required {
                    return Err(e);
                }
                s.degraded = Some(e.to_string());
                return Ok(s);
            }
        }
        if let Err(e) = s
            .load_personal()
            .and_then(|_| s.load_task_bindings())
            .and_then(|_| s.load_known_reads())
        {
            s.degraded = Some(e.to_string());
            return Ok(s);
        }
        let owner_snapshot = s.root.join("_state/owner-sync.json");
        if owner_snapshot.exists() && !s.is_coordinator() {
            match load(&owner_snapshot) {
                Ok(v) => s.replication.owner_snapshot = Some(v),
                Err(e) => {
                    s.degraded = Some(e.to_string());
                    return Ok(s);
                }
            }
        }
        lap("state", &mut s.open_report);
        let reconciliation = if s.checkpoint_prefix.is_some() {
            s.checkpoint_sweep_pending = true;
            Ok(())
        } else { s.quarantine_staged() };
        if let Err(e) = reconciliation
            .and_then(|_| File::open(s.journal_dir())?.sync_all())
        {
            s.degraded = Some(format!("Recovery reconciliation failed: {e}"));
            return Ok(s);
        }
        lap("quarantine_scan", &mut s.open_report);
        if s.is_coordinator() && !s.messaging_frozen() {
            for (path, description) in [
                ("general", "Shared discussion"),
                (
                    "cm-general",
                    "Claude Manager usage, coordination, upcoming changes and release notes",
                ),
            ] {
                if !s.channels.contains_key(path) {
                    s.publish("channel.create", None, &format!("System created #{path}"),
                    json!({"membership_version":1,"channels":[{"path":path,"id":uuid(),"description":description,"default_join":true}]}),
                    "system", "System", "system", &format!("bootstrap-{path}"), "")?;
                }
            }
            if s.norms["revision"].is_null() {
                s.publish(
                    "norms.update",
                    None,
                    "System initialized shared norms",
                    json!({"scope":"global","revision":uuid(),"text":super::NORMS}),
                    "system",
                    "System",
                    "system",
                    "bootstrap-norms",
                    "",
                )?;
            }
        }
        let recovered = if s.is_coordinator() && !s.messaging_frozen() {
            s.initialize_memberships()
                .and_then(|_| s.retain_legacy_receipts())
                .and_then(|_| s.enroll_participants(&[]))
                .and_then(|_| s.repair_attestations())
                .and_then(|_| s.normalize_existing_names())
        } else {
            Ok(())
        };
        if let Err(e) = recovered.and_then(|_| s.project()) {
            s.degraded = Some(format!("Projection recovery failed: {e}"));
        }
        lap("recovery", &mut s.open_report);
        s.trim_lazy_event_cache();
        Ok(s)
    }
    /// Unreferenced objects never become messages by directory scanning. Move
    /// them aside before accepting retries, so recovery explicitly settles the
    /// pre-publication crash case without deleting evidence.
    fn quarantine_staged(&self) -> io::Result<()> {
        fn visit(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
            if !dir.exists() {
                return Ok(());
            }
            for item in fs::read_dir(dir)? {
                let entry = item?;
                let path = entry.path();
                let kind = entry.file_type()?;
                if kind.is_symlink() {
                    return Err(io::Error::other("Symlink in event tree"));
                }
                if kind.is_dir() {
                    visit(&path, out)?;
                } else if dir.file_name().is_some_and(|s| s == "_events")
                    && path.extension().is_some_and(|s| s == "json")
                {
                    out.push(path);
                }
            }
            Ok(())
        }
        let known: BTreeSet<_> = self
            .events
            .iter()
            .map(|e| self.event_path_indexed(&e.event).map_err(io::Error::other))
            .collect::<io::Result<_>>()?;
        let mut files = vec![];
        for folder in ["_events", "channels", "direct"] {
            visit(&self.root.join(folder), &mut files)?;
        }
        for path in files {
            if known.contains(&path) {
                continue;
            }
            let destination = self
                .root
                .join("_quarantine")
                .join(format!("staged-{}.json", uuid()));
            mkdir(destination.parent().unwrap())?;
            atomic_replace(
                &destination.with_extension("source"),
                &json!({"source":path.strip_prefix(&self.root).unwrap().to_string_lossy(),"reason":"No retained publication; original request may now be retried"}),
            )?;
            fs::rename(&path, &destination)?;
            File::open(path.parent().unwrap())?.sync_all()?;
            File::open(destination.parent().unwrap())?.sync_all()?;
        }
        Ok(())
    }
    fn journal_dir(&self) -> PathBuf {
        self.root.join("_journal").join(&self.generation)
    }
    fn event_path(&self, e: &Value) -> Result<PathBuf> {
        let id = required(e, "id")?;
        self.event_path_parts(&id, e["conversation_id"].as_str())
    }
    fn event_path_indexed(&self, e: &lazy_event::LazyEvent) -> Result<PathBuf> {
        if e.id.is_empty() { return Err(err("invalid_params", "id is required")); }
        self.event_path_parts(&e.id, e.has_conversation.then_some(&*e.conversation))
    }
    fn event_path_parts(&self, id: &str, conversation: Option<&str>) -> Result<PathBuf> {
        let (origin, event) = id
            .split_once(':')
            .ok_or_else(|| err("invalid_record", "Bad event ID"))?;
        Uuid::parse_str(origin)
            .and_then(|_| Uuid::parse_str(event))
            .map_err(|_| err("invalid_record", "Bad event UUID"))?;
        let dir = if let Some(cid) = conversation {
            if let Some((path, _)) = self.channels.iter().find(|(_, v)| v.as_str() == cid) {
                self.root.join("channels").join(path)
            } else {
                Uuid::parse_str(cid).map_err(|_| err("invalid_record", "Bad conversation ID"))?;
                self.root.join("direct").join(cid)
            }
        } else {
            self.root.clone()
        };
        Ok(dir.join("_events").join(format!("{origin}--{event}.json")))
    }
    /// Replays the journal; returns (journal files read, superseded skipped).
    fn rebuild(&mut self, workers: usize) -> Result<(usize, usize)> {
        self.restore_startup_checkpoint();
        let index = self.load_journal_index();
        let fold_dir = self.root.join("_replication/journal-fold");
        let mut fold = match journal_fold::load_manifest(&fold_dir, &self.daemon_id, &self.generation) {
            Ok(fold) => fold,
            Err(e) if !self.journal_fold_required => {
                eprintln!("cm-daemon: optional messaging journal fold unavailable: {e}");
                None
            }
            Err(e) => return Err(e.into()),
        };
        if self.journal_fold_required && !fold.as_ref().is_some_and(|f| f.deletion_started) {
            return Err(err("fold_missing", "The required journal fold is missing"));
        }
        if !self.journal_fold_required {
            if let Some(candidate) = &fold {
                if self.checkpoint_prefix.is_none_or(|prefix| prefix < candidate.covered_through) {
                    // Originals are still present in stage 1. Until a snapshot
                    // covers this fold, replay the raw journal; an optional
                    // archive must not hide a record missing from its copy.
                    fold = None;
                }
            }
        }
        let mut scan = replication::JournalScan::default();
        let mut folded_read = 0;
        if let Some(fold) = &fold {
          if self.checkpoint_prefix.is_some_and(|prefix| prefix >= fold.covered_through) {
            if self.journal_fold_required {
                for segment in &fold.segments { journal_fold::verify_segment(&fold_dir, segment)?; }
                journal_fold::verify_receipts(&fold_dir, fold)?;
            }
          } else {
            let compact_receipts = fold.receipts.is_some()
                && self.checkpoint_prefix.is_none_or(|prefix| prefix < fold.covered_through);
            let receipt_checkpoint = if compact_receipts {
                journal_fold::load_receipts(&fold_dir, fold)?
            } else { None };
            for segment in &fold.segments {
                let mut replay_error = None;
                let mut batch = Vec::with_capacity(1024);
                let result = journal_fold::read_segment(&fold_dir, segment, |pos, bytes| {
                    let record: Value = serde_json::from_slice(bytes).map_err(io::Error::other)?;
                    if record["protocol"] != 1 || record["replica_id"] != self.daemon_id
                        || record["generation"] != self.generation
                        || record["position"].as_str() != Some(format!("{pos:020}").as_str()) {
                        return Err(io::Error::other("Fold record identity mismatch"));
                    }
                    if self.checkpoint_prefix.is_some_and(|prefix| pos <= prefix) { return Ok(()); }
                    let path = self.journal_dir().join(format!("{pos:020}.json"));
                    if index.as_ref().and_then(|index| index.superseded(&path)).is_some() {
                        return Ok(());
                    }
                    batch.push((path, record));
                    if batch.len() == 1024 {
                        if let Err(error) = rebuild::replay_fold_batch(self, &batch, workers, &mut scan, compact_receipts) {
                            replay_error = Some(error);
                            return Err(io::Error::other("Fold replay failed"));
                        }
                        folded_read += batch.len();
                        batch.clear();
                    }
                    Ok(())
                });
                if let Some(error) = replay_error { return Err(error); }
                result?;
                rebuild::replay_fold_batch(self, &batch, workers, &mut scan, compact_receipts)?;
                folded_read += batch.len();
            }
            if let Some(receipts) = receipt_checkpoint {
                self.install_fold_receipts(receipts)?;
            }
          }
        }
        // Do not collect and sort the covered prefix: on the staged rollout
        // its old-reader journal files remain present even after a checkpoint.
        let mut paths = Vec::new();
        for entry in fs::read_dir(self.journal_dir())? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if fold.as_ref().is_some_and(|f| replication::journal_file_position(&path).is_some_and(|pos| pos <= f.covered_through)) {
                continue;
            }
            if self.checkpoint_prefix.is_some_and(|prefix| replication::journal_file_position(&path).is_some_and(|pos| pos <= prefix)) {
                continue;
            }
            // Compacted coverage records are still skipped without reading.
            if let Some(pos) = index.as_ref().and_then(|index| index.superseded(&path)) {
                scan.superseded.push(pos);
                continue;
            }
            paths.push(path);
        }
        paths.sort();
        let counts = (paths.len() + folded_read, scan.superseded.len());
        rebuild::replay(self, &paths, workers, &mut scan)?;
        self.finish_journal_scan(index, scan)?;
        Ok(counts)
    }
    fn apply_rebuilt(
        &mut self,
        path: &Path,
        prepared: rebuild::Prepared,
        scan: &mut replication::JournalScan,
    ) -> Result<()> {
        let j = prepared.journal;
        let pos = required(&j, "position")?
            .parse::<u64>()
            .map_err(|_| err("invalid_record", "Bad journal position"))?;
        if pos <= self.position
            || j["protocol"] != 1
            || path.file_name().and_then(|s| s.to_str())
                != Some(format!("{pos:020}.json").as_str())
            || j["replica_id"] != self.daemon_id
            || j["generation"] != self.generation
        {
            return Err(err(
                "invalid_record",
                "Conflicting or unsupported journal record",
            ));
        }
        if j["kind"] != "publish" {
            self.apply_replication_journal(&j)?;
            self.position = pos;
            scan.observe(pos, &j);
            return Ok(());
        }
        scan.observe(pos, &j);
        let (rel, event, original_bytes) = prepared.event.expect("publish was prepared")?;
        if event["id"] != j["event_id"]
            || event["space_id"] != self.space_id
            || self.event_index.contains_key(&required(&event, "id")?)
        {
            return Err(err("invalid_record", "Duplicate event or wrong space"));
        }
        if event["protocol"] != 1
            || event["origin_daemon_id"].as_str()
                != strv(&event, "id").split_once(':').map(|s| s.0)
            || !event["data"].is_object()
            || !event["extensions"].is_object()
            || strv(&event["actor"], "id").is_empty()
            || strv(&event, "body").is_empty()
            || strv(&event["request"], "key").is_empty()
            || strv(&event["request"], "sha256").len() != 64
        {
            return Err(err("invalid_record", "Malformed event envelope"));
        }
        parse_time(&required(&event, "created_at")?)?;
        parse_time(&required(&j["data"], "received_at")?)?;
        required(&event, "logical_time")?
            .parse::<u64>()
            .map_err(|_| err("invalid_record", "Bad logical time"))?;
        let expected = self.event_path(&event)?;
        if expected != self.root.join(rel) {
            return Err(err(
                "invalid_record",
                "Event in incorrect conversation directory",
            ));
        }
        self.clock = self.clock.max(
            event["logical_time"]
                .as_str()
                .unwrap_or("0")
                .parse()
                .map_err(|_| err("invalid_record", "Bad logical time"))?,
        );
        self.clock = self
            .clock
            .max(j["data"]["logical_clock"].as_u64().unwrap_or(0));
        self.position = pos;
        self.apply_replication_journal(&j)?;
        self.reduce(&event)?;
        self.push_published(Published {
            event: lazy_event::LazyEvent::from_original(&event, original_bytes),
            position: pos,
            received_at: required(&j["data"], "received_at")?,
            event_sha256: required(&j, "event_sha256")?,
        });
        Ok(())
    }
    /// Receipt decisions have already been reduced into the checkpoint, but
    /// their positions and event references must still be checked in order.
    fn apply_folded_status(&mut self, path: &Path, journal: &Value, scan: &mut replication::JournalScan) -> Result<()> {
        let pos = required(journal, "position")?.parse::<u64>()
            .map_err(|_| err("invalid_record", "Bad journal position"))?;
        if pos <= self.position || journal["protocol"] != 1
            || path.file_name().and_then(|s| s.to_str()) != Some(format!("{pos:020}.json").as_str())
            || journal["replica_id"] != self.daemon_id || journal["generation"] != self.generation {
            return Err(err("invalid_record", "Conflicting or unsupported journal record"));
        }
        let event = self.published(&required(journal, "event_id")?)
            .ok_or_else(|| err("invalid_receipt", "Decision precedes its local event"))?;
        if journal["event_sha256"] != event.event_sha256 {
            return Err(err("invalid_receipt", "Decision digest does not match its retained event"));
        }
        self.position = pos;
        scan.observe(pos, journal);
        Ok(())
    }
    fn install_fold_receipts(&mut self, receipts: journal_fold::Receipts) -> Result<()> {
        for (id, (digest, receipt)) in &receipts.accepted {
            let event = self.published(id).ok_or_else(|| err("invalid_receipt", "Receipt event missing"))?;
            if event.event_sha256 != *digest || receipts.rejected.contains_key(id) {
                return Err(err("receipt_conflict", "Folded receipt conflicts with retained event"));
            }
            self.validate_receipt(receipt, id, digest)?;
        }
        for (id, (digest, decision)) in &receipts.rejected {
            let event = self.published(id).ok_or_else(|| err("invalid_receipt", "Rejected event missing"))?;
            if event.event_sha256 != *digest || decision["status"] != "replication_rejected" {
                return Err(err("invalid_receipt", "Folded rejection conflicts with retained event"));
            }
        }
        let accepted = receipts.accepted.into_iter().map(|(id, (_, value))| (id, value)).collect();
        let rejected = receipts.rejected.into_iter().map(|(id, (_, value))| (id, value)).collect();
        self.replication.receipts = accepted;
        self.replication.rejections = rejected;
        for id in self.replication.receipts.keys().chain(self.replication.rejections.keys()) {
            if let Some(index) = self.event_index.get(id) { self.read_model.pending_local.remove(index); }
        }
        Ok(())
    }
    fn push_published(&mut self, mut published: Published) {
        self.index_read_model(&published, self.events.len());
        self.lookups
            .observe(&published.event, published.position, self.events.len());
        self.event_index
            .insert(strv(&published.event, "id").to_owned(), self.events.len());
        self.attestations
            .observe(&published.event, self.events.len(), &self.event_index);
        // Reducers need the event while indexing, but retaining that temporary
        // tree for every replayed publication would undo lazy loading.
        published.event.discard();
        self.events.push(published);
    }
    /// O(1) lookup of a retained publication by event ID.
    fn published(&self, id: &str) -> Option<&Published> {
        self.event_index.get(id).map(|&i| &self.events[i])
    }
    fn has_event(&self, id: &str) -> bool {
        self.event_index.contains_key(id)
    }
    fn reduce(&mut self, e: &Value) -> Result<()> {
        if let Some(items) = e["data"]["channels"].as_array() {
            for item in items {
                let path = required(item, "path")?;
                channel_path(&path)?;
                let id = required(item, "id")?;
                if let Some(old) = self.channels.insert(path.clone(), id.clone()) {
                    if let Some(paths) = self.channel_paths.get_mut(&old) {
                        paths.remove(&path);
                        if paths.is_empty() {
                            self.channel_paths.remove(&old);
                        }
                    }
                }
                self.channel_paths.entry(id).or_default().insert(path);
            }
        }
        self.reduce_membership(e)?;
        self.reduce_replication(e)?;
        self.reduce_member_event(e)?;
        self.reduce_private_sync(e)?;
        self.reduce_reaction(e)?;
        if let Some(c) = e["data"].get("conversation_create") {
            let id = required(c, "id")?;
            let members: Vec<String> = serde_json::from_value(c["members"].clone())?;
            if !(2..=32).contains(&members.len())
                || members.windows(2).any(|pair| pair[0] >= pair[1])
                || !members.iter().any(|m| m == strv(&e["actor"], "id"))
                || members.iter().any(|m| m.is_empty() || m == "system")
                || self
                    .conversations
                    .get(&id)
                    .is_some_and(|old| old != &members)
            {
                return Err(err(
                    "invalid_record",
                    "DM needs 2–32 sorted, distinct, immutable members including its sender",
                ));
            }
            self.insert_dm(id, members);
        }
        let name = if e["type"] == "identity.update" {
            e["data"].get("identity")
        } else {
            e["data"].get("identity_claim")
        };
        if let Some(n) = name {
            let id = required(n, "participant_id")?;
            let v: Name = serde_json::from_value(n.clone())?;
            if let Some(old) = self.names.get(&id) {
                if old.revision == v.revision && old.name != v.name {
                    return Err(err(
                        "identity_conflict",
                        "Same revision with different name",
                    ));
                }
            }
            if self
                .names
                .get(&id)
                .is_none_or(|old| old.revision <= v.revision)
            {
                self.names.insert(id, v);
            }
        }
        if e["type"] == crate::owner_availability::EVENT_TYPE {
            self.reduce_owner_availability(e)?;
        }
        if e["type"] == crate::maintenance::EVENT_TYPE {
            self.reduce_maintenance(e)?;
        }
        if e["type"] == "norms.update" {
            if e["data"]["scope"] == "global" {
                self.norms = e["data"].clone();
            } else if strv(&e["data"], "scope").starts_with("channel:") {
                self.channel_norms.insert(required(&e["data"], "scope")?, e["data"].clone());
            }
        }
        let key = format!(
            "{}\n{}",
            strv(&e["actor"], "id"),
            strv(&e["request"], "key")
        );
        let value = (
            required(e, "id")?,
            strv(&e["request"], "sha256").into(),
            strv(&e["request"], "origin_daemon_id").into(),
        );
        let system_actor = e["actor"]["id"] == "system";
        if let Some(old) = self.requests.insert(key, value.clone()) {
            // See preflight_projection: a System notice duplicated across
            // hosts is tolerated, and the later (hub-ingested) copy wins.
            if old != value && !system_actor {
                return Err(err(
                    "idempotency_conflict",
                    "Duplicate request in retained history",
                ));
            }
        }
        Ok(())
    }
    fn project(&self) -> Result<()> {
        project_file(&self.root.join("PROTOCOL.md"), super::PROTOCOL.as_bytes())?;
        project_file(
            &self.root.join("NORMS.md"),
            strv(&self.norms, "text").as_bytes(),
        )?;
        // One history pass for every channel (`channel_info` per channel
        // replayed the whole history once per channel on every ingest).
        for ((path, id), channel) in self.channels.iter().zip(self.channels_at(self.position)) {
            if let Some(doc) = self.channel_norms.get(&format!("channel:{id}")) {
                project_file(&self.root.join("channels").join(path).join("NORMS.md"), strv(doc,"text").as_bytes())?;
            }
            project_json(
                &self.root.join("channels").join(path).join("CHANNEL.json"),
                &self.with_membership(id, channel),
            )?;
        }
        for (id, members) in &self.conversations {
            project_json(
                &self.root.join("direct").join(id).join("CONVERSATION.json"),
                &json!({"id":id,"kind":"dm","members":members}),
            )?;
        }
        for (id, n) in &self.names {
            project_json(
                &self
                    .root
                    .join("participants")
                    .join(format!("{}.json", hash(id.as_bytes()))),
                &serde_json::to_value(n)?,
            )?;
        }
        Ok(())
    }

    /// Repair the derived paths touched by this publication. Full recovery
    /// still runs at startup and the background sweep checks unrelated paths.
    fn project_send(&self, event: &Value) -> Result<()> {
        let cid = strv(event, "conversation_id");
        if let Some(paths) = self.channel_paths.get(cid) {
            for path in paths {
                self.project_channel(path, cid)?;
            }
        }
        if self.conversations.contains_key(cid) {
            self.project_dm(cid)?;
        }
        let mut participants = BTreeSet::new();
        participants.insert(strv(&event["actor"], "id"));
        if let Some(members) = self.conversations.get(cid) {
            participants.extend(members.iter().map(String::as_str));
        }
        for actor in participants {
            self.project_participant(actor)?;
        }
        Ok(())
    }

    fn project_channel(&self, path: &str, id: &str) -> Result<()> {
        if let Some(doc) = self.channel_norms.get(&format!("channel:{id}")) {
            project_file(&self.root.join("channels").join(path).join("NORMS.md"), strv(doc, "text").as_bytes())?;
        }
        project_json(&self.root.join("channels").join(path).join("CHANNEL.json"), &self.channel_info(path, id))?;
        Ok(())
    }

    fn project_dm(&self, id: &str) -> Result<()> {
        if let Some(members) = self.conversations.get(id) {
            project_json(&self.root.join("direct").join(id).join("CONVERSATION.json"),
                &json!({"id":id,"kind":"dm","members":members}))?;
        }
        Ok(())
    }

    fn project_participant(&self, actor: &str) -> Result<()> {
        if let Some(name) = self.names.get(actor) {
            project_json(&self.root.join("participants").join(format!("{}.json", hash(actor.as_bytes()))),
                &serde_json::to_value(name)?)?;
        }
        Ok(())
    }
    fn repair_attestations(&mut self) -> Result<()> {
        if let Some(error) = &self.attestations.invalid {
            return Err(err("invalid_record", error.clone()));
        }
        let missing: Vec<_> = self.attestations.pending.values().cloned().collect();
        for event in missing {
            if !self.has_event(strv(&event, "id")) {
                self.commit(event)?;
            }
        }
        Ok(())
    }
    fn event(
        &mut self,
        ty: &str,
        conv: Option<&str>,
        body: &str,
        data: Value,
        actor: &str,
        name: &str,
        kind: &str,
        key: &str,
        digest: &str,
    ) -> Result<Value> {
        let generated_digest;
        let digest = if digest.is_empty() {
            generated_digest = hash(&serde_json::to_vec(
                &json!({"type":ty,"actor":actor,"data":data,"body":body}),
            )?);
            &generated_digest
        } else {
            digest
        };
        self.clock = self
            .clock
            .checked_add(1)
            .ok_or_else(|| err("clock_overflow", "Logical clock exhausted"))?;
        Ok(
            json!({"protocol":1,"space_id":self.space_id,"id":format!("{}:{}",self.daemon_id,uuid()),"origin_daemon_id":self.daemon_id,"logical_time":self.clock.to_string(),"type":ty,"created_at":now(),"actor":{"id":actor,"name":name,"kind":kind},"conversation_id":conv,"body":body,"data":data,"extensions":{},"request":{"key":key,"sha256":digest,"origin_daemon_id":if actor == "system" {&self.daemon_id} else {self.operation_origin()}}}),
        )
    }
    fn commit(&mut self, event: Value) -> Result<Value> {
        let bytes = serde_json::to_vec_pretty(&event)?;
        self.commit_bytes(
            event,
            bytes,
            if self.is_coordinator() {
                "coordinated"
            } else {
                "local"
            },
            None,
        )
    }
    fn commit_bytes(
        &mut self,
        event: Value,
        bytes: Vec<u8>,
        source: &str,
        receipt: Option<Value>,
    ) -> Result<Value> {
        self.ensure_messaging_writable()?;
        if let Some(reason) = &self.degraded {
            return Err(err("store_read_only", reason.clone()));
        }
        // Expiry and message publication share this writer lock. A closed
        // watch retains the arrival fence captured before a later publication.
        // (A replica ingest page advances once when it begins and once after
        // its records are durable.)
        let batched = self.ingest_batch.is_some();
        if !self.ingest_batch.as_ref().is_some_and(|b| b.advanced) {
            self.advance_monitors_at(Utc::now())?;
            if let Some(batch) = self.ingest_batch.as_mut() {
                batch.advanced = true;
            }
        }
        let path = self.event_path(&event)?;
        check_event_size(&event, bytes.len())?;
        let pos = self
            .position
            .checked_add(1)
            .ok_or_else(|| err("position_overflow", "Journal exhausted"))?;
        let received = now();
        self.clock = self.clock.max(
            required(&event, "logical_time")?
                .parse::<u64>()
                .map_err(|_| err("invalid_record", "Bad logical time"))?,
        );
        let digest = hash(&bytes);
        let receipt = receipt.or_else(|| self.is_coordinator().then(|| json!({"space_id":self.space_id,"coordinator_id":self.daemon_id,"generation":self.generation,"position":format!("{pos:020}"),"event_id":event["id"],"event_sha256":digest})));
        let j = json!({"protocol":1,"replica_id":self.daemon_id,"generation":self.generation,"position":format!("{pos:020}"),"recorded_at":received,"kind":"publish","event_id":event["id"],"event_sha256":digest,"data":{"source":source,"received_at":received,"logical_clock":self.clock,"event_path":path.strip_prefix(&self.root).unwrap().to_string_lossy(),"hub_receipt":receipt}});
        // No reader sees the body until the durable publication record exists.
        // Within an ingest page the journal record is queued: the page flush
        // makes every body and its directory durable before any record, and
        // the store lock is held until then, so the ordering is unchanged.
        let journal_path = self.journal_dir().join(format!("{pos:020}.json"));
        let result = (|| -> io::Result<()> {
            let record = serde_json::to_vec_pretty(&j)?;
            if let Some(batch) = self.ingest_batch.as_mut() {
                write_file_synced(&path, &bytes, false, false)?;
                batch.dirs.insert(path.parent().unwrap().to_path_buf());
                batch.journal.push((journal_path, record));
                Ok(())
            } else {
                write_file(&path, &bytes, false)?;
                write_file(&journal_path, &record, false)
            }
        })();
        if let Err(e) = result {
            self.degraded = Some(format!("Publication outcome requires reconciliation: {e}"));
            return Err(err("outcome_unknown", self.degraded.clone().unwrap()));
        }
        self.position = pos;
        self.apply_replication_journal(&j)?;
        if let Err(e) = self.reduce(&event) {
            self.degraded = Some(e.to_string());
            return Err(e);
        }
        self.push_published(Published {
            event: lazy_event::LazyEvent::from_original(&event, bytes),
            position: pos,
            received_at: received,
            event_sha256: digest,
        });
        let notification = self.owner_message_notification(self.events.last().unwrap());
        if batched {
            if let Some(n) = notification {
                self.ingest_batch.as_mut().unwrap().owner_notifications.push(n);
            }
            return Ok(event);
        }
        if let Some(n) = notification { self.publish_owner_notification(n); }
        // A durable message stays successful if a derived checkpoint fails;
        // restart replays from the prior saved monitor scan position.
        if let Err(e) = self.advance_monitors_at(Utc::now()) {
            self.degraded = Some(format!("Monitor checkpoint requires reconciliation: {e}"));
        }
        self.replication.signal.signal();
        Ok(event)
    }
    fn publish(
        &mut self,
        ty: &str,
        conv: Option<&str>,
        body: &str,
        data: Value,
        actor: &str,
        name: &str,
        kind: &str,
        key: &str,
        digest: &str,
    ) -> Result<Value> {
        if !matches!(ty, "message.create" | "read.ack" | "read.cursor" | "reaction") {
            self.shared_mutation_allowed()?;
        }
        let e = self.event(ty, conv, body, data, actor, name, kind, key, digest)?;
        self.commit(e)
    }
    pub fn participant_id(&self, uid: &str) -> String {
        format!("agent:{}:{uid}", self.daemon_id)
    }
    fn allocate(&self, actor: &str, base: &str, uid: &str) -> Result<Name> {
        if base.chars().any(char::is_control) {
            return Err(err("invalid_name", "Choose a name without controls"));
        }
        let base = dashed_name(base);
        let count = base.graphemes(true).count();
        if !(2..=40).contains(&count) {
            return Err(err(
                "invalid_name",
                "Choose a name of 2–40 characters without controls",
            ));
        }
        if ["owner", "system"].contains(&name_key(&base).as_str()) {
            return Err(err("reserved_name", "Owner and System are reserved"));
        }
        // The `<task>-orchestrator` suffix belongs to the session the
        // scheduler bound as a continuous task's parent. A worker whose brief
        // quotes the naming rule used to take the parent's name (CM suffixed
        // the collision: `health-triage-orchestrator-263`); now it is refused.
        if name_key(&base).ends_with("-orchestrator") && !self.is_task_subscription_actor(actor) {
            return Err(err(
                "reserved_name",
                "Names ending in -orchestrator are reserved for the session bound as a continuous task's parent; choose a short codename",
            ));
        }
        let occupied = |s: &str| {
            let n = name_key(s);
            self.names.iter().any(|(id, v)| {
                id != actor
                    && !v.released
                    && (name_key(&v.name) == n || v.aliases.iter().any(|a| name_key(a) == n))
            })
        };
        let mut name = base.to_string();
        if occupied(&name) {
            let suffix = hash(actor.as_bytes());
            for len in 3..=32 {
                let tail = format!("-{}", &suffix[..len]);
                let take = 40 - tail.graphemes(true).count();
                name = format!(
                    "{}{}",
                    base.graphemes(true).take(take).collect::<String>(),
                    tail
                );
                if !occupied(&name) {
                    break;
                }
            }
            if occupied(&name) {
                return Err(err("name_conflict", "No unique name available"));
            }
        }
        let old = self.names.get(actor);
        let mut aliases = old.map(|n| n.aliases.clone()).unwrap_or_default();
        if let Some(old) = old {
            if old.name != name && !aliases.contains(&old.name) {
                aliases.push(old.name.clone());
            }
        }
        Ok(Name {
            name,
            aliases,
            revision: old
                .map(|n| n.revision.checked_add(1))
                .unwrap_or(Some(1))
                .ok_or_else(|| err("revision_overflow", "Name revision exhausted"))?,
            revision_id: uuid(),
            session_uid: uid.into(),
            released: false,
            successor: old.and_then(|n| n.successor.clone()),
            final_note: old.and_then(|n| n.final_note.clone()),
            checkpoint_successor_version: 0,
        })
    }
    /// A retained system-authored operation for `key`, so scheduler-side
    /// publishes (which bypass `request()`) stay idempotent across restarts.
    fn prior_system_event(&self, key: &str) -> Option<Value> {
        let (id, _, _) = self.requests.get(&format!("system\n{key}"))?;
        self.published(id)
            .map(|x| x.event.value().clone())
    }
    /// Scheduler-only: give `actor` (the session bound as a continuous task's
    /// parent) the task's `<task>-orchestrator` name. Prior holders listed in
    /// `release` — the task's dead or superseded orchestrators — are marked
    /// `released` first so the name allocates without a collision suffix.
    /// Idempotent per `key` (the binding's subscription id + revision), and a
    /// no-op when the actor already carries the name.
    pub fn assign_task_name(
        &mut self,
        actor: &str,
        uid: &str,
        name: &str,
        release: &[String],
        key: &str,
    ) -> Result<Option<Value>> {
        if self
            .names
            .get(actor)
            .is_some_and(|n| name_key(&n.name) == name_key(name) && !n.released)
        {
            return Ok(None);
        }
        if let Some(e) = self.prior_system_event(key) {
            return Ok(Some(self.send_response(&e)));
        }
        self.shared_mutation_allowed()?;
        let target = name_key(name);
        for prior in release.iter().filter(|p| *p != actor) {
            let Some(old) = self.names.get(prior).cloned() else {
                continue;
            };
            let holds = name_key(&old.name) == target
                || old.aliases.iter().any(|a| name_key(a) == target);
            if old.released || !holds {
                continue;
            }
            if self
                .prior_system_event(&format!("{key}:release:{}", hash(prior.as_bytes())))
                .is_some()
            {
                continue;
            }
            let mut released = old.clone();
            released.released = true;
            released.revision = released
                .revision
                .checked_add(1)
                .ok_or_else(|| err("revision_overflow", "Name revision exhausted"))?;
            released.revision_id = uuid();
            let mut v = serde_json::to_value(&released)?;
            v["participant_id"] = json!(prior);
            self.publish(
                "identity.update",
                None,
                &format!("{} released the name {}", old.name, old.name),
                json!({"identity":v,"record_kind":"release"}),
                "system",
                "System",
                "system",
                &format!("{key}:release:{}", hash(prior.as_bytes())),
                "",
            )?;
        }
        let n = self.allocate(actor, name, uid)?;
        let mut v = serde_json::to_value(&n)?;
        v["participant_id"] = json!(actor);
        let e = self.publish(
            "identity.update",
            None,
            &format!("Session named {}", n.name),
            json!({"identity":v,"record_kind":"scheduler_assignment"}),
            "system",
            "System",
            "system",
            key,
            "",
        )?;
        let _ = self.project();
        Ok(Some(self.send_response(&e)))
    }
    /// Post a system-authored notice into a channel (no membership, no name,
    /// no mention audience). Used by the scheduler to surface held runs where
    /// the task's participants are looking. Idempotent per `key`.
    pub fn post_system_notice(&mut self, channel_id: &str, body: &str, key: &str) -> Result<Value> {
        if !self.channels.values().any(|id| id == channel_id) {
            return Err(err("not_found", "Channel not found"));
        }
        if let Some(e) = self.prior_system_event(key) {
            return Ok(self.send_response(&e));
        }
        let data = json!({"reply_to":null,"thread_root":null,"mentions":[],"tags":["system"],"links":[],"norms_seen":{},"metadata_seen":{},"mention_here":false,"mention_recipients":[]});
        let e = self.publish(
            "message.create",
            Some(channel_id),
            body,
            data,
            "system",
            "System",
            "system",
            key,
            "",
        )?;
        Ok(self.send_response(&e))
    }
    /// Upgrade chosen chat names through retained identity events. The old
    /// spelling remains an alias; replay/reopen cannot rename the same record
    /// twice, and provisional session labels are outside this store.
    fn normalize_existing_names(&mut self) -> Result<()> {
        let pending: Vec<_> = self.names.iter()
            .filter(|(_, n)| dashed_name(&n.name) != n.name)
            .map(|(actor, n)| (actor.clone(), n.clone()))
            .collect();
        for (actor, old) in pending {
            let name = self.allocate(&actor, &old.name, &old.session_uid)?;
            let mut identity = serde_json::to_value(&name)?;
            identity["participant_id"] = json!(actor);
            self.publish(
                "identity.update", None,
                &format!("System normalized session name to {}", name.name),
                json!({"identity":identity}),
                "system", "System", "system",
                &format!("normalize-name-v1:{actor}:{}", old.revision_id), "",
            )?;
        }
        Ok(())
    }
    fn visible(&self, actor: &str, conv: &str) -> bool {
        self.channel_paths.contains_key(conv)
            || self
                .conversations
                .get(conv)
                .is_some_and(|m| m.iter().any(|p| p == actor))
    }
    /// Record a DM's (immutable) membership and its per-member index.
    fn insert_dm(&mut self, id: String, members: Vec<String>) {
        for member in &members {
            self.member_dms.entry(member.clone()).or_default().insert(id.clone());
        }
        self.conversations.insert(id, members);
    }
    /// The read-model conversations `actor` can see, in ID order: the same
    /// sequence as filtering all of them by [`Self::visible`], without
    /// visiting every other actor's DMs (1,043 DMs against 37 channels and a
    /// median of 2 DMs per member on cm-sessions, 2026-11-05).
    fn visible_conversations(&self, actor: &str) -> Vec<(&str, &read_model::ConversationIndex)> {
        let dms = self.member_dms.get(actor).into_iter().flatten()
            .filter(|cid| !self.channel_paths.contains_key(*cid));
        let mut out: Vec<_> = self.channel_paths.keys().chain(dms)
            .filter_map(|cid| self.read_model.conversations.get_key_value(cid))
            .map(|(cid, index)| (cid.as_str(), index))
            .collect();
        out.sort_unstable_by(|a, b| a.0.cmp(b.0));
        out
    }
    fn resolve(
        &self,
        actor: &str,
        p: &Value,
        people: &[Person],
        create_dm: bool,
    ) -> Result<(String, Option<Value>)> {
        let selectors = ["channel", "dm", "conversation"]
            .iter()
            .filter(|k| p.get(**k).is_some_and(|v| !v.is_null()))
            .count();
        if selectors != 1 {
            return Err(err(
                "invalid_target",
                "Choose exactly one channel, dm, or conversation",
            ));
        }
        if let Some(path) = p["channel"].as_str() {
            return self
                .channels
                .get(path)
                .map(|id| (id.clone(), None))
                .ok_or_else(|| {
                    err(
                        "not_found",
                        "Channel not found; create it with chat_channels",
                    )
                });
        }
        if let Some(id) = p["conversation"].as_str() {
            return if self.visible(actor, id) {
                Ok((id.into(), None))
            } else {
                Err(err("not_found", "Conversation not found"))
            };
        }
        let peers: Vec<String> = match &p["dm"] {
            Value::String(peer) => vec![peer.clone()],
            Value::Array(peers) => peers
                .iter()
                .map(|v| {
                    v.as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            err(
                                "invalid_target",
                                "DM recipients must be participant IDs or names",
                            )
                        })
                })
                .collect::<Result<_>>()?,
            _ => {
                return Err(err(
                    "invalid_target",
                    "dm must be a participant or a list of recipients",
                ))
            }
        };
        if peers.is_empty() || peers.len() > 31 {
            return Err(err(
                "invalid_target",
                "Choose 1–31 DM recipients; the sender is included automatically",
            ));
        }
        let mut members = vec![actor.to_owned()];
        for peer in peers {
            let by_id = peer == "owner"
                || self.names.contains_key(&peer)
                || people.iter().any(|x| x.id == peer);
            let typed = peer.clone();
            let peer = match self.resolve_member_participant_ref(actor, &peer, people) {
                mentions::ParticipantRef::Found(id) => {
                    if !by_id {
                        if self.names.get(&id).is_none_or(|n|n.successor.is_none()) {
                            self.refuse_closed_name_with_live_successor(&typed, &id, people)?;
                        }
                    }
                    id
                }
                _ => {
                    return Err(err(
                        "not_found",
                        "Peer not found; use chat_people to resolve a participant ID",
                    ))
                }
            };
            if people.iter().any(|p| p.id == peer && (p.kind == "shell" || p.engine.as_deref() == Some("bash"))) {
                return Err(err("invalid_target", "agent_only: bash is a shell and cannot receive agent chat"));
            }
            if members.contains(&peer) {
                return Err(err(
                    "invalid_target",
                    "Choose distinct recipients and omit yourself",
                ));
            }
            members.push(peer);
        }
        members.sort();
        if let Some((id, _)) = self.conversations.iter().find(|(_, m)| **m == members) {
            return Ok((id.clone(), None));
        }
        if !create_dm {
            return Ok((String::new(), None));
        }
        let id = uuid();
        Ok((
            id.clone(),
            Some(json!({"id":id,"kind":"dm","members":members})),
        ))
    }
    /// A DM addressed by NAME that lands on a closed session while a live
    /// session carries the same name plus a suffix (a replaced lead:
    /// "PP-Lead" closed, "PP-Lead-6ef" live) is refused and names the live
    /// one. Owner 2026-11-08: lookups should not land on closed sessions by
    /// default. Addressing the closed participant by its ID still works.
    /// A participant's current chat name and aliases, else its directory name.
    fn chat_names<'a>(&'a self, x: &'a Person) -> Box<dyn Iterator<Item = &'a str> + 'a> {
        match self.names.get(&x.id) {
            Some(n) => Box::new(std::iter::once(n.name.as_str()).chain(n.aliases.iter().map(String::as_str))),
            None => Box::new(std::iter::once(x.name.as_str())),
        }
    }
    fn refuse_closed_name_with_live_successor(
        &self,
        typed: &str,
        id: &str,
        people: &[Person],
    ) -> Result<()> {
        if people.iter().any(|x| x.id == id && x.present) {
            return Ok(());
        }
        let key = name_key(typed);
        let prefix = format!("{key}-");
        let mut live: Vec<&str> = people
            .iter()
            .filter(|x| {
                x.present
                    && x.id != id
                    && x.kind == "agent"
                    && x.engine.as_deref() != Some("bash")
                    && self.chat_names(x).any(|n| name_key(n).starts_with(&prefix))
            })
            .map(|x| self.names.get(&x.id).map_or(x.name.as_str(), |n| n.name.as_str()))
            .collect();
        if live.is_empty() {
            return Ok(());
        }
        live.sort_unstable();
        live.dedup();
        Err(err(
            "not_found",
            format!(
                "'{typed}' is a closed session. Live: {}. DM the live one, or pass the closed participant ID ({id}) to reach it anyway",
                live.join(", ")
            ),
        ))
    }
    fn request(
        &self,
        actor: &str,
        p: &Value,
        operation: &str,
    ) -> Result<(String, String, Option<Value>)> {
        if !p.is_object() {
            return Err(err("invalid_params", "Expected an object"));
        }
        let key = required(p, "request_id")?;
        if self
            .personal
            .get(actor)
            .is_some_and(|s| s.operations.contains_key(&key))
        {
            return Err(err(
                "idempotency_conflict",
                "This request_id belongs to a personal-state operation",
            ));
        }
        if key.len() > 160 || key.chars().any(char::is_control) {
            return Err(err("invalid_params", "Invalid request_id"));
        }
        if p["origin_daemon_id"]
            .as_str()
            .is_some_and(|o| o != self.operation_origin())
        {
            return Err(err(
                "retry_origin_unavailable",
                "Retry this operation through its original daemon",
            ));
        }
        let mut intent = p.clone();
        for key in ["ack_receipt", "norms_seen", "origin_daemon_id"] {
            intent.as_object_mut().unwrap().remove(key);
        }
        let digest = hash(&serde_json::to_vec(
            &json!({"operation":operation,"params":intent}),
        )?);
        if let Some((id, old, _)) = self.requests.get(&format!("{actor}\n{key}")) {
            if old != &digest {
                return Err(err(
                    "idempotency_conflict",
                    "This request_id already has different content",
                ));
            }
            return Ok((
                key,
                digest,
                self.published(id)
                    .map(|x| x.event.value().clone()),
            ));
        }
        Ok((key, digest, None))
    }
    pub fn send(
        &mut self,
        actor: &str,
        uid: &str,
        kind: &str,
        p: &Value,
        people: &[Person],
    ) -> Result<Value> {
        self.send_with_attribution(actor, uid, kind, p, people, None)
    }

    pub(crate) fn send_with_attribution(
        &mut self, actor: &str, uid: &str, kind: &str, p: &Value,
        people: &[Person], attribution: Option<&Value>,
    ) -> Result<Value> {
        let (key, digest, prior) = self.request(actor, p, "message.create")?;
        if let Some(e) = prior {
            let mut result = self.send_response(&e);
            self.annotate_retry_mentions(actor, p, people, &e, &mut result);
            return Ok(result);
        }
        if !self.is_coordinator()
            && self
                .host_info(&self.daemon_id)
                .is_some_and(|h| h["active"] == false)
        {
            return Err(err(
                "host_revoked",
                "This host's messaging enrollment was revoked; retain the draft",
            ));
        }
        let body = required(p, "body")?.replace("\r\n", "\n");
        if body.trim().is_empty() {
            return Err(err("invalid_message", "Message must contain text"));
        }
        if body.chars().count() > 3000 {
            return Err(err("message_too_long",format!("{} characters exceeds 3000; send a short summary and reference a file. Quick replies are welcome.",body.chars().count())));
        }
        for (field, max, len) in [("mentions", 32, 256), ("tags", 16, 32), ("links", 8, 0)] {
            if let Some(v) = p.get(field) {
                let a = v
                    .as_array()
                    .ok_or_else(|| err("invalid_params", format!("{field} must be an array")))?;
                if a.len() > max {
                    return Err(err("invalid_params", format!("Too many {field}")));
                }
                if len > 0
                    && a.iter().any(|v| {
                        v.as_str()
                            .is_none_or(|x| x.is_empty() || x.chars().count() > len)
                    })
                {
                    return Err(err("invalid_params", format!("Invalid {field}")));
                }
            }
        }
        let (routed, mut redirects) = self.successor_dm(actor, p, people)?;
        let (conv, create) = self.resolve(actor, &routed, people, true)?;
        if create.is_some() || actor != "owner" && !self.names.contains_key(actor) {
            self.shared_mutation_allowed()?;
        }
        if p.get("mention_here").is_some_and(|v| !v.is_boolean()) {
            return Err(err("invalid_params", "mention_here must be a boolean"));
        }
        self.enroll_participant(actor)?;
        if self.channels.values().any(|id| id == &conv) && !self.joined(actor, &conv) {
            return Err(err("join_required", "Join this channel before posting: chat_channels(action=\"join\", conversation=<channel_id>, request_id=<new_id>). Public history remains browsable."));
        }
        if let Some((path, id)) = self.channels.iter().find(|(_, id)| *id == &conv) {
            if self.channel_info(path, id)["archived"] == true {
                return Err(err(
                    "conversation_archived",
                    "This channel is archived; retain the draft until an admin reopens it",
                ));
            }
        }
        let reply = p["reply_to"].as_str();
        let root = if let Some(id) = reply {
            let parent = self.published(id)
                .filter(|e| {
                    e.event["type"] == "message.create" && e.event["conversation_id"] == conv
                })
                .ok_or_else(|| err("not_found", "Reply parent not found in this conversation"))?;
            Some(
                parent.event["data"]["thread_root"]
                    .as_str()
                    .unwrap_or(id)
                    .to_string(),
            )
        } else {
            None
        };
        let members = create
            .as_ref()
            .and_then(|c| c["members"].as_array())
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .or_else(|| self.conversations.get(&conv).cloned());
        let mentions::MentionPlan {
            mentions,
            resolved: mentions_resolved,
            warnings: mention_warnings,
            mut reply_mentions,
        } = self.plan_mentions(actor, &conv, members.as_ref(), p, &body, people)?;
        let mention_here = p["mention_here"] == true;
        if mention_here && members.is_some() {
            return Err(err(
                "invalid_mention",
                "@here is available in channels; DMs already notify their members",
            ));
        }
        let mut recipients = self.successor_mentions(&conv, members.as_ref(), &mentions, people, &mut redirects)?;
        let mentions = recipients.clone();
        if mention_here {
            recipients.extend(self.memberships.get(&conv).into_iter().flatten().cloned());
            // @here reaches its members explicitly; only the rest were
            // notified solely by the reply.
            reply_mentions.retain(|id| !self.joined(id, &conv));
        }
        let links = p["links"].as_array().cloned().unwrap_or_default();
        for l in &links {
            if strv(l, "label").chars().count() > 120
                || strv(l, "uri").is_empty()
                || strv(l, "uri").chars().count() > 2048
            {
                return Err(err(
                    "invalid_link",
                    "Links need a URI (max 2048) and a short label (max 120)",
                ));
            }
        }
        let chosen = if actor == "owner" {
            None
        } else if self.names.contains_key(actor) {
            None
        } else {
            Some(self.allocate(actor, &required(p, "name")?, uid)?)
        };
        let name = chosen
            .as_ref()
            .map(|n| n.name.as_str())
            .or_else(|| self.names.get(actor).map(|n| n.name.as_str()))
            .unwrap_or("Owner")
            .to_owned();
        if p.get("norms_seen").is_some_and(|v| !v.is_object()) {
            return Err(err("invalid_params", "norms_seen must be an object"));
        }
        let identity_revision = chosen
            .as_ref()
            .or_else(|| self.names.get(actor))
            .map(|n| n.revision_id.as_str())
            .unwrap_or(&self.owner_identity_revision);
        let enrollment_revision = self
            .replication
            .hosts
            .get(self.operation_origin())
            .and_then(|h| h["enrollment_revision"].as_str())
            .unwrap_or(&self.enrollment_revision);
        let conversation_revision = self
            .channels
            .iter()
            .find(|(_, id)| *id == &conv)
            .map(|(path, id)| self.channel_info(path, id)["revision"].clone())
            .unwrap_or(json!(conv));
        let mut data = json!({"reply_to":reply,"thread_root":root,"mentions":mentions,"tags":p.get("tags").cloned().unwrap_or(json!([])),"links":links,"norms_seen":p.get("norms_seen").cloned().unwrap_or(json!({})),"metadata_seen":{"identity":identity_revision,"conversation":conversation_revision,"enrollment":enrollment_revision}});
        if let Some(claim) = attribution { data["actor_attribution"] = claim.clone(); }
        data["metadata_seen"]["membership"] = json!(self.membership_revisions.get(&conv));
        data["mention_here"] = json!(mention_here);
        data["mention_recipients"] = json!(recipients);
        if !reply_mentions.is_empty() { data["reply_mentions"] = json!(reply_mentions); }
        if !redirects.is_empty() { data["redirects"] = json!(redirects); }
        if let Some(c) = create {
            data["conversation_create"] = c;
        }
        if let Some(n) = chosen {
            let mut claim = serde_json::to_value(n)?;
            claim["participant_id"] = json!(actor);
            data["identity_claim"] = claim.clone();
            let att = self.event(
                "identity.update",
                None,
                &format!("{name} joined messaging"),
                json!({"record_kind":"attestation","identity":claim}),
                "system",
                "System",
                "system",
                &uuid(),
                "",
            )?;
            data["identity_attestation"] = json!(serde_json::to_string(&att)?);
        }
        let mut e = self.event(
            "message.create",
            Some(&conv),
            &body,
            data,
            actor,
            &name,
            kind,
            &key,
            &digest,
        )?;
        // Provenance must not make an otherwise valid message exceed the
        // existing event limit. Drop only the optional evidence before commit.
        if attribution.is_some() && serde_json::to_vec_pretty(&e).map_or(true, |b| b.len() > 65536) {
            if let Some(data) = e["data"].as_object_mut() { data.remove("actor_attribution"); }
        }
        let e = self.commit(e)?;
        // A retained legacy attestation can itself change other projections.
        // Keep the full repair for that exceptional path.
        let pending_attestations = !self.attestations.pending.is_empty();
        let repair = self.repair_attestations().and_then(|_| {
            if pending_attestations { self.project() } else { self.project_send(&e) }
        });
        let mut result = self.send_response(&e);
        if let Err(e) = repair {
            result["projection_status"] = json!(e.to_string());
        }
        mentions::annotate(&mut result, mentions_resolved, mention_warnings);
        Ok(result)
    }
    fn send_response(&self, e: &Value) -> Value {
        let claim = &e["data"]["identity_claim"];
        let candidates = match (claim["participant_id"].as_str(), claim["revision_id"].as_str()) {
            (Some(actor), Some(revision)) => self.attestations.identities
                .get(&(actor.to_owned(), revision.to_owned()))
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            _ => self.attestations.identity_updates.as_slice(),
        };
        let published = claim.is_null()
            || candidates.iter().any(|i| self.events[*i].event.with_value(|event| event["data"]["identity"] == *claim));
        let mut result = json!({"event":e,"event_id":e["id"],"created_at":e["created_at"],"name":e["actor"]["name"],"operation":{"space_id":self.space_id,"actor_id":e["actor"]["id"],"origin_daemon_id":e["request"]["origin_daemon_id"],"request_id":e["request"]["key"]},"position":self.position_token(self.position),"replication":self.event_replication(strv(e,"id"))["status"],"sync":self.sync_status(),"notification":self.notification_status(e),"name_publication":if published {"published"} else {"pending"},"norms":self.norms});
        if let Some(redirects) = e["data"]["redirects"].as_array().filter(|r|!r.is_empty()) {
            result["redirected"] = redirects[0].clone();
            result["redirects"] = json!(redirects);
        }
        result
    }
    pub fn rename(&mut self, actor: &str, uid: &str, p: &Value) -> Result<Value> {
        let initiator = p["_authenticated_actor"].as_str().unwrap_or(actor);
        let (key, digest, prior) = self.request(initiator, p, "identity.update")?;
        if let Some(e) = prior {
            return Ok(self.send_response(&e));
        }
        // A session with no name yet can claim its first one here, without
        // a message (#28: its creator names it at spawn); it passes no
        // expected_name_revision. Renaming still needs the current revision.
        let first = match self.names.get(actor) {
            None if p["expected_name_revision"].is_null() => true,
            None => {
                return Err(err(
                    "not_enrolled",
                    "This session has not chosen a messaging name yet",
                ))
            }
            Some(old) if p["expected_name_revision"].as_u64() != Some(old.revision) => {
                return Err(err(
                    "name_revision_conflict",
                    format!("Current name revision is {}", old.revision),
                ));
            }
            Some(_) => false,
        };
        let n = self.allocate(actor, &required(p, "name")?, uid)?;
        let mut v = serde_json::to_value(&n)?;
        v["participant_id"] = json!(actor);
        let e = self.publish(
            "identity.update",
            None,
            &if first { format!("Session named {}", n.name) } else { format!("Session renamed to {}", n.name) },
            json!({"identity":v}),
            initiator,
            if initiator == "owner" {
                "Owner"
            } else {
                &n.name
            },
            if initiator == "owner" {
                "owner"
            } else {
                "agent"
            },
            &key,
            &digest,
        )?;
        let _ = self.project();
        Ok(self.send_response(&e))
    }
    pub fn people(&self, live: &[Person]) -> Value {
        let mut people = live.to_vec();
        for (id, n) in &self.names {
            if let Some(p) = people.iter_mut().find(|p| p.id == *id) {
                p.name = n.name.clone();
            } else {
                people.push(Person {
                    id: id.clone(),
                    name: n.name.clone(),
                    session_uid: n.session_uid.clone(),
                    task: None,
                    present: false,
                    kind: "agent".into(),
                    engine: None,
                });
            }
        }
        json!(people
            .into_iter()
            .map(|p| {
                let mut v = serde_json::to_value(&p).unwrap();
                if let Some(n) = self.names.get(&p.id) {
                    v["name_revision"] = json!(n.revision);
                    v["aliases"] = json!(n.aliases);
                    if n.released {
                        v["released"] = json!(true);
                    }
                }
                self.decorate_successor(&p.id, &mut v, live);
                v
            })
            .collect::<Vec<_>>())
    }
    pub fn channel_info(&self, path: &str, id: &str) -> Value {
        self.with_membership(id, self.channel_at(path, id, self.position))
    }
    fn with_membership(&self, id: &str, mut channel: Value) -> Value {
        channel["member_count"] = json!(self.memberships.get(id).map_or(0, BTreeSet::len));
        channel["membership_revision"] = json!(self.membership_revisions.get(id));
        channel
    }
    pub fn channels(&self) -> Value {
        json!(self
            .channels
            .values()
            .zip(self.channels_at(self.position))
            .map(|(id, channel)| self.with_membership(id, channel))
            .collect::<Vec<_>>())
    }
    /// Channel id at an exact path, if the channel exists.
    pub fn channel_id_at_path(&self, path: &str) -> Option<&str> {
        self.channels.get(path).map(String::as_str)
    }
    /// Path of a channel id, if the channel exists.
    pub fn channel_path_of(&self, id: &str) -> Option<&str> {
        self.channel_paths.get(id)?.first().map(String::as_str)
    }
    /// Current joined membership without building the per-channel view.
    pub fn is_member(&self, channel_id: &str, actor: &str) -> bool {
        self.memberships
            .get(channel_id)
            .is_some_and(|m| m.contains(actor))
    }
    pub fn member_count(&self, channel_id: &str) -> usize {
        self.memberships.get(channel_id).map_or(0, BTreeSet::len)
    }
    pub fn channels_for(&mut self, actor: &str) -> Result<Vec<Value>> {
        self.load_read(actor)?;
        let mut channels = self.channels().as_array().cloned().unwrap_or_default();
        for channel in &mut channels {
            let (unread, mentions) = self.unread_counts(actor,strv(channel,"id"));
            self.channel_permissions(actor, channel);
            channel["unread"] = json!(unread);
            channel["mentions"] = json!(mentions);
        }
        Ok(channels)
    }
    pub(super) fn position_token(&self, pos: u64) -> Value {
        json!({"space_id":self.space_id,"replica_id":self.daemon_id,"generation":self.generation,"position":pos})
    }
    fn check_position(&self, v: &Value) -> Result<u64> {
        if v["space_id"] != self.space_id
            || v["replica_id"] != self.daemon_id
            || v["generation"] != self.generation
        {
            return Err(err(
                "resync_required",
                "Position belongs to another replica or generation",
            ));
        }
        v["position"]
            .as_u64()
            .filter(|p| *p <= self.position)
            .ok_or_else(|| err("invalid_cursor", "Invalid position"))
    }
    pub fn acknowledge(&mut self, actor: &str, receipt: &Value) -> Result<()> {
        self.load_read(actor)?;
        if receipt.is_null() {
            return Ok(());
        }
        if receipt["actor"] != actor || receipt["space_id"] != self.space_id {
            return Err(err("invalid_receipt", "Receipt belongs to another reader"));
        }
        let ids: Vec<String> = serde_json::from_value(receipt["ids"].clone())?;
        if ids.len() > 200 {
            return Err(err("invalid_receipt", "Receipt too large"));
        }
        for id in &ids {
            if !self.published(id).is_some_and(|e| Self::readable_indexed(&e.event) && self.visible(actor,&e.event.conversation)) {
                return Err(err("not_found", "Receipt message not found"));
            }
        }
        self.merge_read_ids(actor,ids.into_iter().collect())
    }

    pub fn read(&mut self, actor: &str, p: &Value, people: &[Person]) -> Result<Value> {
        if !p.is_object() {
            return Err(err("invalid_params", "Expected an object"));
        }
        if p.get("mark_read_before").is_some_and(|v| !v.is_null()) {
            if ["sender", "query"].iter().any(|k| p.get(*k).is_some_and(|v| !v.is_null())) {
                return Err(err("invalid_params", "Search filters cannot be combined with mark_read_before"));
            }
            return self.mark_read_before(actor, p, people);
        }
        let mut normalized;
        let p = if p["inbox"] != true
            && p["dms"] != true
            && ["channel", "dm", "conversation"]
                .iter()
                .all(|k| p.get(*k).is_none_or(Value::is_null))
        {
            normalized = p.clone();
            if let Some(thread) = p["thread"].as_str() {
                let event = self.published(thread)
                    .ok_or_else(|| err("not_found", "Thread is not available in the local cache; request hub freshness to fetch it"))?;
                normalized["conversation"] = event.event["conversation_id"].clone();
            } else {
                normalized["channel"] = json!("general");
            }
            &normalized
        } else {
            p
        };
        self.acknowledge(actor, &p["ack_receipt"])?;
        if p["freshness"]
            .as_str()
            .is_some_and(|s| !["cached", "hub"].contains(&s))
        {
            return Err(err("invalid_params", "freshness must be cached or hub"));
        }
        let public = p["channel"] == "*";
        let broad = p["dms"] == true || p["inbox"] == true;
        if p["dms"] == true && p["inbox"] == true {
            return Err(err("invalid_target", "Choose inbox or incoming DMs"));
        }
        if broad
            && ["channel", "dm", "conversation"]
                .iter()
                .any(|k| p.get(*k).is_some_and(|v| !v.is_null()))
        {
            return Err(err(
                "invalid_target",
                "Do not combine inbox with a conversation",
            ));
        }
        let conv = if broad || public {
            None
        } else {
            Some(self.resolve(actor, p, people, false)?.0)
        };
        let search = self.search_filter(p, people)?;
        let mut filter = p.clone();
        for k in ["cursor", "ack_receipt", "limit", "mark_read"] {
            filter.as_object_mut().unwrap().remove(k);
        }
        let digest = hash(&serde_json::to_vec(&filter)?);
        let cursor = p.get("cursor").filter(|v| !v.is_null());
        let high = if let Some(c) = cursor {
            if c["filter"] != digest {
                return Err(err("invalid_cursor", "Cursor filters changed"));
            }
            self.check_position(&c["snapshot"])?
        } else {
            self.position
        };
        let after = if let Some(a) = p.get("after").filter(|v| !v.is_null()) {
            self.check_position(a)?
        } else {
            0
        };
        let last_id = cursor.and_then(|c| c["last_id"].as_str());
        let basis = p["time_basis"].as_str().unwrap_or("created");
        if !["created", "received"].contains(&basis) {
            return Err(err(
                "invalid_params",
                "time_basis must be created or received",
            ));
        }
        let (start, end) = if let Some(c) = cursor {
            (
                c["start"].as_str().map(str::to_string),
                c["end"].as_str().map(str::to_string),
            )
        } else {
            time_bounds(&p["time"])?
        };
        let start_dt = start.as_deref().map(parse_time).transpose()?;
        let end_dt = end.as_deref().map(parse_time).transpose()?;
        let tags: Vec<String> = if p.get("tags").is_some() {
            serde_json::from_value(p["tags"].clone())?
        } else {
            vec![]
        };
        let pin_states = self.pin_states(high);
        let limit = p["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
        let newest = p["newest_first"] == true && p.get("after").is_none();
        let anchor = last_id.map(|id|self.published(id).map(|e|ReadCursor::of_indexed(&e.event))
            .ok_or_else(||err("invalid_cursor","Missing page anchor"))).transpose()?;
        let search_scope = if search.active() { self.search_scope(actor, conv.as_deref(), public, p["dms"] == true, cursor)? }
            else { search::SearchScope::default() };
        let matches = |e: &&Published| {
                let v = &e.event;
                let cid = &*v.conversation;
                if &*v.kind == "conversation.pin" || &*v.kind == "channel.membership"
                    || (p["pinned_only"] == true && !pin_states.contains_key(&*v.id))
                    || v.conversation_is_null
                    || e.position > high
                    || e.position <= after
                    || !self.visible(actor, cid)
                {
                    return false;
                }
                if let Some(conv) = &conv {
                    if cid != conv {
                        return false;
                    }
                }
                if public && !self.channels.values().any(|id| id == cid) {
                    return false;
                }
                if p["mentions_only"] == true && !v.recipients.iter().any(|id| &**id == actor) { return false; }
                if broad {
                    let incoming = v.actor.as_deref() != Some(actor);
                    let eligible = if p["mentions_only"] == true {
                        v.recipients.iter().any(|id| &**id == actor)
                    } else if p["inbox"] == true {
                        self.preference_for_event(actor, e).0 || self.monitor_inbox(actor,e)
                    } else {
                        self.conversations.contains_key(cid)
                    };
                    if (!incoming && !(p["inbox"] == true && self.monitor_inbox(actor,e))) || !eligible {
                        return false;
                    }
                }
                if p["unread_only"] == true
                    && self.is_read_indexed(actor,v)
                {
                    return false;
                }
                if let Some(thread) = p["thread"].as_str() {
                    if !(v.id_is_string && &*v.id == thread) && v.thread_root.as_deref() != Some(thread) {
                        return false;
                    }
                }
                if !tags.is_empty() && !v.with_value(|payload| tags.iter().all(|t| {
                    payload["data"]["tags"].as_array().is_some_and(|a| a.iter().any(|v| v == t))
                })) {
                    return false;
                }
                let time = if basis == "received" {
                    e.received_at.as_str()
                } else {
                    &*v.created_at
                };
                let Ok(t) = parse_time(time) else {
                    return false;
                };
                start_dt.is_none_or(|s| t >= s) && end_dt.is_none_or(|end| t < end)
        };
        let default_inbox = p["inbox"] == true && self.personal.get(actor).is_none_or(|s|s.preferences.rules.is_empty() && s.monitors.is_empty());
        let mut search_scanned = None;
        let mut search_truncated = false;
        let mut items: Vec<_> = if search.active() {
            let arrival_after = p.get("after").map(|_| last_id.and_then(|id| self.published(id))
                .map_or(after, |e| after.max(e.position)));
            let page = self.search_page(&search_scope.ids, &search, anchor.as_ref(), newest, arrival_after, high, limit, matches);
            search_scanned = page.scanned;
            search_truncated = page.truncated;
            page.items
        } else if p.get("after").is_some() {
            self.events_between(last_id.and_then(|id|self.published(id)).map_or(after,|e|after.max(e.position)),high).iter().filter(|e|Self::readable_indexed(&e.event))
                .filter(matches).take(limit+1).collect()
        } else {
            self.read_model.conversations.keys()
                .filter(|cid|conv.as_ref().is_none_or(|wanted|*cid==wanted) && self.visible(actor,cid))
                .flat_map(|cid|self.message_candidates(actor,cid,anchor.as_ref(),newest,p["unread_only"]==true,
                    p["mentions_only"]==true || (default_inbox && !self.conversations.contains_key(cid)))
                    .filter(matches).take(limit+1)).collect()
        };
        if p.get("after").is_some() {
            items.sort_by_key(|e| e.position);
        } else {
            items.sort_by_key(|e| {
                (
                    e.event.logical_time,
                    &*e.event.id,
                )
            });
        }
        if newest {
            items.reverse();
        }
        items.truncate(limit+1);
        let mut out = vec![];
        let mut chars = 0;
        let mut bytes = 0;
        let mut index = 0;
        while index < items.len() && out.len() < limit {
            let e = items[index];
            let mut v = e.event.with_value(Clone::clone);
            let n = strv(&v, "body").chars().count();
            v["pinned"] = json!(pin_states.contains_key(strv(&v, "id")));
            v["pin"] = pin_states.get(strv(&v, "id")).cloned().unwrap_or(Value::Null);
            v["reactions"] = self.reaction_summary(actor,&e.event.id);
            v["received_at"] = json!(e.received_at);
            v["read"] = json!(self.is_read_indexed(actor,&e.event));
            v["conversation_kind"] = json!(if self.conversations.contains_key(&*e.event.conversation) { "dm" } else { "channel" });
            if e.event.actor.as_deref() == Some(actor) {
                let notification = self.notification_status(&v);
                v["notification"] = notification;
            }
            let size = serde_json::to_vec(&v)?.len();
            if chars + n > 16000 || bytes + size > 450000 {
                break;
            }
            chars += n;
            bytes += size;
            out.push(v);
            index += 1;
        }
        let next = if index < items.len() || search_truncated {
            let mut next = json!({"filter":digest,"snapshot":self.position_token(high),"last_id":out.last().map(|v|&v["id"]),"start":start,"end":end});
            if let Some(sender) = &search.sender { next["search_sender"] = json!(sender); }
            if search.active() {
                next["search_scope"] = json!(search_scope.ids);
                next["search_partial_scope"] = json!(search_scope.partial);
            }
            if search_truncated && index == items.len() { next["last_id"] = json!(search_scanned); }
            next
        } else {
            Value::Null
        };
        let ids = out.iter().map(|v| v["id"].clone()).collect::<Vec<_>>();
        let mut context = vec![];
        for v in &out {
            if let Some(parent) = v["data"]["reply_to"].as_str() {
                if !ids.iter().any(|id| id == parent)
                    && !context.iter().any(|x: &Value| x["id"] == parent)
                {
                    if let Some(e) = self.published(parent) {
                        if e.position <= high
                            && self.visible(actor, &e.event.conversation)
                        {
                            let (value, size, count) = e.event.with_value(|v| -> Result<_> {
                                Ok((v.clone(), serde_json::to_vec(v)?.len(), strv(v, "body").chars().count()))
                            })?;
                            if chars + count <= 16000 && bytes + size <= 450000 {
                                bytes += size;
                                chars += count;
                                context.push(value);
                            }
                        }
                    }
                }
            }
        }
        let target = conv
            .as_deref()
            .and_then(|id| self.channels.iter().find(|(_, cid)| cid.as_str() == id))
            .map(|(path, id)| {
                let mut c = self.channel_at(path, id, high);
                self.channel_permissions(actor, &mut c);
                c
            });
        let pins_revision = conv.as_deref().map(|id| self.pins_revision(id, high));
        let pins: Option<BTreeMap<_, _>> = conv.as_deref().map(|cid| pin_states.iter()
            .filter(|(id,_)|self.published(id).is_some_and(|e|e.event.has_conversation && &*e.event.conversation==cid))
            .map(|(id,pin)|(id.clone(),pin.clone())).collect());
        // Filters/previews never mark unrelated history. A newest page marks
        // through its newest supplied message; reaching the chronological end
        // does the same, without consuming messages arriving after this snapshot.
        if self.degraded.is_none() && !self.messaging_frozen() && p["mark_read"] != false && !broad && !public && p["mentions_only"] != true
            && !search.active() && p["thread"].is_null() && p["time"].is_null() && p["tags"].is_null()
            && p["pinned_only"] != true && p["after"].is_null()
            && ((newest && cursor.is_none()) || (!newest && next.is_null())) {
            if let Some(v) = out.iter().max_by_key(|v| ReadCursor::of(v)) {
                self.advance_cursors(actor,BTreeMap::from([(strv(v,"conversation_id").to_owned(),ReadCursor::of(v))]))?;
            }
        }
        let read_cursor = conv.as_deref().map(|cid|self.read_cursor(actor,cid));
        let mut result = json!({"read_cursor":read_cursor,"target":target,"pins_revision":pins_revision,"pins":pins,"items":out,"context":context,"next_cursor":next,"position":self.position_token(high),"receipt":{"actor":actor,"space_id":self.space_id,"ids":ids},"time":{"start":start,"end":end,"basis":basis},"coverage":if self.degraded.is_some(){"partial"}else{"complete"},"connection":"local","norms":self.norms,"degraded":self.degraded});
        if search.active() {
            result["search_truncated"] = json!(search_truncated);
            result["partial_scope"] = json!(search_scope.partial);
            if search_scope.indexing { result["indexing"] = json!(true); result["retry_after"] = json!(1); }
        }
        Ok(result)
    }
    pub fn dms(&mut self, actor: &str, unread: bool) -> Result<Value> {
        self.dms_page(actor, &json!({"unread_only":unread}))
    }
    pub fn dms_page(&mut self, actor: &str, p: &Value) -> Result<Value> {
        self.load_read(actor)?;
        let mut out = vec![];
        for (id, m) in &self.conversations {
            if !m.iter().any(|x| x == actor) {
                continue;
            }
            let peers: Vec<_> = m.iter().filter(|x| x.as_str() != actor).collect();
            let peer = (peers.len() == 1).then(|| peers[0]);
            if p["peer"].as_str().is_some_and(|s| !peers.iter().any(|id| id.as_str() == s)) {
                continue;
            }
            let last_event = self.messages_in(id).next_back();
            let (count, mentions) = self.unread_counts(actor,id);
            if p["unread_only"] == true && count == 0 {
                continue;
            }
            let last=last_event.map(|e|e.event.with_value(|v|json!({"id":v["id"],"actor":v["actor"],"created_at":v["created_at"],"preview":strv(v,"body").chars().take(180).collect::<String>()})));
            // Display names for every member, departed agents included (the
            // people directory lists only present ones), so clients can
            // label a DM without it. Additive: ids without a name are omitted.
            let member_names: serde_json::Map<String, Value> = m
                .iter()
                .filter_map(|id| {
                    let name = if id == "owner" { Some("Owner".to_owned()) } else { self.names.get(id).map(|n| n.name.clone()) };
                    name.map(|n| (id.clone(), json!(n)))
                })
                .collect();
            out.push(json!({"id":id,"peer":peer,"peers":peers,"members":m,"member_names":member_names,"group":m.len()>2,"unread":count,"mentions":mentions,"last":last}));
        }
        self.directory_page(actor, p, out)
    }
    pub fn directory_page(&self, actor: &str, p: &Value, mut items: Vec<Value>) -> Result<Value> {
        items.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        let mut filter = p.clone();
        filter
            .as_object_mut()
            .ok_or_else(|| err("invalid_params", "Expected object"))?
            .remove("cursor");
        filter.as_object_mut().unwrap().remove("limit");
        let digest = hash(format!("{actor}:{filter}").as_bytes());
        let cursor = p.get("cursor").filter(|v| !v.is_null());
        if let Some(c) = cursor {
            self.check_position(&c["snapshot"])?;
            if c["filter"] != digest {
                return Err(err(
                    "invalid_cursor",
                    "Directory cursor belongs to another query",
                ));
            }
        }
        let last = cursor.and_then(|v| v["last"].as_str()).unwrap_or("");
        items.retain(|v| v["id"].as_str().unwrap_or("") > last);
        let limit = p["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
        let mut bytes = 0;
        let mut chars = 0;
        let mut count = 0;
        for item in items.iter().take(limit) {
            let size = serde_json::to_vec(item)?.len();
            let text_size = item.to_string().chars().count();
            if count > 0 && (bytes + size > 450000 || chars + text_size > 14000) {
                break;
            }
            bytes += size;
            chars += text_size;
            count += 1;
        }
        let more = items.len() > count;
        items.truncate(count);
        let next = if more {
            json!({"filter":digest,"snapshot":self.position_token(self.position),"last":items.last().unwrap()["id"]})
        } else {
            Value::Null
        };
        Ok(
            json!({"items":items,"next_cursor":next,"coverage":"complete","daemon_id":self.daemon_id,"space_id":self.space_id,"degraded":self.degraded}),
        )
    }
    fn notification_status(&self, event: &Value) -> Value {
        let mut statuses = vec![];
        for (uid, intent) in self.wake_intents_for_event(strv(event, "id")) {
            statuses.push(super::delivery::status(&self.root, &uid, &intent.event_id));
        }
        json!(statuses)
    }
    /// The body of a message, for readers outside messaging (the items board
    /// resolves `#N` in a thread's root). Read-only.
    pub fn message_body(&self, id: &str) -> Option<String> {
        self.published(id)
            .filter(|p| &*p.event.kind == "message.create")
            .and_then(|p| p.event["body"].as_str().map(str::to_owned))
    }
    /// A message's sender participant id and body by message id, through the
    /// event index (gate waivers check that the grantor sent the linked
    /// message and what it names). Messages are immutable in this store:
    /// there are no edit or retraction events, so the create event is the
    /// latest version. Read-only.
    pub fn message_sender_and_body(&self, id: &str) -> Option<(String, String)> {
        self.published(id)
            .filter(|p| p.event["type"] == "message.create")
            .map(|p| {
                (
                    p.event["actor"]["id"].as_str().unwrap_or_default().to_owned(),
                    p.event["body"].as_str().unwrap_or_default().to_owned(),
                )
            })
    }
    pub fn notifications(&self) -> Vec<(String, String, String)> {
        self.wake_intents()
            .into_iter()
            .flat_map(|(uid, items)| {
                items
                    .into_iter()
                    .map(move |i| (uid.clone(), i.event_id, String::new()))
            })
            .collect()
    }
}
fn parse_time(s: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .map(|x| x.with_timezone(&Utc))
        .map_err(|_| {
            err(
                "invalid_time",
                "Use RFC3339 timestamps with an explicit timezone",
            )
        })
}
fn time_bounds(v: &Value) -> Result<(Option<String>, Option<String>)> {
    if v.is_null() {
        return Ok((None, None));
    }
    if let Some(s) = v["since"].as_str() {
        if v.get("start").is_some() || v.get("end").is_some() {
            return Err(err(
                "invalid_time",
                "Do not combine relative and absolute ranges",
            ));
        }
        if !s.is_ascii() {
            return Err(err(
                "invalid_time",
                "Duration must use ASCII digits and units",
            ));
        }
        let (n, u) = s.split_at(s.len().saturating_sub(1));
        let n: i64 = n
            .parse()
            .map_err(|_| err("invalid_time", "Use a positive duration such as 10m"))?;
        let factor = match u {
            "s" => 1,
            "m" => 60,
            "h" => 3600,
            "d" => 86400,
            _ => return Err(err("invalid_time", "Use s, m, h or d")),
        };
        let seconds = n
            .checked_mul(factor)
            .filter(|n| *n > 0 && *n <= 315360000)
            .ok_or_else(|| err("invalid_time", "Duration out of range"))?;
        let end = Utc::now();
        return Ok((
            Some((end - chrono::Duration::seconds(seconds)).to_rfc3339()),
            Some(end.to_rfc3339()),
        ));
    }
    let start = v["start"].as_str().map(str::to_owned);
    let end = v["end"].as_str().map(str::to_owned);
    if start.is_none() && end.is_none() {
        return Err(err("invalid_time", "Specify a start or end"));
    }
    let a = start.as_deref().map(parse_time).transpose()?;
    let b = end.as_deref().map(parse_time).transpose()?;
    if a.zip(b).is_some_and(|(a, b)| a >= b) {
        return Err(err("invalid_time", "end must be after start"));
    }
    Ok((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn person(s: &Store, uid: &str) -> Person {
        Person {
            id: s.participant_id(uid),
            name: uid.into(),
            session_uid: uid.into(),
            task: None,
            present: true,
            kind: "agent".into(),
            engine: None,
        }
    }
    fn send(s: &mut Store, p: &Person, body: &str, key: &str, name: &str) -> Value {
        s.send(
            &p.id,
            &p.session_uid,
            "agent",
            &json!({"channel":"general","body":body,"request_id":key,"name":name}),
            &[p.clone()],
        )
        .unwrap()
    }
    #[test]
    fn s4_attribution_is_not_part_of_chat_request_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        let p = person(&s, "a");
        let params = json!({"channel":"general", "body":"Ready", "request_id":"same", "name":"Scout"});
        let a = json!({"member_id":"mem_a", "acting_as":"main", "provenance":"central-open-main", "org_version":1});
        let b = json!({"member_id":"mem_b", "acting_as":"main", "provenance":"central-open-main", "org_version":2});
        let first = s.send_with_attribution(&p.id, "a", "agent", &params, &[p.clone()], Some(&a)).unwrap();
        let retry = s.send_with_attribution(&p.id, "a", "agent", &params, &[p.clone()], Some(&b)).unwrap();
        assert_eq!(first["event_id"], retry["event_id"]);
        assert_eq!(retry["event"]["data"]["actor_attribution"], a);
    }
    #[test]
    fn names_collide_on_unicode_case_and_retries_survive_rebuild() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        let a = person(&s, "a");
        let b = person(&s, "b");
        let first = send(&mut s, &a, "Ready", "one", "Straße Scout");
        assert_eq!(first["name"], "Straße-Scout");
        let second = send(&mut s, &b, "Me too", "two", "STRASSE SCOUT");
        assert_ne!(
            normalize(first["name"].as_str().unwrap()),
            normalize(second["name"].as_str().unwrap())
        );
        assert_eq!(
            send(&mut s, &a, "Ready", "one", "Straße Scout")["event_id"],
            first["event_id"]
        );
        assert_eq!(s.send(&a.id,"a","agent",&json!({"channel":"general","body":"Changed","request_id":"one","name":"Straße Scout"}),&[a.clone()]).unwrap_err().code,"idempotency_conflict");
        let space = s.space_id.clone();
        drop(s);
        let mut s = Store::open(tmp.path()).unwrap();
        assert_eq!(s.space_id, space);
        assert_eq!(
            send(&mut s, &a, "Ready", "one", "Straße Scout")["event_id"],
            first["event_id"]
        );
    }
    #[test]
    fn dashed_names_protect_unicode_aliases_reserved_names_and_length() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        let a = person(&s, "a");
        let b = person(&s, "b");
        assert_eq!(
            send(&mut s, &a, "Hi", "one", "  Build\u{a0}  Scout  ")["name"],
            "Build-Scout"
        );
        let second = send(&mut s, &b, "Hi", "two", "ＢＵＩＬＤ-ＳＣＯＵＴ");
        assert!(second["name"].as_str().unwrap().contains('-'));
        assert_ne!(
            name_key(second["name"].as_str().unwrap()),
            name_key("Build-Scout")
        );
        assert_eq!(
            s.resolve("owner", &json!({"dm":"build scout"}), &[], true)
                .unwrap()
                .1
                .unwrap()["members"],
            json!([a.id, "owner"])
        );
        s.rename(
            &a.id,
            "a",
            &json!({"name":"Gardener","request_id":"rename","expected_name_revision":1}),
        )
        .unwrap();
        assert_ne!(
            s.allocate(&b.id, "Build Scout", "b").unwrap().name,
            "Build-Scout"
        );
        for invalid in ["OＷNER", "system", "x", "\tScout", "Scout\nName"] {
            assert!(s.allocate(&b.id, invalid, "b").is_err(), "{invalid:?}");
        }
        let c = person(&s, "c");
        let long = "🐱".repeat(40);
        send(&mut s, &c, "Hi", "long", &long);
        let collision = s.allocate(&b.id, &long, "b").unwrap().name;
        assert_eq!(collision.graphemes(true).count(), 40);
        assert!(!collision.chars().any(char::is_whitespace));
    }
    #[test]
    fn legacy_name_migration_preserves_alias_routing_and_is_restart_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        let a = person(&s, "a");
        let b = person(&s, "b");
        let c = person(&s, "c");
        // Retained records from the old policy could distinguish spaces/dashes.
        for (p, old) in [(&a, "Build Scout"), (&b, "Build-Scout"), (&c, "Alpha Beta")] {
            let mut n = s.allocate(&p.id, "Temporary", &p.session_uid).unwrap();
            n.name = old.into();
            let mut identity = serde_json::to_value(n).unwrap();
            identity["participant_id"] = json!(p.id);
            s.publish(
                "identity.update",
                None,
                "Legacy name",
                json!({"identity":identity}),
                "system",
                "System",
                "system",
                &format!("legacy-{}", p.session_uid),
                "",
            )
            .unwrap();
        }
        let dm = s
            .send(
                "owner",
                "",
                "owner",
                &json!({"dm":a.id,"body":"Hello","request_id":"hello"}),
                &[],
            )
            .unwrap();
        drop(s);
        let mut s = Store::open(tmp.path()).unwrap();
        assert!(s.names[&a.id].name.starts_with("Build-Scout-"));
        assert_eq!(s.names[&a.id].aliases, vec!["Build Scout"]);
        assert_eq!(s.names[&a.id].revision, 2);
        assert_eq!(s.names[&b.id].name, "Build-Scout");
        assert_eq!(s.names[&b.id].revision, 1);
        assert_eq!(s.names[&c.id].name, "Alpha-Beta");
        assert!(!s.names.contains_key("owner"));
        assert_eq!(s.resolve("owner", &json!({"dm":"Build Scout"}), &[], false).unwrap().0, dm["event"]["conversation_id"].as_str().unwrap());
        assert_eq!(s.resolve("owner", &json!({"dm":"Build-Scout"}), &[], true).unwrap().1.unwrap()["members"], json!([b.id, "owner"]));
        let count = s.events.len();
        let revision = s.names[&a.id].revision_id.clone();
        drop(s);
        s = Store::open(tmp.path()).unwrap();
        assert_eq!(s.events.len(), count);
        assert_eq!(s.names[&a.id].revision_id, revision);
        assert!(s.degraded.is_none());
    }
    #[test]
    fn rejected_first_message_never_claims_name_or_creates_dm() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        let a = person(&s, "a");
        let b = person(&s, "b");
        let count = s.events.len();
        let e = s
            .send(
                &a.id,
                "a",
                "agent",
                &json!({"dm":b.id,"body":"x".repeat(3001),"name":"Scout","request_id":"bad"}),
                &[a.clone(), b],
            )
            .unwrap_err();
        assert_eq!(e.code, "message_too_long");
        assert_eq!(s.events.len(), count);
        assert!(s.names.is_empty() && s.conversations.is_empty());
    }
    #[test]
    fn private_first_claim_rebuilds_public_identity_without_dm() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        let a = person(&s, "a");
        let b = person(&s, "b");
        let result = s
            .send(
                &a.id,
                "a",
                "agent",
                &json!({"dm":b.id,"body":"Private","name":"Scout","request_id":"private"}),
                &[a.clone(), b.clone()],
            )
            .unwrap();
        let cid = result["event"]["conversation_id"].as_str().unwrap();
        assert_eq!(
            s.read("owner", &json!({"conversation":cid}), &[])
                .unwrap_err()
                .code,
            "not_found"
        );
        assert_eq!(s.dms("owner", false).unwrap()["items"], json!([]));
        assert_eq!(
            s.read(
                &b.id,
                &json!({"dms":true,"unread_only":true}),
                &[a, b.clone()]
            )
            .unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let attest = s
            .events
            .iter()
            .find(|e| e.event["data"]["record_kind"] == "attestation")
            .unwrap()
            .event
            .clone();
        assert!(!attest.to_string().contains(cid));
        assert!(!attest.to_string().contains("Private"));
        s.names.clear();
        s.reduce(&attest).unwrap();
        assert_eq!(s.names.values().next().unwrap().name, "Scout");
    }
    #[test]
    fn snapshot_time_pages_and_explicit_reads_do_not_consume_unrelated_posts() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        let a = person(&s, "a");
        send(&mut s, &a, "One", "1", "Scout");
        send(&mut s, &a, "Two", "2", "Scout");
        let q = json!({"channel":"general","time":{"since":"10m"},"limit":1});
        let page = s.read("owner", &q, &[a.clone()]).unwrap();
        send(&mut s, &a, "Three", "3", "Scout");
        let mut q2 = q.clone();
        q2["cursor"] = page["next_cursor"].clone();
        let page2 = s.read("owner", &q2, &[a]).unwrap();
        assert_eq!(page2["items"][0]["body"], "Two");
        assert!(page2["next_cursor"].is_null());
        assert_eq!(page["time"], page2["time"]);
        assert_eq!(
            s.read(
                "owner",
                &json!({"channel":"general","unread_only":true,"mark_read":false}),
                &[]
            )
            .unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        s.acknowledge("owner", &page["receipt"]).unwrap();
        assert_eq!(
            s.read(
                "owner",
                &json!({"channel":"general","unread_only":true,"mark_read":false}),
                &[]
            )
            .unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
    #[test]
    fn corruption_retains_readable_prefix_and_disables_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        let a = person(&s, "a");
        let e = send(&mut s, &a, "One", "1", "Scout");
        let path = s.event_path(&e["event"]).unwrap();
        drop(s);
        fs::write(path, b"corrupt").unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        assert!(s.degraded.is_some());
        assert_eq!(
            s.send(
                "owner",
                "",
                "owner",
                &json!({"channel":"general","body":"No","request_id":"no"}),
                &[]
            )
            .unwrap_err()
            .code,
            "store_read_only"
        );
    }
    #[test]
    fn independent_writer_and_foreign_retry_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        assert!(matches!(Store::open(tmp.path()),Err(e) if e.code=="writer_busy"));
        assert_eq!(s.send("owner","","owner",&json!({"channel":"general","body":"No","request_id":"no","origin_daemon_id":uuid()}),&[]).unwrap_err().code,"retry_origin_unavailable");
    }
    #[test]
    fn journal_failure_has_an_honest_uncertain_outcome() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        let next = s.journal_dir().join(format!("{:020}.json", s.position + 1));
        fs::create_dir(next).unwrap();
        let e = s
            .send(
                "owner",
                "",
                "owner",
                &json!({"channel":"general","body":"No","request_id":"no"}),
                &[],
            )
            .unwrap_err();
        assert_eq!(e.code, "outcome_unknown");
        assert!(s.degraded.is_some());
    }
    #[test]
    fn nested_channels_and_time_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Store::open(tmp.path()).unwrap();
        s.create_channel(
            "owner",
            &json!({"action":"create","path":"news/parser","request_id":"create"}),
        )
        .unwrap();
        assert!(s.channels.contains_key("news") && s.channels.contains_key("news/parser"));
        for v in [
            json!({"since":"é"}),
            json!({"since":"0m"}),
            json!({"start":"2026-01-01T00:00:00"}),
            json!({"since":"10m","end":"2026-01-01T00:00:00Z"}),
        ] {
            assert!(time_bounds(&v).is_err());
        }
        assert!(channel_path("../escape").is_err());
    }
    #[test]
    fn unread_paging_after_ack_never_skips_remaining_messages() {
        let t = tempfile::tempdir().unwrap();
        let mut s = Store::open(t.path()).unwrap();
        let a = person(&s, "a");
        for n in 0..4 {
            send(
                &mut s,
                &a,
                &format!("Message {n}"),
                &format!("{n}"),
                "Scout",
            );
        }
        let mut q =
            json!({"channel":"general","unread_only":true,"limit":1,"time":{"since":"10m"}});
        let mut seen = vec![];
        loop {
            let page = s.read("owner", &q, &[]).unwrap();
            for v in page["items"].as_array().unwrap() {
                seen.push(v["body"].clone());
            }
            if page["next_cursor"].is_null() {
                break;
            }
            q["cursor"] = page["next_cursor"].clone();
            q["ack_receipt"] = page["receipt"].clone();
        }
        assert_eq!(
            seen,
            json!(["Message 0", "Message 1", "Message 2", "Message 3"])
                .as_array()
                .unwrap()
                .clone()
        );
    }
    /// #28: a session with no name claims its first one without a message
    /// (its creator names it at spawn); renaming still needs the revision.
    #[test]
    fn a_first_name_is_claimed_without_a_message_and_a_rename_still_needs_its_revision() {
        let t = tempfile::tempdir().unwrap();
        let mut s = Store::open(t.path()).unwrap();
        let a = person(&s, "a");
        let err = s.rename(&a.id, "a", &json!({"name": "Lead", "expected_name_revision": 1, "request_id": "r0"}))
            .unwrap_err();
        assert_eq!(err.code, "not_enrolled", "a revision for a name it never had");
        let first = s.rename(&a.id, "a", &json!({"name": "Lead", "request_id": "r1"})).unwrap();
        assert_eq!(first["event"]["body"], "Session named Lead");
        assert_eq!(s.names.get(&a.id).map(|n| (n.name.as_str(), n.revision)), Some(("Lead", 1)));
        assert_eq!(s.rename(&a.id, "a", &json!({"name": "Other", "request_id": "r2"})).unwrap_err().code,
                   "name_revision_conflict", "a named session renames at its revision");
        s.rename(&a.id, "a", &json!({"name": "Lead-2", "expected_name_revision": 1, "request_id": "r3"})).unwrap();
        assert_eq!(s.names.get(&a.id).unwrap().aliases, ["Lead"]);
    }

    #[test]
    fn historical_aliases_suffix_collisions_owner_rename_and_missing_bootstrap_recover() {
        let t = tempfile::tempdir().unwrap();
        let mut s = Store::open(t.path()).unwrap();
        let a = person(&s, "a");
        let b = person(&s, "b");
        let c = person(&s, "c");
        send(&mut s, &a, "Hi", "a", "Scout");
        let suffix = hash(b.id.as_bytes());
        send(&mut s, &c, "Hi", "c", &format!("Scout-{}", &suffix[..3]));
        let named = send(&mut s, &b, "Hi", "b", "Scout");
        assert!(named["name"].as_str().unwrap().ends_with(&suffix[..4]));
        let renamed=s.rename(&a.id,"a",&json!({"_authenticated_actor":"owner","uid":"a","name":"Gardener","expected_name_revision":1,"request_id":"rename"})).unwrap();
        assert_eq!(renamed["event"]["actor"]["id"], "owner");
        let d = person(&s, "d");
        assert_ne!(send(&mut s, &d, "Hi", "d", "Scout")["name"], "Scout");
        let revision = s.names[&a.id].revision;
        drop(s);
        let s = Store::open(t.path()).unwrap();
        assert_eq!(s.names[&a.id].revision, revision);
        assert_eq!(s.names[&a.id].name, "Gardener");
        let t = tempfile::tempdir().unwrap();
        let s = Store::open(t.path()).unwrap();
        let norm = s
            .events
            .iter()
            .find(|e| e.event["type"] == "norms.update")
            .unwrap();
        fs::remove_file(s.journal_dir().join(format!("{:020}.json", norm.position))).unwrap();
        drop(s);
        let s = Store::open(t.path()).unwrap();
        assert!(s.norms["text"].as_str().unwrap().contains("Quick replies"));
        assert!(s.degraded.is_none());
    }
    #[test]
    fn staged_events_are_invisible_and_unknown_conversation_activity_remains_readable() {
        let t = tempfile::tempdir().unwrap();
        let mut s = Store::open(t.path()).unwrap();
        let channel = s.channels["general"].clone();
        let staged = s
            .event(
                "message.create",
                Some(&channel),
                "Not published",
                json!({}),
                "owner",
                "Owner",
                "owner",
                "staged",
                "",
            )
            .unwrap();
        write_file(
            &s.event_path(&staged).unwrap(),
            &serde_json::to_vec_pretty(&staged).unwrap(),
            false,
        )
        .unwrap();
        s.publish(
            "future.activity",
            Some(&channel),
            "Future readable activity",
            json!({}),
            "owner",
            "Owner",
            "owner",
            "future",
            "",
        )
        .unwrap();
        drop(s);
        let mut s = Store::open(t.path()).unwrap();
        let items = s.read("owner", &json!({"channel":"general"}), &[]).unwrap()["items"].clone();
        assert_eq!(items.as_array().unwrap().len(), 1);
        assert_eq!(items[0]["type"], "future.activity");
    }
    #[test]
    fn request_keys_cannot_cross_mutation_types_with_identical_parameters() {
        let t = tempfile::tempdir().unwrap();
        let mut s = Store::open(t.path()).unwrap();
        let params = json!({"channel":"general","body":"Hello","request_id":"same","path":"new","action":"create"});
        s.create_channel("owner", &params).unwrap();
        assert_eq!(
            s.send("owner", "", "owner", &params, &[]).unwrap_err().code,
            "idempotency_conflict"
        );
    }
}
