//! Durable journal fold support.
//!
//! A startup checkpoint is a disposable optimization; it cannot be the only
//! copy of a journal record. Fold segments preserve the original bytes so a
//! damaged or incompatible checkpoint can be recovered without guessing.
//!
//! No segment is authoritative until a separately fsynced manifest references
//! it, and no journal records may be removed until that manifest is durable.

use super::*;
use std::io::{BufReader, BufWriter, Read};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MAGIC: &[u8; 8] = b"CMJFLD01";
const MAX_RECORD_BYTES: u64 = 16 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;

/// A segment is immutable after publication. Its digest is stored separately
/// in the manifest, so an incomplete or substituted segment cannot be used
/// for deletion or rehydration.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Segment {
    pub file: String,
    pub first: u64,
    pub last: u64,
    pub count: u64,
    pub sha256: String,
}

/// The manifest is authoritative only after a durable guard names it. Each
/// replacement is immutable: a crash before the guard switch leaves the old
/// manifest authoritative, and no newly covered files may yet be deleted.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Manifest {
    pub version: u32,
    pub replica_id: String,
    pub generation: String,
    pub covered_through: u64,
    pub deletion_started: bool,
    /// Durable deletion progress; the floor at this position is retained.
    #[serde(default)]
    pub deleted_through: u64,
    pub segments: Vec<Segment>,
    #[serde(default)]
    pub receipts: Option<ReceiptRef>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ReceiptRef {
    file: String,
    sha256: String,
    through: u64,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Receipts {
    version: u32,
    replica_id: String,
    generation: String,
    through: u64,
    pub accepted: BTreeMap<String, (String, Value)>,
    pub rejected: BTreeMap<String, (String, Value)>,
}

#[derive(Serialize, Deserialize)]
struct Guard {
    version: u32,
    manifest: String,
    sha256: String,
}

fn manifest_name(name: &str) -> bool {
    name.strip_prefix("manifest-").and_then(|s| s.strip_suffix(".json"))
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
}

fn receipt_name(name: &str) -> bool {
    name.strip_prefix("receipts-").and_then(|s| s.strip_suffix(".json"))
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
}

fn guard_manifest_name(dir: &Path) -> io::Result<Option<String>> {
    let bytes = match read_regular(&dir.join("guard.json"), 8192) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let guard: Guard = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if guard.version != 1 || !manifest_name(&guard.manifest) {
        return Err(invalid("invalid fold guard"));
    }
    Ok(Some(guard.manifest))
}

/// A receipt checkpoint can be large. Keep the current and immediately prior
/// committed versions; older files and orphaned temporary files are not part
/// of the durable guard. Segment files remain cumulative and are kept.
fn cleanup_old_metadata(
    dir: &Path, manifest: &Manifest, previous_receipt: Option<&str>, previous_manifest: Option<&str>,
) -> io::Result<()> {
    let current_manifest = guard_manifest_name(dir)?;
    let current_receipt = manifest.receipts.as_ref().map(|r| r.file.as_str());
    let segments: HashSet<&str> = manifest.segments.iter().map(|s| s.file.as_str()).collect();
    let mut removed = false;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let old_receipt = receipt_name(name) && Some(name) != current_receipt && Some(name) != previous_receipt;
        let old_manifest = manifest_name(name) && current_manifest.as_deref() != Some(name) && Some(name) != previous_manifest;
        let orphan_segment = segment_name(name) && !segments.contains(name);
        let temp = name.strip_prefix(".tmp-").is_some_and(|id| Uuid::parse_str(id).is_ok());
        if old_receipt || old_manifest || orphan_segment || temp {
            fs::remove_file(entry.path())?;
            removed = true;
        }
    }
    if removed { File::open(dir)?.sync_all()?; }
    Ok(())
}

fn validate_manifest(manifest: &Manifest, replica: &str, generation: &str) -> io::Result<()> {
    if manifest.version != 1 || manifest.replica_id != replica || manifest.generation != generation
        || manifest.deleted_through > manifest.covered_through {
        return Err(invalid("fold identity or version mismatch"));
    }
    let mut previous = 0;
    for segment in &manifest.segments {
        if !segment_name(&segment.file) || segment.count == 0 || segment.first <= previous
            || segment.last < segment.first || segment.last > manifest.covered_through
        {
            return Err(invalid("invalid fold segment sequence"));
        }
        previous = segment.last;
    }
    if manifest.receipts.as_ref().is_some_and(|r| !receipt_name(&r.file) || r.through != manifest.covered_through) {
        return Err(invalid("invalid receipt checkpoint reference"));
    }
    Ok(())
}

fn digest_file(file: &mut File) -> io::Result<String> {
    use std::io::{Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))?;
    let mut digest = Sha256::new();
    let mut block = [0; 64 * 1024];
    loop {
        let n = file.read(&mut block)?;
        if n == 0 { break; }
        digest.update(&block[..n]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

/// Fast-path integrity check when a settled snapshot already covers the
/// segment. The digest was committed only after full record validation.
pub(super) fn verify_segment(dir: &Path, segment: &Segment) -> io::Result<()> {
    if !segment_name(&segment.file) || segment.count == 0 || segment.first == 0 || segment.last < segment.first {
        return Err(invalid("invalid fold segment descriptor"));
    }
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(dir.join(&segment.file))?;
    if !file.metadata()?.is_file() || digest_file(&mut file)? != segment.sha256 {
        return Err(invalid("fold segment digest mismatch"));
    }
    Ok(())
}

pub(super) fn verify_receipts(dir: &Path, manifest: &Manifest) -> io::Result<()> {
    let Some(reference) = &manifest.receipts else { return Ok(()) };
    if !receipt_name(&reference.file) || reference.through != manifest.covered_through {
        return Err(invalid("invalid receipt checkpoint reference"));
    }
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(dir.join(&reference.file))?;
    if !file.metadata()?.is_file() || digest_file(&mut file)? != reference.sha256 {
        return Err(invalid("receipt checkpoint digest mismatch"));
    }
    Ok(())
}

fn write_receipts_with_fault(
    dir: &Path, receipts: &Receipts, fault: &mut impl FnMut(&str) -> io::Result<()>,
) -> io::Result<ReceiptRef> {
    let temp = dir.join(format!(".tmp-{}", uuid()));
    let name = format!("receipts-{}.json", uuid());
    let result = (|| {
        let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&temp)?;
        let mut output = BufWriter::new(file);
        serde_json::to_writer(&mut output, receipts).map_err(io::Error::other)?;
        output.flush()?;
        fault("receipts_flush")?;
        output.get_ref().sync_all()?;
        fault("receipts_file_sync")?;
        let mut file = output.into_inner().map_err(io::Error::other)?;
        let sha256 = digest_file(&mut file)?;
        fs::rename(&temp, dir.join(&name))?;
        fault("receipts_rename")?;
        File::open(dir)?.sync_all()?;
        fault("receipts_dir_sync")?;
        Ok(ReceiptRef { file: name, sha256, through: receipts.through })
    })();
    if result.is_err() { let _ = fs::remove_file(&temp); }
    result
}

pub(super) fn load_receipts(dir: &Path, manifest: &Manifest) -> io::Result<Option<Receipts>> {
    use std::io::{Seek, SeekFrom};
    let Some(reference) = &manifest.receipts else { return Ok(None) };
    if !receipt_name(&reference.file) || reference.through != manifest.covered_through {
        return Err(invalid("invalid receipt checkpoint reference"));
    }
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(dir.join(&reference.file))?;
    if !file.metadata()?.is_file() || digest_file(&mut file)? != reference.sha256 {
        return Err(invalid("receipt checkpoint digest mismatch"));
    }
    file.seek(SeekFrom::Start(0))?;
    let receipts: Receipts = serde_json::from_reader(BufReader::new(file)).map_err(io::Error::other)?;
    if receipts.version != 1 || receipts.replica_id != manifest.replica_id
        || receipts.generation != manifest.generation || receipts.through != manifest.covered_through {
        return Err(invalid("receipt checkpoint identity mismatch"));
    }
    Ok(Some(receipts))
}

impl Receipts {
    fn observe(&mut self, record: &Value) -> io::Result<()> {
        let kind = strv(record, "kind");
        let decision = if kind == "publish" {
            match record["data"].get("hub_receipt").filter(|v| !v.is_null()) {
                Some(receipt) => Some((true, receipt)),
                None => None,
            }
        } else if kind == "replication.status" {
            match strv(&record["data"], "status") {
                "replicated" => Some((true, &record["data"]["receipt"])),
                "replication_rejected" => Some((false, &record["data"])),
                _ => return Err(invalid("invalid replication decision in fold")),
            }
        } else { None };
        let Some((accepted, decision)) = decision else { return Ok(()) };
        let id = strv(record, "event_id");
        let digest = strv(record, "event_sha256");
        if id.is_empty() || digest.len() != 64 { return Err(invalid("invalid receipt event in fold")); }
        let item = (digest.to_owned(), decision.clone());
        let (target, opposite) = if accepted { (&mut self.accepted, &self.rejected) }
            else { (&mut self.rejected, &self.accepted) };
        if opposite.contains_key(id) || (accepted && target.get(id).is_some_and(|old| old != &item)) {
            return Err(invalid("conflicting replication decisions in fold"));
        }
        target.insert(id.to_owned(), item);
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct LedgerSeal { events: [u8; 32], decisions: [u8; 32] }

struct ReceiptAuthority {
    root: PathBuf,
    space: String,
    coordinator: String,
    lineage: BTreeSet<String>,
}

fn verify_archived_receipt(authority: &ReceiptAuthority, id: &str, digest: &str, receipt: &Value) -> io::Result<()> {
    let coordinator = strv(receipt, "coordinator_id");
    if receipt["space_id"] != authority.space || receipt["event_id"] != id
        || receipt["event_sha256"] != digest
        || (coordinator != authority.coordinator && !authority.lineage.contains(coordinator))
        || Uuid::parse_str(strv(receipt, "generation")).is_err()
        || strv(receipt, "position").parse::<u64>().ok().is_none_or(|p| p == 0) {
        return Err(invalid("invalid archived acceptance receipt"));
    }
    Ok(())
}

fn seal_part(digest: &mut Sha256, value: &[u8]) {
    digest.update((value.len() as u64).to_le_bytes());
    digest.update(value);
}
fn seal_event(digest: &mut Sha256, pos: u64, id: &str, event_digest: &str) {
    digest.update(pos.to_le_bytes());
    seal_part(digest, id.as_bytes());
    seal_part(digest, event_digest.as_bytes());
}
fn seal_decision(digest: &mut Sha256, kind: u8, id: &str, event_digest: &str, value: &Value) -> io::Result<()> {
    digest.update([kind]);
    seal_part(digest, id.as_bytes());
    seal_part(digest, event_digest.as_bytes());
    seal_part(digest, &serde_json::to_vec(value).map_err(io::Error::other)?);
    Ok(())
}

/// Capture a compact proof of all published positions and decisions before
/// enabling deletion. It detects histories that a startup cache can open but
/// whose original journal is already incomplete.
fn seal_store(store: &Store) -> io::Result<LedgerSeal> {
    let mut events = Sha256::new();
    for event in &store.events {
        seal_event(&mut events, event.position, strv(&event.event, "id"), &event.event_sha256);
    }
    let mut decisions = Sha256::new();
    for (id, value) in store.replication.receipts.values_with_ids() {
        let event = store.published(id).ok_or_else(|| invalid("decision has no retained publication"))?;
        seal_decision(&mut decisions, b'A', id, &event.event_sha256, &value)?;
    }
    for (id, value) in &store.replication.rejections {
        let event = store.published(id).ok_or_else(|| invalid("decision has no retained publication"))?;
        seal_decision(&mut decisions, b'R', id, &event.event_sha256, value)?;
    }
    Ok(LedgerSeal { events: events.finalize().into(), decisions: decisions.finalize().into() })
}

fn seal_fold(dir: &Path, manifest: &Manifest, receipts: &Receipts, authority: &ReceiptAuthority) -> io::Result<LedgerSeal> {
    let mut events = Sha256::new();
    let mut publications = HashMap::<String, String>::new();
    let mut rebuilt = Receipts { version: 1, replica_id: manifest.replica_id.clone(),
        generation: manifest.generation.clone(), through: manifest.covered_through, ..Receipts::default() };
    for segment in &manifest.segments {
        read_segment(dir, segment, |pos, bytes| {
            let record: Value = serde_json::from_slice(bytes).map_err(io::Error::other)?;
            if record["protocol"] != 1 || record["replica_id"] != manifest.replica_id
                || record["generation"] != manifest.generation
                || record["position"].as_str() != Some(format!("{pos:020}").as_str()) {
                return Err(invalid("fold record identity mismatch"));
            }
            if record["kind"] == "publish" {
                let id = strv(&record, "event_id");
                let digest = strv(&record, "event_sha256");
                if id.is_empty() || digest.len() != 64 || publications.insert(id.to_owned(), digest.to_owned()).is_some() {
                    return Err(invalid("invalid or duplicate archived publication"));
                }
                let prepared = rebuild::prepare_journal(&authority.root, record.clone()).map_err(io::Error::other)?;
                let (_, event) = prepared.event.ok_or_else(|| invalid("archived publication has no event"))?
                    .map_err(io::Error::other)?;
                if event["id"] != id || event["space_id"] != authority.space {
                    return Err(invalid("archived event identity mismatch"));
                }
                if let Some(receipt) = record["data"].get("hub_receipt").filter(|v| !v.is_null()) {
                    verify_archived_receipt(authority, id, digest, receipt)?;
                }
                seal_event(&mut events, pos, id, digest);
            } else if record["kind"] == "replication.status" {
                let id = strv(&record, "event_id");
                let digest = strv(&record, "event_sha256");
                if publications.get(id).is_none_or(|actual| actual != digest) {
                    return Err(invalid("archived decision precedes its publication or has a different digest"));
                }
                if record["data"]["status"] == "replicated" {
                    verify_archived_receipt(authority, id, digest, &record["data"]["receipt"])?;
                }
            } else if record["kind"] != "coverage" {
                return Err(invalid("unsupported archived journal record"));
            }
            rebuilt.observe(&record)
        })?;
    }
    if rebuilt.accepted != receipts.accepted || rebuilt.rejected != receipts.rejected {
        return Err(invalid("receipt checkpoint does not match archived decisions"));
    }
    let mut decisions = Sha256::new();
    for (kind, map) in [(b'A', &receipts.accepted), (b'R', &receipts.rejected)] {
        for (id, (event_digest, value)) in map {
            seal_decision(&mut decisions, kind, id, event_digest, value)?;
        }
    }
    Ok(LedgerSeal { events: events.finalize().into(), decisions: decisions.finalize().into() })
}

#[cfg(test)]
fn publish_manifest(dir: &Path, manifest: &Manifest) -> io::Result<()> {
    publish_manifest_with_fault(dir, manifest, &mut |_| Ok(()))
}

fn publish_manifest_with_fault(
    dir: &Path, manifest: &Manifest, fault: &mut impl FnMut(&str) -> io::Result<()>,
) -> io::Result<()> {
    validate_manifest(manifest, &manifest.replica_id, &manifest.generation)?;
    mkdir(dir)?;
    let name = format!("manifest-{}.json", uuid());
    let bytes = serde_json::to_vec(manifest).map_err(io::Error::other)?;
    let manifest_temp = dir.join(format!(".tmp-{}", uuid()));
    let manifest_result: io::Result<()> = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&manifest_temp)?;
        file.write_all(&bytes)?;
        fault("manifest_write")?;
        file.sync_all()?;
        fault("manifest_file_sync")?;
        fs::hard_link(&manifest_temp, dir.join(&name))?;
        fault("manifest_link")?;
        fs::remove_file(&manifest_temp)?;
        File::open(dir)?.sync_all()?;
        fault("manifest_dir_sync")?;
        Ok(())
    })();
    let _ = fs::remove_file(&manifest_temp);
    manifest_result?;
    fault("manifest_file_commit")?;
    let guard = Guard { version: 1, manifest: name, sha256: hash(&bytes) };
    let guard_bytes = serde_json::to_vec_pretty(&guard).map_err(io::Error::other)?;
    let temp = dir.join(format!(".tmp-{}", uuid()));
    let result = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
        file.write_all(&guard_bytes)?;
        fault("guard_write")?;
        file.sync_all()?;
        fault("guard_file_sync")?;
        fs::rename(&temp, dir.join("guard.json"))?;
        fault("guard_rename")?;
        File::open(dir)?.sync_all()?;
        fault("guard_dir_sync")?;
        Ok(())
    })();
    let _ = fs::remove_file(temp);
    result
}

pub(super) fn load_manifest(dir: &Path, replica: &str, generation: &str) -> io::Result<Option<Manifest>> {
    let guard = match read_regular(&dir.join("guard.json"), 8192) {
        Ok(bytes) => serde_json::from_slice::<Guard>(&bytes).map_err(io::Error::other)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if guard.version != 1 || !manifest_name(&guard.manifest) {
        return Err(invalid("invalid fold guard"));
    }
    let bytes = read_regular(&dir.join(&guard.manifest), MAX_MANIFEST_BYTES)?;
    if hash(&bytes) != guard.sha256 { return Err(invalid("fold manifest digest mismatch")); }
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    validate_manifest(&manifest, replica, generation)?;
    Ok(Some(manifest))
}

/// Restore original bytes, refusing conflicts. The guard remains in place on
/// success and on every failure, making retries safe after interruption.
pub(super) fn rehydrate(dir: &Path, journal: &Path, manifest: &Manifest) -> io::Result<()> {
    validate_manifest(manifest, &manifest.replica_id, &manifest.generation)?;
    let validate = |pos: u64, bytes: &[u8]| -> io::Result<()> {
        let j: Value = serde_json::from_slice(bytes).map_err(io::Error::other)?;
        if j["protocol"] != 1 || j["replica_id"] != manifest.replica_id
            || j["generation"] != manifest.generation
            || j["position"].as_str() != Some(format!("{pos:020}").as_str())
        {
            return Err(invalid("fold record identity mismatch"));
        }
        Ok(())
    };
    // Validate every segment before creating anything. If a restore is
    // interrupted in the second pass, another attempt fills the missing tail.
    for segment in &manifest.segments {
        read_segment(dir, segment, &validate)?;
    }
    for segment in &manifest.segments {
        read_segment(dir, segment, |pos, bytes| {
            validate(pos, bytes)?;
            let path = journal.join(format!("{pos:020}.json"));
            match read_regular(&path, MAX_RECORD_BYTES) {
                Ok(existing) if existing == bytes => Ok(()),
                Ok(_) => Err(invalid("rehydration conflicts with a journal record")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => write_file(&path, bytes, false),
                Err(e) => Err(e),
            }
        })?;
    }
    File::open(journal)?.sync_all()
}

/// Offline operator recovery. The normal writer lock prevents restoring into
/// a store owned by a running brain. This does not remove the guard: the new
/// reader continues to verify it, and a later operator can retry safely.
pub fn rehydrate_offline(cm_root: &Path) -> Result<()> {
    let lock = OpenOptions::new().read(true).write(true).open(cm_root.join("messaging.lock"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(err("writer_busy", "Stop the messaging writer before rehydrating"));
    }
    let root = cm_root.join("messages/main");
    let meta_path = root.join("space.json");
    let mut meta = load(&meta_path)?;
    let replica = required(&meta, "replica_id")?;
    let generation = required(&meta, "generation")?;
    Uuid::parse_str(&replica).map_err(|_| err("invalid_space", "Invalid replica ID"))?;
    Uuid::parse_str(&generation).map_err(|_| err("invalid_space", "Invalid generation"))?;
    let fold = root.join("_replication/journal-fold");
    let journal = root.join("_journal").join(&generation);
    mkdir(&journal)?;
    let manifest = load_manifest(&fold, &replica, &generation)?
        .ok_or_else(|| err("fold_missing", "No committed journal fold"))?;
    rehydrate(&fold, &journal, &manifest)?;
    // Clearing the requirement is the final atomic step. Before this point
    // interruption keeps the fail-closed guard active and retry is safe.
    if let Some(object) = meta.as_object_mut() {
        if object.remove("journal_fold_required").is_some() {
            atomic_replace(&meta_path, &meta)?;
        }
    } else {
        return Err(err("invalid_space", "Space metadata is not an object"));
    }
    Ok(())
}

/// Exclude concurrent folds and operator transactions that replace the store
/// root or its space metadata. Never wait here while holding the store mutex.
pub(super) fn try_fold_lock(root: &Path) -> Result<File> {
    let replication_dir = root.join("_replication");
    mkdir(&replication_dir)?;
    let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .mode(0o600).open(replication_dir.join("journal-fold.lock"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(err("checkpoint_busy", "Another messaging fold or store transaction is running"));
    }
    Ok(lock)
}

/// Freeze the committed cutoff under the store lock, then copy immutable
/// records without holding it. Only the small manifest/guard commit needs
/// the lock again. Failed scans leave unreferenced segments harmless.
fn fold_once(handle: &Arc<Mutex<Option<Store>>>, delete: bool) -> Result<()> {
    fold_once_with_fault(handle, delete, |_| Ok(()))
}

fn fold_once_with_fault(
    handle: &Arc<Mutex<Option<Store>>>,
    delete: bool,
    mut fault: impl FnMut(&str) -> io::Result<()>,
) -> Result<()> {
    let (root, journal, replica, generation, instance, initial_cutoff, required) = {
        let slot = handle.lock().unwrap_or_else(|p| p.into_inner());
        let Some(s) = slot.as_ref() else { return Ok(()) };
        if s.degraded.is_some() || s.ingest_batch.is_some() { return Ok(()); }
        (s.root.clone(), s.journal_dir(), s.daemon_id.clone(), s.generation.clone(), s.open_instance.clone(), s.position, s.journal_fold_required)
    };
    let dir = root.join("_replication/journal-fold");
    // Serialize publishers independently of the store mutex. The writer lock
    // prevents a second Store for this root, but multiple background callers
    // in the same process could otherwise overwrite each other's guard.
    let _fold_lock = try_fold_lock(&root)?;
    let mut manifest = load_manifest(&dir, &replica, &generation)?.unwrap_or(Manifest {
        version: 1, replica_id: replica.clone(), generation: generation.clone(),
        covered_through: 0, deletion_started: false, deleted_through: 0, segments: Vec::new(), receipts: None,
    });
    let previous_manifest = guard_manifest_name(&dir)?;
    let previous_receipt = manifest.receipts.as_ref().map(|r| r.file.clone());
    if delete && required && manifest.deleted_through == initial_cutoff && manifest.covered_through == initial_cutoff {
        return Ok(());
    }
    let (cutoff, expected_seal, authority, seal_lock) = if delete {
        let slot = handle.lock().unwrap_or_else(|p| p.into_inner());
        let lock_started = std::time::Instant::now();
        let Some(s) = slot.as_ref() else { return Ok(()) };
        if s.open_instance != instance || s.degraded.is_some() || s.ingest_batch.is_some() { return Ok(()); }
        let authority = ReceiptAuthority { root: s.root.clone(), space: s.space_id.clone(),
            coordinator: s.replication.coordinator_id.clone(), lineage: s.replication.coordinator_lineage.clone() };
        (s.position, Some(seal_store(s)?), Some(authority), lock_started.elapsed())
    } else { (initial_cutoff, None, None, std::time::Duration::ZERO) };
    if delete { eprintln!("cm-daemon: messaging fold deletion certification lock {:.3}s", seal_lock.as_secs_f64()); }
    if manifest.covered_through > cutoff { return Err(err("invalid_record", "Fold is ahead of the store")); }
    let mut positions = Vec::new();
    for entry in fs::read_dir(&journal)? {
        if let Some(pos) = replication::journal_file_position(&entry?.path()) {
            if pos > manifest.covered_through && pos <= cutoff { positions.push(pos); }
        }
    }
    positions.sort_unstable();
    if delete && !required { manifest.deleted_through = 0; }
    if positions.is_empty() && (!delete || (required && manifest.deleted_through == cutoff)) { return Ok(()); }
    mkdir(&dir)?;
    let owner = dir.join("OWNER.md");
    if !owner.exists() {
        let label = format!("Owner: cm-daemon messaging store\nCreated: {}\nPurpose: durable journal fold and recovery data.\nkeep: committed guard, manifests, segments and receipt checkpoints\ndelete-after: messaging store is removed\n", now());
        match write_file(&owner, label.as_bytes(), false) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
    }
    let mut receipts = match load_receipts(&dir, &manifest)? {
        Some(receipts) => receipts,
        None => {
            let mut receipts = Receipts { version: 1, replica_id: replica.clone(),
                generation: generation.clone(), through: manifest.covered_through, ..Receipts::default() };
            for segment in &manifest.segments {
                read_segment(&dir, segment, |_, bytes| {
                    let record: Value = serde_json::from_slice(bytes).map_err(io::Error::other)?;
                    receipts.observe(&record)
                })?;
            }
            receipts
        }
    };
    if !positions.is_empty() {
        fault("before_segment")?;
        let segment = write_segment_with_fault(&dir, &journal, &positions, &mut fault)?;
        fault("after_segment")?;
        // Verify the exact persisted segment before the manifest can refer to
        // it; no deletion may begin on an invalid archive.
        read_segment(&dir, &segment, |pos, bytes| {
            let record: Value = serde_json::from_slice(bytes).map_err(io::Error::other)?;
            if record["protocol"] != 1 || record["replica_id"] != replica
                || record["generation"] != generation
                || record["position"].as_str() != Some(format!("{pos:020}").as_str()) {
                return Err(invalid("fold record identity mismatch"));
            }
            receipts.observe(&record)
        })?;
        manifest.segments.push(segment);
    }
    manifest.covered_through = cutoff;
    receipts.through = cutoff;
    if let Some(expected) = expected_seal {
        if seal_fold(&dir, &manifest, &receipts, authority.as_ref().unwrap())? != expected {
            return Err(err("fold_incomplete", "Journal fold does not match the retained store"));
        }
    }
    manifest.receipts = Some(write_receipts_with_fault(&dir, &receipts, &mut fault)?);
    manifest.deletion_started |= delete;
    // Pin the writer lock across publication and deletion. If the Store is
    // removed after this check, a replacement cannot open the same root until
    // all durable steps finish. No filesystem sync holds the store mutex.
    let _writer_pin = {
        let slot = handle.lock().unwrap_or_else(|p| p.into_inner());
        let Some(s) = slot.as_ref() else { return Ok(()) };
        if s.root != root || s.generation != generation || s.open_instance != instance || s.position < cutoff
            || s.degraded.is_some() || s.ingest_batch.is_some() { return Ok(()); }
        s._lock.try_clone()?
    };
    publish_manifest_with_fault(&dir, &manifest, &mut fault)?;
    fault("after_manifest")?;
    if delete {
        let path = root.join("space.json");
        let mut meta = load(&path)?;
        meta["journal_fold_required"] = Value::Bool(true);
        atomic_replace(&path, &meta)?;
        {
            let mut slot = handle.lock().unwrap_or_else(|p| p.into_inner());
            let Some(s) = slot.as_mut() else { return Ok(()) };
            if s.open_instance != instance { return Ok(()); }
            s.journal_fold_required = true;
        }
        fault("after_marker")?;
    }
    if delete {
        // Every deletion is covered by the durable guard. Keep the newest
        // position so position allocation and existing anchor files survive.
        // Validate all referenced segments before removing even one record.
        for segment in &manifest.segments {
            read_segment(&dir, segment, |_, _| Ok(()))?;
        }
        for segment in &manifest.segments {
            if segment.last < manifest.deleted_through { continue; }
            read_segment(&dir, segment, |pos, _| {
                if pos >= manifest.deleted_through && pos < cutoff {
                    match fs::remove_file(journal.join(format!("{pos:020}.json"))) {
                        Ok(()) => (),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                        Err(e) => return Err(e),
                    }
                    fault("after_delete")?;
                }
                Ok(())
            })?;
        }
        File::open(&journal)?.sync_all()?;
        fault("after_dir_sync")?;
        manifest.deleted_through = cutoff;
        let slot = handle.lock().unwrap_or_else(|p| p.into_inner());
        let s = slot.as_ref().ok_or_else(|| err("checkpoint_unavailable", "Store closed during fold"))?;
        if s.open_instance != instance { return Err(err("checkpoint_unavailable", "Store changed during fold")); }
        drop(slot);
        publish_manifest_with_fault(&dir, &manifest, &mut fault)?;
        fault("after_delete_manifest")?;
    }
    if let Err(error) = cleanup_old_metadata(&dir, &manifest, previous_receipt.as_deref(), previous_manifest.as_deref()) {
        eprintln!("cm-daemon: messaging fold metadata cleanup deferred: {error}");
    }
    Ok(())
}

fn checkpoint_due(position: u64, covered: Option<u64>, elapsed: Duration, interval: Duration, tail: u64) -> bool {
    covered.is_none_or(|p| position.saturating_sub(p) >= tail.max(1)) || elapsed >= interval
}

pub(crate) fn start_periodic(state: &Arc<Mutex<crate::state::DaemonState>>) {
    let weak = Arc::downgrade(state);
    let result = std::thread::Builder::new().name("cm-msg-fold".into()).spawn(move || {
      let mut last_fold: Option<std::time::Instant> = None;
      let mut last_checkpoint = std::time::Instant::now();
      let mut checkpoint_position: Option<u64> = None;
      let mut checkpoint_instance = String::new();
      let mut retry_after: Option<std::time::Instant> = None;
      loop {
        std::thread::sleep(Duration::from_secs(300));
        let Some(state) = weak.upgrade() else { break };
        let (handle, health, config) = {
            let state = state.lock().unwrap_or_else(|p| p.into_inner());
            (state.messaging.clone(), state.messaging_health.clone(), state.config.messaging.clone())
        };
        drop(state);
        if last_fold.is_none_or(|at| at.elapsed() >= Duration::from_secs(1800)) {
            match fold_once(&handle, config.journal_fold_delete) {
                Ok(()) => last_fold = Some(std::time::Instant::now()),
                Err(error) => eprintln!("cm-daemon: messaging journal fold skipped: {error}"),
            }
        }
        let current = match handle.try_lock() {
            Ok(slot) => slot.as_ref().map(|s| (s.open_instance.clone(), s.position, s.checkpoint_prefix)),
            Err(_) => None,
        };
        let Some((instance, position, restored)) = current else { continue };
        if instance != checkpoint_instance {
            checkpoint_instance = instance;
            checkpoint_position = restored;
            last_checkpoint = std::time::Instant::now();
            retry_after = None;
        }
        let interval = Duration::from_secs(config.journal_fold_interval_secs.max(300));
        let tail = config.journal_fold_tail_records.max(1);
        let due = checkpoint_due(position, checkpoint_position, last_checkpoint.elapsed(), interval, tail);
        if due && retry_after.is_none_or(|at| std::time::Instant::now() >= at) {
            let start = std::time::Instant::now();
            match Store::save_periodic_checkpoint_when_idle(&handle, &health) {
                Ok((bytes, covered)) => {
                    last_checkpoint = std::time::Instant::now();
                    checkpoint_position = Some(covered);
                    retry_after = None;
                    eprintln!("cm-daemon: periodic messaging checkpoint saved: {bytes} bytes in {:.3}s", start.elapsed().as_secs_f64());
                }
                Err(error) => {
                    // A busy queue is retried at the next tick. Other failures
                    // back off to avoid repeating an expensive failed capture.
                    if error.code != "checkpoint_busy" {
                        retry_after = Some(std::time::Instant::now() + Duration::from_secs(1800));
                    }
                    eprintln!("cm-daemon: periodic messaging checkpoint skipped after {:.3}s: {error}", start.elapsed().as_secs_f64());
                }
            }
        }
      }
    });
    if let Err(error) = result { eprintln!("cm-daemon: messaging fold worker did not start: {error}"); }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn read_regular(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > limit { return Err(invalid("invalid fold file")); }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit { return Err(invalid("fold file exceeds size limit")); }
    Ok(bytes)
}

fn segment_name(name: &str) -> bool {
    name.strip_suffix(".bin")
        .is_some_and(|id| Uuid::parse_str(id).is_ok())
}

/// Write immutable records in position order, then fsync the file and its
/// directory. A returned segment is durable but remains uncommitted until a
/// manifest referencing it has also been published and synced.
#[cfg(test)]
fn write_segment(
    dir: &Path,
    journal: &Path,
    positions: &[u64],
) -> io::Result<Segment> {
    write_segment_with_fault(dir, journal, positions, &mut |_| Ok(()))
}

fn write_segment_with_fault(
    dir: &Path, journal: &Path, positions: &[u64], fault: &mut impl FnMut(&str) -> io::Result<()>,
) -> io::Result<Segment> {
    if positions.is_empty() || positions[0] == 0 || positions.windows(2).any(|p| p[0] >= p[1]) {
        return Err(invalid("invalid fold positions"));
    }
    mkdir(dir)?;
    let name = format!("{}.bin", uuid());
    let path = dir.join(&name);
    let temp = dir.join(format!(".tmp-{}", uuid()));
    let result = (|| {
        let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
        let mut out = BufWriter::new(file);
        let mut digest = Sha256::new();
        out.write_all(MAGIC)?;
        digest.update(MAGIC);
        for &pos in positions {
            let bytes = read_regular(&journal.join(format!("{pos:020}.json")), MAX_RECORD_BYTES)?;
            let len = u64::try_from(bytes.len()).map_err(|_| invalid("journal record too large"))?;
            if len == 0 || len > MAX_RECORD_BYTES {
                return Err(invalid("invalid journal record length"));
            }
            let pos_bytes = pos.to_le_bytes();
            let len_bytes = len.to_le_bytes();
            for part in [&pos_bytes[..], &len_bytes[..], &bytes[..]] {
                out.write_all(part)?;
                digest.update(part);
            }
        }
        out.flush()?;
        fault("segment_flush")?;
        out.get_ref().sync_all()?;
        fault("segment_file_sync")?;
        fs::rename(&temp, &path)?;
        fault("segment_rename")?;
        File::open(dir)?.sync_all()?;
        fault("segment_dir_sync")?;
        Ok(Segment {
            file: name,
            first: positions[0],
            last: *positions.last().unwrap(),
            count: positions.len() as u64,
            sha256: format!("{:x}", digest.finalize()),
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Verify a complete segment before invoking the callback. The second pass
/// reads the same open inode, not a pathname which could be replaced between
/// verification and use. Callers must still validate the embedded journal
/// identity and never overwrite a conflicting live file during rehydration.
pub(super) fn read_segment(
    dir: &Path,
    segment: &Segment,
    mut visit: impl FnMut(u64, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    use std::io::{Seek, SeekFrom};
    if !segment_name(&segment.file) || segment.first == 0 || segment.last < segment.first || segment.count == 0 {
        return Err(invalid("invalid fold segment descriptor"));
    }
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(dir.join(&segment.file))?;
    if !file.metadata()?.is_file() {
        return Err(invalid("fold segment is not a regular file"));
    }
    let mut digest = Sha256::new();
    let mut block = [0; 64 * 1024];
    loop {
        let n = file.read(&mut block)?;
        if n == 0 { break; }
        digest.update(&block[..n]);
    }
    if format!("{:x}", digest.finalize()) != segment.sha256 {
        return Err(invalid("fold segment digest mismatch"));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut input = BufReader::new(file);
    let mut magic = [0; 8];
    input.read_exact(&mut magic)?;
    if &magic != MAGIC { return Err(invalid("unsupported fold segment")); }
    let mut previous = 0;
    for i in 0..segment.count {
        let mut raw = [0; 8];
        input.read_exact(&mut raw)?;
        let pos = u64::from_le_bytes(raw);
        input.read_exact(&mut raw)?;
        let len = u64::from_le_bytes(raw);
        if pos <= previous || (i == 0 && pos != segment.first) || len == 0 || len > MAX_RECORD_BYTES {
            return Err(invalid("invalid fold segment record"));
        }
        let mut bytes = vec![0; len as usize];
        input.read_exact(&mut bytes)?;
        visit(pos, &bytes)?;
        previous = pos;
    }
    if previous != segment.last || input.read(&mut [0])? != 0 {
        return Err(invalid("invalid fold segment boundary"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_prepare_handoff_defers_while_fold_deletes_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(&tmp.path().join("source")).unwrap();
        let mut destination = Store::open(&tmp.path().join("destination")).unwrap();
        send(&mut store, "handoff-before-one");
        send(&mut store, "handoff-before-two");
        store.wait_for_compaction();
        let output = tmp.path().join("seed");
        let target = destination.daemon_id.clone();
        let handle = Arc::new(Mutex::new(Some(store)));
        let mut observed = None;
        fold_once_with_fault(&handle, true, |point| {
            if point == "after_delete" && observed.is_none() {
                let mut slot = handle.try_lock().expect("fold must release the store during deletion");
                let source = slot.as_mut().unwrap();
                observed = Some(source.sync_admin(&json!({"action":"prepare_handoff","target_id":target,"output":output}), &[]));
                assert!(!source.messaging_frozen());
                send(source, "write-after-refused-active-fold-handoff");
            }
            Ok(())
        }).unwrap();
        let result = observed.expect("a deletion occurred");
        if let Ok(seed) = &result {
            let _ = destination.sync_admin(&json!({"action":"install_seed", "seed":output, "seed_sha256":seed["seed_sha256"]}), &[]);
        }
        assert_eq!(result.unwrap_err().code, "checkpoint_busy");
        assert!(!output.exists());
        assert!(!handle.lock().unwrap().as_ref().unwrap().cm_root().join("messaging-handoff.json").exists());
    }

    #[test]
    fn handoff_refuses_a_completed_deletion_fold_before_creating_a_seed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut source = Store::open(&tmp.path().join("source")).unwrap();
        let destination = Store::open(&tmp.path().join("destination")).unwrap();
        send(&mut source, "before-deletion");
        let handle = Arc::new(Mutex::new(Some(source)));
        fold_once(&handle, true).unwrap();
        let output = tmp.path().join("seed");
        let mut slot = handle.lock().unwrap();
        let source = slot.as_mut().unwrap();
        assert!(source.journal_fold_required);
        let error = source.sync_admin(&json!({"action":"prepare_handoff", "target_id":destination.daemon_id, "output":output}), &[]).unwrap_err();
        assert_eq!(error.code, "fold_handoff_unsupported");
        assert!(!output.exists());
        assert!(!source.cm_root().join("messaging-handoff.json").exists());
        assert!(!source.messaging_frozen());
        send(source, "write-after-refused-completed-fold-handoff");
    }

    #[test]
    fn review_manifest_publication_keeps_store_available_during_fsync() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        send(&mut store, "review-fsync");
        store.wait_for_compaction();
        let handle = Arc::new(Mutex::new(Some(store)));
        let mut samples = Vec::new();
        fold_once_with_fault(&handle, false, |point| {
            if ["manifest_file_sync", "manifest_dir_sync", "guard_file_sync", "guard_dir_sync"].contains(&point) {
                samples.push((point.to_string(), handle.try_lock().is_ok()));
            }
            Ok(())
        }).unwrap();
        assert_eq!(samples.len(), 4);
        assert!(samples.iter().all(|(_, available)| *available), "durable fold publication must not hold the messaging lock across filesystem syncs");
    }

    #[test]
    fn checkpoint_schedule_uses_interval_or_unfolded_tail() {
        let interval = Duration::from_secs(6 * 3600);
        assert!(checkpoint_due(20, None, Duration::ZERO, interval, 100_000));
        assert!(!checkpoint_due(100_099, Some(100), Duration::from_secs(100), interval, 100_000));
        assert!(checkpoint_due(100_100, Some(100), Duration::from_secs(100), interval, 100_000));
        assert!(checkpoint_due(100, Some(100), interval, interval, 100_000));
    }

    fn fingerprint(s: &Store) -> Value {
        json!({"events":s.events.iter().map(|e| json!([e.event,e.position,&e.received_at,&e.event_sha256])).collect::<Vec<_>>(),
            "event_index":s.event_index,"position":s.position,"clock":s.clock,
            "channels":s.channels,"memberships":s.memberships,"requests":s.requests,
            "receipts":s.replication.receipts,"rejections":s.replication.rejections,
            "coverage":s.replication.coverage,"marks":s.replication.marks,
            "pending_local":s.read_model.pending_local,"reactions":s.read_model.reactions,
            "norms":s.norms,"member_routes":s.member_routes})
    }

    fn send(s: &mut Store, key: &str) -> Value {
        s.send("owner", "", "owner", &json!({"channel":"general",
            "body":format!("message {key}"),"request_id":key}), &[]).unwrap()
    }

    #[test]
    fn fold_and_mixed_tail_rebuild_equal_raw_journal_and_survive_deletion() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let event = send(&mut store, "one");
        let id = event["event_id"].as_str().unwrap();
        let receipt = store.replication.receipts.get(id).unwrap();
        store.replication.receipts.remove(id);
        store.record_receipt(&receipt).unwrap();
        send(&mut store, "two");
        store.wait_for_compaction();
        let handle = Arc::new(Mutex::new(Some(store)));
        fold_once(&handle, false).unwrap();
        send(handle.lock().unwrap().as_mut().unwrap(), "tail");
        let expected = fingerprint(handle.lock().unwrap().as_ref().unwrap());
        drop(handle);
        let fold = tmp.path().join("messages/main/_replication/journal-fold");
        fs::rename(fold.join("guard.json"), fold.join("guard.saved")).unwrap();
        let mut raw = Store::open(tmp.path()).unwrap();
        assert!(raw.degraded.is_none(), "{:?}", raw.degraded);
        assert_eq!(fingerprint(&raw), expected);
        raw.wait_for_compaction();
        drop(raw);
        fs::rename(fold.join("guard.saved"), fold.join("guard.json")).unwrap();
        let folded = Store::open(tmp.path()).unwrap();
        assert!(folded.degraded.is_none(), "{:?}", folded.degraded);
        assert_eq!(fingerprint(&folded), expected);
        let handle = Arc::new(Mutex::new(Some(folded)));
        fold_once(&handle, true).unwrap();
        drop(handle);
        let restored = Store::open(tmp.path()).unwrap();
        assert_eq!(fingerprint(&restored), expected);
        drop(restored);
        rehydrate_offline(tmp.path()).unwrap();
        fs::rename(fold.join("guard.json"), fold.join("guard.saved")).unwrap();
        let raw_again = Store::open(tmp.path()).unwrap();
        assert_eq!(fingerprint(&raw_again), expected);
    }

    #[test]
    fn settled_checkpoint_skips_folded_prefix_and_replays_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        send(&mut store, "snapshot-before");
        store.wait_for_compaction();
        let handle = Arc::new(Mutex::new(Some(store)));
        fold_once(&handle, false).unwrap();
        Store::save_periodic_checkpoint(&handle).unwrap();
        send(handle.lock().unwrap().as_mut().unwrap(), "snapshot-tail");
        let expected = fingerprint(handle.lock().unwrap().as_ref().unwrap());
        drop(handle);
        let restored = Store::open(tmp.path()).unwrap();
        assert!(restored.open_report.contains("checkpoint=hit"), "{}", restored.open_report);
        assert!(restored.open_report.contains("journal_read=1"), "{}", restored.open_report);
        assert_eq!(fingerprint(&restored), expected);
    }

    #[test]
    fn fold_excludes_concurrent_appends_and_replays_them_as_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        send(&mut store, "before-fold");
        store.wait_for_compaction();
        let handle = Arc::new(Mutex::new(Some(store)));
        let mut appended = false;
        fold_once_with_fault(&handle, false, |point| {
            if point == "before_segment" && !appended {
                let mut slot = handle.try_lock().expect("fold held the store lock while reading records");
                send(slot.as_mut().unwrap(), "during-fold");
                appended = true;
            }
            Ok(())
        }).unwrap();
        assert!(appended);
        let expected = fingerprint(handle.lock().unwrap().as_ref().unwrap());
        drop(handle);
        let restored = Store::open(tmp.path()).unwrap();
        assert!(restored.degraded.is_none(), "{:?}", restored.degraded);
        assert_eq!(fingerprint(&restored), expected);
    }

    #[test]
    fn fold_does_not_publish_or_delete_after_store_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        send(&mut store, "replace-before");
        store.wait_for_compaction();
        let expected = fingerprint(&store);
        let journal = store.journal_dir();
        let position = store.position;
        let fold_dir = store.root.join("_replication/journal-fold");
        let handle = Arc::new(Mutex::new(Some(store)));
        let mut replaced = false;
        fold_once_with_fault(&handle, true, |point| {
            if point == "before_segment" && !replaced {
                let old = handle.lock().unwrap().take();
                drop(old);
                *handle.lock().unwrap() = Some(Store::open(tmp.path()).unwrap());
                replaced = true;
            }
            Ok(())
        }).unwrap();
        assert!(replaced);
        assert!(!fold_dir.join("guard.json").exists());
        assert!(journal.join(format!("{position:020}.json")).exists());
        assert_eq!(fingerprint(handle.lock().unwrap().as_ref().unwrap()), expected);
    }

    #[test]
    fn publication_and_deletion_syncs_do_not_hold_the_store_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        send(&mut store, "before-publication");
        let root = store.root.clone();
        let handle = Arc::new(Mutex::new(Some(store)));
        let mut seen = HashSet::new();
        fold_once_with_fault(&handle, true, |point| {
            let mut slot = handle.try_lock().expect("fold held the store lock at a filesystem boundary");
            if point == "manifest_file_sync" && seen.insert("appended".to_owned()) {
                assert_eq!(try_fold_lock(&root).unwrap_err().code, "checkpoint_busy");
                send(slot.as_mut().unwrap(), "during-publication");
            }
            seen.insert(point.to_owned());
            Ok(())
        }).unwrap();
        for point in ["manifest_write", "manifest_file_sync", "manifest_link", "manifest_dir_sync",
            "guard_write", "guard_file_sync", "guard_rename", "guard_dir_sync", "after_marker",
            "after_delete", "after_dir_sync", "after_delete_manifest"] {
            assert!(seen.contains(point), "missing boundary {point}");
        }
        let expected = fingerprint(handle.lock().unwrap().as_ref().unwrap());
        drop(handle);
        let reopened = Store::open(tmp.path()).unwrap();
        assert!(reopened.degraded.is_none());
        assert_eq!(fingerprint(&reopened), expected);
    }

    #[test]
    fn writer_pin_prevents_reopen_during_unlocked_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        send(&mut store, "before-close");
        store.wait_for_compaction();
        let expected = fingerprint(&store);
        let handle = Arc::new(Mutex::new(Some(store)));
        let mut closed = false;
        fold_once_with_fault(&handle, false, |point| {
            if point == "manifest_file_sync" && !closed {
                drop(handle.lock().unwrap().take());
                let error = match Store::open(tmp.path()) { Ok(_) => panic!("reopened during publication"), Err(e) => e };
                assert_eq!(error.code, "writer_busy");
                closed = true;
            }
            Ok(())
        }).unwrap();
        assert!(closed);
        let reopened = Store::open(tmp.path()).unwrap();
        assert_eq!(fingerprint(&reopened), expected);
    }

    #[test]
    fn interruptions_at_every_fold_boundary_preserve_rebuild() {
        for point in ["before_segment", "segment_flush", "segment_file_sync", "segment_rename",
            "segment_dir_sync", "after_segment", "receipts_flush", "receipts_file_sync",
            "receipts_rename", "receipts_dir_sync", "manifest_write", "manifest_file_sync",
            "manifest_link", "manifest_dir_sync", "manifest_file_commit", "guard_write",
            "guard_file_sync", "guard_rename", "guard_dir_sync", "after_manifest",
            "after_marker", "after_delete", "after_dir_sync", "after_delete_manifest"] {
            let tmp = tempfile::tempdir().unwrap();
            let mut store = Store::open(tmp.path()).unwrap();
            send(&mut store, "one");
            send(&mut store, "two");
            store.wait_for_compaction();
            let expected = fingerprint(&store);
            let handle = Arc::new(Mutex::new(Some(store)));
            let mut fired = false;
            let result = fold_once_with_fault(&handle, true, |at| {
                if at == point && !fired {
                    fired = true;
                    Err(io::Error::other("simulated interruption"))
                } else { Ok(()) }
            });
            assert!(fired && result.is_err(), "{point}");
            drop(handle);
            let mut reopened = Store::open(tmp.path()).unwrap();
            assert!(reopened.degraded.is_none(), "{point}: {:?}", reopened.degraded);
            assert_eq!(fingerprint(&reopened), expected, "{point}");
            reopened.wait_for_compaction();
        }
    }

    #[test]
    fn interruption_during_required_marker_publication_preserves_rebuild() {
        for phase in ["before_rename", "after_rename"] {
            let tmp = tempfile::tempdir().unwrap();
            let mut store = Store::open(tmp.path()).unwrap();
            send(&mut store, "marker-one");
            send(&mut store, "marker-two");
            store.wait_for_compaction();
            let expected = fingerprint(&store);
            let marker = store.root.join("space.json");
            let handle = Arc::new(Mutex::new(Some(store)));
            tests_alloc56::with_fault(marker, phase, || {
                assert!(fold_once(&handle, true).is_err());
            });
            drop(handle);
            let restored = Store::open(tmp.path()).unwrap();
            assert!(restored.degraded.is_none(), "{phase}: {:?}", restored.degraded);
            assert_eq!(fingerprint(&restored), expected, "{phase}");
        }
    }

    #[test]
    fn interrupted_deletion_at_multiple_positions_recovers() {
        for stop_after in [1, 2, 3] {
            let tmp = tempfile::tempdir().unwrap();
            let mut store = Store::open(tmp.path()).unwrap();
            for i in 0..4 { send(&mut store, &format!("delete-{i}")); }
            store.wait_for_compaction();
            let expected = fingerprint(&store);
            let handle = Arc::new(Mutex::new(Some(store)));
            let mut deleted = 0;
            let result = fold_once_with_fault(&handle, true, |point| {
                if point == "after_delete" {
                    deleted += 1;
                    if deleted == stop_after { return Err(io::Error::other("simulated interruption")); }
                }
                Ok(())
            });
            assert!(result.is_err());
            assert_eq!(deleted, stop_after);
            drop(handle);
            let restored = Store::open(tmp.path()).unwrap();
            assert!(restored.degraded.is_none(), "{:?}", restored.degraded);
            assert_eq!(fingerprint(&restored), expected);
        }
    }

    #[test]
    fn later_deletion_reclaims_the_old_floor_and_keeps_the_new_floor() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        send(&mut store, "floor-before");
        store.wait_for_compaction();
        let old_floor = store.position;
        let journal = store.journal_dir();
        let handle = Arc::new(Mutex::new(Some(store)));
        fold_once(&handle, true).unwrap();
        assert!(journal.join(format!("{old_floor:020}.json")).exists());
        let new_floor = {
            let mut slot = handle.lock().unwrap();
            let store = slot.as_mut().unwrap();
            send(store, "floor-after");
            store.position
        };
        let expected = fingerprint(handle.lock().unwrap().as_ref().unwrap());
        fold_once(&handle, true).unwrap();
        assert!(!journal.join(format!("{old_floor:020}.json")).exists());
        assert!(journal.join(format!("{new_floor:020}.json")).exists());
        drop(handle);
        let reopened = Store::open(tmp.path()).unwrap();
        assert_eq!(fingerprint(&reopened), expected);
    }

    #[test]
    fn deletion_refuses_an_incomplete_journal_hidden_by_live_state() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let first = send(&mut store, "missing-publication");
        send(&mut store, "later-publication");
        store.wait_for_compaction();
        let first_id = first["event_id"].as_str().unwrap();
        let first_position = store.published(first_id).unwrap().position;
        let last_position = store.position;
        let journal = store.journal_dir();
        let fold = store.root.join("_replication/journal-fold");
        fs::remove_file(journal.join(format!("{first_position:020}.json"))).unwrap();
        let handle = Arc::new(Mutex::new(Some(store)));
        let error = fold_once(&handle, true).unwrap_err();
        assert_eq!(error.code, "fold_incomplete");
        assert!(!fold.join("guard.json").exists());
        assert!(journal.join(format!("{last_position:020}.json")).exists());
        assert!(!handle.lock().unwrap().as_ref().unwrap().journal_fold_required);
    }

    #[test]
    fn deletion_refuses_a_missing_decision_hidden_by_live_state() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let first = send(&mut store, "missing-decision");
        let id = first["event_id"].as_str().unwrap();
        let position = store.published(id).unwrap().position;
        let journal = store.journal_dir();
        let path = journal.join(format!("{position:020}.json"));
        let mut publication = load(&path).unwrap();
        publication["data"]["hub_receipt"] = Value::Null;
        atomic_replace(&path, &publication).unwrap();
        let receipt = store.replication.receipts.remove(id).unwrap();
        store.record_receipt(&receipt).unwrap();
        let decision = store.position;
        send(&mut store, "after-decision");
        store.wait_for_compaction();
        fs::remove_file(journal.join(format!("{decision:020}.json"))).unwrap();
        let fold = store.root.join("_replication/journal-fold");
        let handle = Arc::new(Mutex::new(Some(store)));
        let error = fold_once(&handle, true).unwrap_err();
        assert_eq!(error.code, "fold_incomplete");
        assert!(!fold.join("guard.json").exists());
    }

    #[test]
    fn periodic_fold_keeps_only_current_and_previous_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        store.wait_for_compaction();
        let fold_dir = store.root.join("_replication/journal-fold");
        let handle = Arc::new(Mutex::new(Some(store)));
        for i in 0..4 {
            if i == 2 {
                fs::write(fold_dir.join(format!("{}.bin", uuid())), b"orphan").unwrap();
                fs::write(fold_dir.join(format!(".tmp-{}", uuid())), b"orphan").unwrap();
            }
            send(handle.lock().unwrap().as_mut().unwrap(), &format!("metadata-{i}"));
            fold_once(&handle, false).unwrap();
        }
        let names: Vec<_> = fs::read_dir(&fold_dir).unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(names.iter().filter(|n| receipt_name(n)).count(), 2);
        assert_eq!(names.iter().filter(|n| manifest_name(n)).count(), 2);
        assert!(!names.iter().any(|n| n.starts_with(".tmp-")));
        let (replica, generation) = {
            let slot = handle.lock().unwrap();
            let store = slot.as_ref().unwrap();
            (store.daemon_id.clone(), store.generation.clone())
        };
        let manifest = load_manifest(&fold_dir, &replica, &generation).unwrap().unwrap();
        assert_eq!(names.iter().filter(|n| segment_name(n)).count(), manifest.segments.len());
        assert!(fold_dir.join("OWNER.md").exists());
        let expected = fingerprint(handle.lock().unwrap().as_ref().unwrap());
        drop(handle);
        let restored = Store::open(tmp.path()).unwrap();
        assert_eq!(fingerprint(&restored), expected);
    }

    #[test]
    fn required_fold_missing_or_corrupt_fails_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        send(&mut store, "one");
        store.wait_for_compaction();
        let replica = store.daemon_id.clone();
        let generation = store.generation.clone();
        let handle = Arc::new(Mutex::new(Some(store)));
        fold_once(&handle, true).unwrap();
        Store::save_periodic_checkpoint(&handle).unwrap();
        drop(handle);
        let reopened = Store::open(tmp.path()).unwrap();
        assert!(reopened.open_report.contains("checkpoint=hit"));
        drop(reopened);
        let fold = tmp.path().join("messages/main/_replication/journal-fold");
        let manifest = load_manifest(&fold, &replica, &generation).unwrap().unwrap();
        fs::rename(fold.join("guard.json"), fold.join("guard.saved")).unwrap();
        assert!(Store::open(tmp.path()).is_err());
        fs::rename(fold.join("guard.saved"), fold.join("guard.json")).unwrap();
        let segment = fold.join(&manifest.segments[0].file);
        fs::write(segment, b"corrupt").unwrap();
        assert!(Store::open(tmp.path()).is_err());
    }

    #[test]
    fn damaged_optional_fold_falls_back_to_retained_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        send(&mut store, "optional-one");
        store.wait_for_compaction();
        let expected = fingerprint(&store);
        let replica = store.daemon_id.clone();
        let generation = store.generation.clone();
        let handle = Arc::new(Mutex::new(Some(store)));
        fold_once(&handle, false).unwrap();
        drop(handle);
        let fold = tmp.path().join("messages/main/_replication/journal-fold");
        let manifest = load_manifest(&fold, &replica, &generation).unwrap().unwrap();
        fs::write(fold.join(&manifest.segments[0].file), b"corrupt").unwrap();
        let restored = Store::open(tmp.path()).unwrap();
        assert!(restored.degraded.is_none(), "{:?}", restored.degraded);
        assert_eq!(fingerprint(&restored), expected);
    }

    #[test]
    fn damaged_required_receipt_checkpoint_fails_closed_even_with_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        send(&mut store, "required-receipt");
        store.wait_for_compaction();
        let replica = store.daemon_id.clone();
        let generation = store.generation.clone();
        let handle = Arc::new(Mutex::new(Some(store)));
        fold_once(&handle, true).unwrap();
        Store::save_periodic_checkpoint(&handle).unwrap();
        drop(handle);
        let fold = tmp.path().join("messages/main/_replication/journal-fold");
        let manifest = load_manifest(&fold, &replica, &generation).unwrap().unwrap();
        fs::write(fold.join(manifest.receipts.unwrap().file), b"corrupt").unwrap();
        assert!(Store::open(tmp.path()).is_err());
    }

    #[test]
    fn corrupt_snapshot_recovers_from_required_fold_and_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        send(&mut store, "required-before");
        store.wait_for_compaction();
        let checkpoint = store.root.join("_replication/startup-checkpoint.bin");
        let handle = Arc::new(Mutex::new(Some(store)));
        fold_once(&handle, true).unwrap();
        Store::save_periodic_checkpoint(&handle).unwrap();
        send(handle.lock().unwrap().as_mut().unwrap(), "required-tail");
        let expected = fingerprint(handle.lock().unwrap().as_ref().unwrap());
        drop(handle);
        fs::write(checkpoint, b"damaged checkpoint").unwrap();
        let restored = Store::open(tmp.path()).unwrap();
        assert!(restored.degraded.is_none(), "{:?}", restored.degraded);
        assert!(restored.open_report.contains("checkpoint=fallback"));
        assert_eq!(fingerprint(&restored), expected);
    }

    #[test]
    fn receipt_checkpoint_preserves_accepted_rejected_and_pending_local_events() {
        let tmp = tempfile::tempdir().unwrap();
        let mut hub = Store::open(&tmp.path().join("hub")).unwrap();
        let mut replica = Store::provision_replica(&tmp.path().join("replica"), &hub.space_descriptor()).unwrap();
        let person = Person { id: replica.participant_id("worker"), name: "Worker".into(),
            session_uid: "worker".into(), task: None, present: true, kind: "agent".into(), engine: None };
        hub.register_host(&replica.daemon_id, true, true, &[person.clone()]).unwrap();
        hub.coordinate(&replica.daemon_id, &person.id, "messaging.send",
            &json!({"channel":"general","body":"Ready","name":"Worker","request_id":"claim"})).unwrap();
        let mut cursor = 0;
        loop {
            let page = hub.export_page(&replica.daemon_id, &BTreeSet::new(), cursor, hub.position).unwrap();
            for wire in page["items"].as_array().unwrap() { replica.ingest_replica(wire).unwrap(); }
            cursor = page["cursor"].as_u64().unwrap();
            if page["complete"] == true { break; }
        }
        let send_local = |store: &mut Store, key: &str| store.send(&person.id, "worker", "agent",
            &json!({"channel":"general","body":key,"request_id":key}), &[person.clone()]).unwrap();
        let accepted = send_local(&mut replica, "accepted");
        let rejected = send_local(&mut replica, "rejected");
        send_local(&mut replica, "pending");
        let wire = replica.wire_event(accepted["event_id"].as_str().unwrap()).unwrap();
        let receipt = hub.accept_upload(&replica.daemon_id, &wire).unwrap();
        replica.record_receipt(&receipt).unwrap();
        replica.reject_replication(rejected["event_id"].as_str().unwrap(), "not_accepted").unwrap();
        replica.wait_for_compaction();
        let expected = fingerprint(&replica);
        let handle = Arc::new(Mutex::new(Some(replica)));
        fold_once(&handle, true).unwrap();
        drop(handle);
        let restored = Store::open(&tmp.path().join("replica")).unwrap();
        assert!(restored.degraded.is_none(), "{:?}", restored.degraded);
        assert_eq!(fingerprint(&restored), expected);
        assert_eq!(restored.read_model.pending_local.len(), 1);
    }

    #[test]
    #[ignore = "measurement fixture; run explicitly on a compute lease"]
    fn fold_open_measurement() {
        use std::time::Instant;
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        for i in 0..2500 {
            let event = send(&mut store, &format!("measure-{i}"));
            if i % 2 == 0 {
                let id = event["event_id"].as_str().unwrap();
                let receipt = store.replication.receipts.get(id).unwrap();
                store.replication.receipts.remove(id);
                store.record_receipt(&receipt).unwrap();
            }
        }
        store.wait_for_compaction();
        let expected = fingerprint(&store);
        drop(store);
        let start = Instant::now();
        let raw = Store::open(tmp.path()).unwrap();
        println!("raw-open={:.3}s {}", start.elapsed().as_secs_f64(), raw.open_report);
        assert_eq!(fingerprint(&raw), expected);
        let handle = Arc::new(Mutex::new(Some(raw)));
        fold_once(&handle, false).unwrap();
        drop(handle);
        let start = Instant::now();
        let folded = Store::open(tmp.path()).unwrap();
        println!("fold-open={:.3}s {}", start.elapsed().as_secs_f64(), folded.open_report);
        assert_eq!(fingerprint(&folded), expected);
    }

    #[test]
    fn segment_round_trip_preserves_exact_journal_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let journal = tmp.path().join("journal");
        let segments = tmp.path().join("segments");
        fs::create_dir(&journal).unwrap();
        let expected = [(3, b"{\"kind\":\"publish\"}\n".as_slice()),
            (8, b"{\"kind\":\"replication.status\"}\n".as_slice())];
        for (pos, bytes) in &expected {
            fs::write(journal.join(format!("{pos:020}.json")), bytes).unwrap();
        }
        let segment = write_segment(&segments, &journal, &[3, 8]).unwrap();
        let mut actual = Vec::new();
        read_segment(&segments, &segment, |pos, bytes| {
            actual.push((pos, bytes.to_vec()));
            Ok(())
        }).unwrap();
        assert_eq!(actual, expected.iter().map(|(p, b)| (*p, b.to_vec())).collect::<Vec<_>>());
    }

    #[test]
    fn corrupt_segment_is_rejected_before_any_record_is_used() {
        let tmp = tempfile::tempdir().unwrap();
        let journal = tmp.path().join("journal");
        let segments = tmp.path().join("segments");
        fs::create_dir(&journal).unwrap();
        fs::write(journal.join(format!("{:020}.json", 1)), b"{}\n").unwrap();
        let segment = write_segment(&segments, &journal, &[1]).unwrap();
        fs::write(segments.join(&segment.file), b"corrupt").unwrap();
        let mut used = false;
        assert!(read_segment(&segments, &segment, |_, _| { used = true; Ok(()) }).is_err());
        assert!(!used);
    }

    #[test]
    fn rehydration_is_idempotent_and_refuses_conflicts() {
        let tmp = tempfile::tempdir().unwrap();
        let journal = tmp.path().join("journal");
        let fold = tmp.path().join("fold");
        fs::create_dir(&journal).unwrap();
        let replica = uuid();
        let generation = uuid();
        let records: Vec<_> = [1, 3].into_iter().map(|pos| {
            (pos, serde_json::to_vec(&json!({"protocol":1,"replica_id":replica,
                "generation":generation,"position":format!("{pos:020}")})).unwrap())
        }).collect();
        for (pos, bytes) in &records {
            fs::write(journal.join(format!("{pos:020}.json")), bytes).unwrap();
        }
        let segment = write_segment(&fold, &journal, &[1, 3]).unwrap();
        let manifest = Manifest { version: 1, replica_id: replica.clone(), generation: generation.clone(),
            covered_through: 3, deletion_started: true, deleted_through: 0, segments: vec![segment], receipts: None };
        publish_manifest(&fold, &manifest).unwrap();
        let manifest = load_manifest(&fold, &replica, &generation).unwrap().unwrap();
        for (pos, _) in &records { fs::remove_file(journal.join(format!("{pos:020}.json"))).unwrap(); }
        rehydrate(&fold, &journal, &manifest).unwrap();
        rehydrate(&fold, &journal, &manifest).unwrap();
        for (pos, bytes) in &records {
            assert_eq!(&fs::read(journal.join(format!("{pos:020}.json"))).unwrap(), bytes);
        }
        let first = journal.join(format!("{:020}.json", 1));
        fs::remove_file(&first).unwrap();
        let outside = tmp.path().join("outside");
        fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, &first).unwrap();
        assert!(rehydrate(&fold, &journal, &manifest).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"outside");
        fs::remove_file(&first).unwrap();
        rehydrate(&fold, &journal, &manifest).unwrap();
        fs::write(journal.join(format!("{:020}.json", 3)), b"conflict").unwrap();
        assert!(rehydrate(&fold, &journal, &manifest).is_err());
        assert_eq!(fs::read(journal.join(format!("{:020}.json", 3))).unwrap(), b"conflict");
    }

    #[test]
    fn guard_rejects_missing_and_changed_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let replica = uuid();
        let generation = uuid();
        let manifest = Manifest { version: 1, replica_id: replica.clone(), generation: generation.clone(),
            covered_through: 0, deletion_started: false, deleted_through: 0, segments: vec![], receipts: None };
        assert!(load_manifest(tmp.path(), &replica, &generation).unwrap().is_none());
        publish_manifest(tmp.path(), &manifest).unwrap();
        assert!(load_manifest(tmp.path(), &replica, &generation).unwrap().is_some());
        let guard: Guard = serde_json::from_slice(&fs::read(tmp.path().join("guard.json")).unwrap()).unwrap();
        fs::write(tmp.path().join(guard.manifest), b"{}").unwrap();
        assert!(load_manifest(tmp.path(), &replica, &generation).is_err());
    }
}
