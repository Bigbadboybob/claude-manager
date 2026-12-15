//! Optional startup cache. The immutable journal/event tree remains intact.
use super::*;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;
use serde::ser::SerializeSeq;
use serde::ser::Error as _;

const FILE: &str = "_replication/startup-checkpoint.bin";
const MAGIC: &[u8; 8] = b"CMCHATCP";
// Bump when any serialized model changes meaning or representation.
const LEGACY_VERSION: u32 = 2;
const CONTINUITY_VERSION: u32 = 3;
const EVENT_SECTIONS: usize = 8;
const HEADER: u64 = 200;
const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_PERIODIC_MODEL_BYTES: usize = 1024 * 1024 * 1024;
const PERIODIC_EVENT_CHUNK: usize = 8;
const SUCCESSOR_PROJECTION_VERSION: u8 = 1;

// Keep the original frame/model layout. Only cached Name records use maps:
// old decoders can ignore new fields and a rollback writer drops the marker.
fn serialize_checkpoint_names<S: serde::Serializer>(
    names: &BTreeMap<String, Name>, serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    use serde::ser::SerializeMap;
    struct CachedName<'a>(&'a Name);
    impl Serialize for CachedName<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
            let mut value = serde_json::to_value(self.0).map_err(S::Error::custom)?;
            value["checkpoint_successor_version"] = json!(SUCCESSOR_PROJECTION_VERSION);
            value.serialize(serializer)
        }
    }
    let mut map = serializer.serialize_map(Some(names.len()))?;
    for (id, name) in names { map.serialize_entry(id, &CachedName(name))?; }
    map.end()
}

struct ModelBuffer(Vec<u8>);
impl Write for ModelBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let required = self.0.len().saturating_add(bytes.len());
        if required > MAX_PERIODIC_MODEL_BYTES {
            return Err(io::Error::other("periodic checkpoint model exceeds 1 GiB"));
        }
        if self.0.capacity() < required {
            let target = required.max(self.0.capacity().saturating_mul(2)).min(MAX_PERIODIC_MODEL_BYTES);
            self.0.try_reserve_exact(target - self.0.len())
                .map_err(|_| io::Error::other("periodic checkpoint model allocation failed"))?;
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

struct PeriodicCapture {
    root: PathBuf,
    journal: PathBuf,
    instance: String,
    position: u64,
    event_count: usize,
    identity: [u8; 32],
    anchor: [u8; 32],
    model: Vec<u8>,
}

/// Only a newer, intact checkpoint can supersede the just-written capture.
/// Hashing happens outside the store mutex; the caller verifies that the same
/// inode is still installed before deciding to skip publication.
fn verified_newer(path: &Path, captured: &PeriodicCapture) -> io::Result<Option<(u64, fs::Metadata)>> {
    let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() { return Ok(None); }
    let mut header = [0u8; HEADER as usize];
    file.read_exact(&mut header)?;
    let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
    let length = u64::from_le_bytes(header[12..20].try_into().unwrap());
    let position = u64::from_le_bytes(header[20..28].try_into().unwrap());
    let count = u32::from_le_bytes(header[124..128].try_into().unwrap()) as usize;
    if &header[..8] != MAGIC || ![LEGACY_VERSION, CONTINUITY_VERSION].contains(&version)
        || length > MAX_BYTES || meta.len() != HEADER + length
        || position <= captured.position || header[28..60] != captured.identity
        || !(2..=EVENT_SECTIONS + 1).contains(&count) { return Ok(None); }
    let mut sum = 0u64;
    for i in 0..count {
        let n = u64::from_le_bytes(header[128 + i * 8..136 + i * 8].try_into().unwrap());
        if n == 0 { return Ok(None); }
        sum = match sum.checked_add(n) { Some(sum) => sum, None => return Ok(None) };
    }
    if sum != length { return Ok(None); }
    let anchor: [u8; 32] = Sha256::digest(fs::read(captured.journal.join(format!("{position:020}.json")))?).into();
    if header[60..92] != anchor { return Ok(None); }
    let mut digest = Sha256::new();
    let mut block = [0; 64 * 1024];
    loop {
        let n = file.read(&mut block)?;
        if n == 0 { break; }
        digest.update(&block[..n]);
    }
    if header[92..124] != digest.finalize()[..] { return Ok(None); }
    Ok(Some((position, meta)))
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.is_file() && b.is_file() && a.dev() == b.dev() && a.ino() == b.ino()
        && a.len() == b.len() && a.mtime() == b.mtime() && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime() && a.ctime_nsec() == b.ctime_nsec()
}

// One field list keeps the borrowed writer and owned decoder in agreement.
// Runtime state, mutable sidecars and search workers are deliberately absent.
macro_rules! snapshot_fields {
    ($($(#[$attr:meta])* $field:ident: $ty:ty),* $(,)?) => {
        #[derive(Serialize)]
        struct Borrowed<'a> { $($(#[$attr])* $field: &'a $ty,)* }
        #[derive(Deserialize)]
        struct Snapshot { $($field: $ty,)* }
        impl Store {
            fn checkpoint_view(&self) -> Borrowed<'_> { Borrowed { $($field: &self.$field,)* } }
            fn install_checkpoint(&mut self, snapshot: Snapshot) { $(self.$field = snapshot.$field;)* }
        }
    }
}
snapshot_fields! {
    event_index: HashMap<String, usize>,
    lookups: EventLookups,
    #[serde(serialize_with="serialize_checkpoint_names")]
    names: BTreeMap<String, Name>,
    replication: replication::Replication,
    channels: BTreeMap<String, String>,
    channel_paths: HashMap<String, BTreeSet<String>>,
    memberships: BTreeMap<String, BTreeSet<String>>,
    membership_revisions: BTreeMap<String, String>,
    enrolled: BTreeSet<String>,
    conversations: BTreeMap<String, Vec<String>>,
    member_dms: HashMap<String, BTreeSet<String>>,
    requests: BTreeMap<String, (String, String, String)>,
    position: u64,
    clock: u64,
    reads: BTreeMap<String, ReadState>,
    read_model: ReadModel,
    norms: Value,
    owner_availability: Value,
    channel_norms: BTreeMap<String, Value>,
    enrollment_revision: String,
    owner_identity_revision: String,
}

#[derive(Default, Serialize, Deserialize)]
struct ContinuitySnapshot {
    member_routes: Value,
    member_route_event: Option<String>,
    member_channels: BTreeMap<String, BTreeSet<String>>,
    member_channel_sources: BTreeMap<String, String>,
}
impl ContinuitySnapshot {
    // v2 keeps its original model bytes. The new reader recovers only C3
    // metadata from its already-validated immutable event cache, without
    // replaying membership mutations over the final v2 model.
    fn from_legacy(model: &Snapshot, events: &[Published]) -> io::Result<Self> {
        let mut result = Self::default();
        for published in events {
            if &*published.event.kind != member_continuity::ROUTES_EVENT { continue; }
            let event = &published.event;
            if result.member_routes["revision"].as_u64().is_some_and(|old|
                old >= event["data"]["revision"].as_u64().unwrap_or(0)) { continue; }
            result.member_routes = event["data"].clone();
            result.member_routes.as_object_mut().ok_or_else(||invalid("invalid cached member routes"))?.remove("channel_state");
            result.member_route_event = Some(strv(event,"id").into());
            if event["data"]["enabled"] == true {
                let state = &event["data"]["channel_state"];
                result.member_channels = serde_json::from_value(state["member_channels"].clone()).map_err(|e|invalid(e.to_string()))?;
                result.member_channel_sources = serde_json::from_value(state["sources"].clone()).map_err(|e|invalid(e.to_string()))?;
            }
        }
        if result.member_routes["enabled"] == true {
            for record in result.member_routes["members"].as_array().into_iter().flatten() {
                if let (Some(id),Some(pid)) = (record["id"].as_str(),record["pid"].as_str()) {
                    let channels = model.memberships.iter().filter(|(_,members)|members.contains(pid))
                        .map(|(channel,_)|channel.clone()).collect();
                    result.member_channels.insert(id.into(),channels);
                }
            }
        }
        Ok(result)
    }
}

struct DigestWriter<W> {
    inner: W,
    digest: Sha256,
    bytes: u64,
}
impl<W: Write> Write for DigestWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.bytes.saturating_add(bytes.len() as u64) > MAX_BYTES {
            return Err(io::Error::other("startup checkpoint exceeds 4 GiB"));
        }
        let n = self.inner.write(bytes)?;
        self.digest.update(&bytes[..n]);
        self.bytes += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

// pread keeps every decoder pinned to the already-verified inode without
// sharing seek offsets or reopening a pathname that could be replaced.
struct SectionReader<'a> {
    file: &'a File,
    offset: u64,
    remaining: u64,
}
impl Read for SectionReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let n = (self.remaining as usize).min(buffer.len());
        let read = self.file.read_at(&mut buffer[..n], self.offset)?;
        self.offset += read as u64;
        self.remaining -= read as u64;
        Ok(read)
    }
}
enum Decoded {
    Model(Snapshot, Option<ContinuitySnapshot>),
    Events(Vec<Published>),
}
fn decode_sections(file: &File, sections: &[(u64, u64)], version: u32) -> io::Result<(Snapshot, Option<ContinuitySnapshot>, Vec<Published>)> {
    let workers = rebuild::worker_count().min(sections.len());
    let decoded = std::thread::scope(|scope| -> io::Result<Vec<Option<Decoded>>> {
        let (tx, rx) = std::sync::mpsc::channel();
        for worker in 0..workers {
            let tx = tx.clone();
            std::thread::Builder::new()
                .name(format!("cm-chat-checkpoint-{worker}"))
                .spawn_scoped(scope, move || {
                    for i in (worker..sections.len()).step_by(workers) {
                        let (offset, remaining) = sections[i];
                        let result = (|| -> io::Result<Decoded> {
                            let mut reader = BufReader::new(SectionReader {
                                file,
                                offset,
                                remaining,
                            });
                            let mut decoder = rmp_serde::Deserializer::new(&mut reader);
                            let value = if i == 0 {
                                if version == CONTINUITY_VERSION {
                                    <(Snapshot,ContinuitySnapshot)>::deserialize(&mut decoder)
                                        .map(|(model,continuity)|Decoded::Model(model,Some(continuity)))
                                } else {
                                    Snapshot::deserialize(&mut decoder).map(|model|Decoded::Model(model,None))
                                }
                            } else {
                                Vec::<Published>::deserialize(&mut decoder).map(Decoded::Events)
                            }
                            .map_err(|e| invalid(format!("decode checkpoint section {i}: {e}")))?;
                            if reader.read(&mut [0])? != 0 {
                                return Err(invalid("trailing checkpoint section bytes"));
                            }
                            Ok(value)
                        })();
                        if tx.send((i, result)).is_err() {
                            return;
                        }
                    }
                })?;
        }
        drop(tx);
        let mut decoded: Vec<Option<Decoded>> = (0..sections.len()).map(|_| None).collect();
        for _ in 0..sections.len() {
            let (i, result) = rx
                .recv()
                .map_err(|_| invalid("checkpoint decoder stopped"))?;
            decoded[i] = Some(result?);
        }
        Ok(decoded)
    })?;
    let mut decoded = decoded.into_iter();
    let Some(Some(Decoded::Model(model, continuity))) = decoded.next() else {
        return Err(invalid("checkpoint model section missing"));
    };
    let mut events = Vec::with_capacity(model.event_index.len());
    for section in decoded {
        let Some(Decoded::Events(mut chunk)) = section else {
            return Err(invalid("checkpoint event section missing"));
        };
        events.append(&mut chunk);
    }
    Ok((model, continuity, events))
}

impl Store {
    fn checkpoint_identity(&self) -> io::Result<[u8; 32]> {
        let mut digest = Sha256::new();
        digest.update(fs::read(self.root.join("space.json"))?);
        // Configuration changes, including disabling sync, invalidate a cache.
        match fs::read(self.cm_root().join("messaging-sync.json")) {
            Ok(bytes) => digest.update(bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => digest.update(b"standalone"),
            Err(e) => return Err(e),
        }
        digest.update(self.daemon_id.as_bytes());
        Ok(digest.finalize().into())
    }
    fn checkpoint_anchor(&self, position: u64) -> io::Result<[u8; 32]> {
        if position == 0 {
            return Ok([0; 32]);
        }
        Ok(Sha256::digest(fs::read(
            self.journal_dir().join(format!("{position:020}.json")),
        )?)
        .into())
    }

    /// Stream under the writer lock, between committed ingest pages. Failure
    /// leaves the previous cache and authoritative history usable.
    pub fn save_startup_checkpoint(&self) -> Result<u64> {
        // Never probe the holder under Store. report(None) conservatively
        // treats an unknown split-mode pin as configured and uses its ledger.
        let capabilities = if self.member_continuity_enabled() {
            crate::capabilities::report(None)["advertised"].as_array().into_iter().flatten()
                .filter_map(|c|c.as_str().map(str::to_owned)).collect::<Vec<_>>()
        } else { Vec::new() };
        self.save_checkpoint_with_capabilities(&capabilities)
    }

    fn save_checkpoint_with_capabilities(&self, capabilities: &[String]) -> Result<u64> {
        if self.degraded.is_some() || self.ingest_batch.is_some() {
            return Err(err(
                "checkpoint_unavailable",
                "Store is degraded or has an uncommitted ingest page",
            ));
        }
        let path = self.root.join(FILE);
        // The authenticated ON projection vouches for the fleet's advertised
        // capability intersection; also recheck this process's rollback pin.
        let version = if self.member_continuity_enabled() && self.fresh_member_projection()
            && capabilities.iter().any(|c|c == crate::capabilities::MEMBER_CONTINUITY_V1) {
            CONTINUITY_VERSION
        } else { LEGACY_VERSION };
        let parent = path.parent().unwrap();
        mkdir(parent)?;
        let temp = parent.join(format!(".startup-checkpoint-{}", uuid()));
        let result = (|| -> io::Result<u64> {
            let identity = self.checkpoint_identity()?;
            let anchor = self.checkpoint_anchor(self.position)?;
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&temp)?;
            file.write_all(&[0; HEADER as usize])?;
            // Hash blocks rather than every tiny MessagePack scalar write.
            let mut writer = BufWriter::with_capacity(256 * 1024, DigestWriter {
                inner: &mut file,
                digest: Sha256::new(),
                bytes: 0,
            });
            let mut serializer = rmp_serde::Serializer::new(&mut writer);
            (if version == CONTINUITY_VERSION {
                (self.checkpoint_view(), ContinuitySnapshot {
                    member_routes:self.member_routes.clone(),member_route_event:self.member_route_event.clone(),
                    member_channels:self.member_channels.clone(),member_channel_sources:self.member_channel_sources.clone(),
                }).serialize(&mut serializer)
            } else { self.checkpoint_view().serialize(&mut serializer) })
                .map_err(|e| invalid(format!("encode startup checkpoint: {e}")))?;
            writer.flush()?;
            let mut lengths = vec![writer.get_ref().bytes];
            let count = self.events.len().clamp(1, EVENT_SECTIONS);
            for i in 0..count {
                let start = self.events.len() * i / count;
                let end = self.events.len() * (i + 1) / count;
                let before = writer.get_ref().bytes;
                self.events[start..end]
                    .serialize(&mut rmp_serde::Serializer::new(&mut writer))
                    .map_err(|e| invalid(format!("encode checkpoint events: {e}")))?;
                writer.flush()?;
                lengths.push(writer.get_ref().bytes - before);
            }
            writer.flush()?;
            let length = writer.get_ref().bytes;
            let payload: [u8; 32] = writer.get_ref().digest.clone().finalize().into();
            drop(writer);
            file.seek(SeekFrom::Start(0))?;
            file.write_all(MAGIC)?;
            file.write_all(&version.to_le_bytes())?;
            file.write_all(&length.to_le_bytes())?;
            file.write_all(&self.position.to_le_bytes())?;
            file.write_all(&identity)?;
            file.write_all(&anchor)?;
            file.write_all(&payload)?;
            file.write_all(&(lengths.len() as u32).to_le_bytes())?;
            for i in 0..=EVENT_SECTIONS {
                file.write_all(&lengths.get(i).copied().unwrap_or(0).to_le_bytes())?;
            }
            file.sync_all()?;
            #[cfg(test)]
            tests_alloc56::write_fault(&path, "before_rename")?;
            fs::rename(&temp, &path)?;
            File::open(parent)?.sync_all()?;
            Ok(length + HEADER)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result.map_err(ChatError::from)
    }

    /// Capture a consistent model and immutable event prefix for a periodic
    /// cache, then write event chunks without holding the messaging lock.
    /// The journal and durable fold remain authoritative if this cache fails.
    pub(super) fn save_periodic_checkpoint(handle: &Arc<Mutex<Option<Store>>>) -> Result<u64> {
        Self::save_periodic_checkpoint_with_hook(handle, || {})
    }

    fn save_periodic_checkpoint_with_hook(
        handle: &Arc<Mutex<Option<Store>>>,
        after_capture: impl FnOnce(),
    ) -> Result<u64> {
        Self::save_periodic_checkpoint_inner(handle, None, after_capture).map(|(bytes, _)| bytes)
    }

    pub(super) fn save_periodic_checkpoint_when_idle(
        handle: &Arc<Mutex<Option<Store>>>, health: &crate::messaging::health::Health,
    ) -> Result<(u64, u64)> {
        Self::save_periodic_checkpoint_inner(handle, Some(health), || {})
    }

    fn save_periodic_checkpoint_inner(
        handle: &Arc<Mutex<Option<Store>>>, health: Option<&crate::messaging::health::Health>,
        after_capture: impl FnOnce(),
    ) -> Result<(u64, u64)> {
        let mut captured = {
            let slot = if health.is_some() {
                match handle.try_lock() {
                    Ok(slot) => slot,
                    Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => return Err(err("checkpoint_busy", "Messaging store is busy")),
                }
            } else { handle.lock().unwrap_or_else(|p| p.into_inner()) };
            if health.is_some_and(|h| h.capture_busy(std::time::Duration::from_secs(1))) {
                return Err(err("checkpoint_busy", "Messaging requests are already waiting"));
            }
            let locked = Instant::now();
            let s = slot.as_ref().ok_or_else(|| err("checkpoint_unavailable", "Store is not open"))?;
            if s.degraded.is_some() || s.ingest_batch.is_some() {
                return Err(err("checkpoint_unavailable", "Store is degraded or has an uncommitted ingest page"));
            }
            let mut model = ModelBuffer(Vec::new());
            let encoded = s.checkpoint_view().serialize(&mut rmp_serde::Serializer::new(&mut model));
            let capture = encoded.map_err(|e| err("checkpoint_unavailable", format!("Encode checkpoint model: {e}"))).and_then(|()|
                Ok(PeriodicCapture { root: s.root.clone(), journal: s.journal_dir(), instance: s.open_instance.clone(),
                position: s.position, event_count: s.events.len(), identity: s.checkpoint_identity()?,
                anchor: s.checkpoint_anchor(s.position)?, model: std::mem::take(&mut model.0) }));
            let size = capture.as_ref().map_or(model.0.len(), |c| c.model.len());
            eprintln!("cm-daemon: periodic messaging checkpoint model lock {:.3}s ({} bytes)", locked.elapsed().as_secs_f64(), size);
            capture?
        };
        after_capture();
        let path = captured.root.join(FILE);
        let parent = path.parent().unwrap();
        mkdir(parent)?;
        let temp = parent.join(format!(".startup-checkpoint-{}", uuid()));
        let result = (|| -> io::Result<u64> {
            let mut max_event_lock = std::time::Duration::ZERO;
            let mut file = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&temp)?;
            file.write_all(&[0; HEADER as usize])?;
            let mut writer = BufWriter::with_capacity(256 * 1024, DigestWriter {
                inner: &mut file, digest: Sha256::new(), bytes: 0,
            });
            let model = std::mem::take(&mut captured.model);
            writer.write_all(&model)?;
            drop(model);
            writer.flush()?;
            let mut lengths = vec![writer.get_ref().bytes];
            let count = captured.event_count.clamp(1, EVENT_SECTIONS);
            for section in 0..count {
                let start = captured.event_count * section / count;
                let end = captured.event_count * (section + 1) / count;
                let before = writer.get_ref().bytes;
                let mut serializer = rmp_serde::Serializer::new(&mut writer);
                let mut seq = serde::Serializer::serialize_seq(&mut serializer, Some(end - start))
                    .map_err(|e| invalid(format!("encode checkpoint events: {e}")))?;
                for chunk_start in (start..end).step_by(PERIODIC_EVENT_CHUNK) {
                    let chunk_end = (chunk_start + PERIODIC_EVENT_CHUNK).min(end);
                    let chunk = {
                        let slot = handle.lock().unwrap_or_else(|p| p.into_inner());
                        let lock_started = Instant::now();
                        let s = slot.as_ref().ok_or_else(|| invalid("store closed during checkpoint"))?;
                        if s.open_instance != captured.instance || s.events.len() < captured.event_count {
                            return Err(invalid("store changed during checkpoint"));
                        }
                        let events = s.events[chunk_start..chunk_end].to_vec();
                        max_event_lock = max_event_lock.max(lock_started.elapsed());
                        events
                    };
                    for event in chunk {
                        seq.serialize_element(&event).map_err(|e| invalid(format!("encode checkpoint event: {e}")))?;
                    }
                }
                seq.end().map_err(|e| invalid(format!("finish checkpoint events: {e}")))?;
                writer.flush()?;
                lengths.push(writer.get_ref().bytes - before);
            }
            let length = writer.get_ref().bytes;
            let payload: [u8; 32] = writer.get_ref().digest.clone().finalize().into();
            drop(writer);
            file.seek(SeekFrom::Start(0))?;
            file.write_all(MAGIC)?;
            // The v2 representation is already readable by older brains and
            // reconstructs continuity metadata from the immutable event list.
            file.write_all(&LEGACY_VERSION.to_le_bytes())?;
            file.write_all(&length.to_le_bytes())?;
            file.write_all(&captured.position.to_le_bytes())?;
            file.write_all(&captured.identity)?;
            file.write_all(&captured.anchor)?;
            file.write_all(&payload)?;
            file.write_all(&(lengths.len() as u32).to_le_bytes())?;
            for i in 0..=EVENT_SECTIONS {
                file.write_all(&lengths.get(i).copied().unwrap_or(0).to_le_bytes())?;
            }
            file.sync_all()?;
            let newer = verified_newer(&path, &captured).ok().flatten();
            let slot = handle.lock().unwrap_or_else(|p| p.into_inner());
            let s = slot.as_ref().ok_or_else(|| invalid("store closed before checkpoint publish"))?;
            if s.open_instance != captured.instance || s.checkpoint_identity()? != captured.identity
                || s.checkpoint_anchor(captured.position)? != captured.anchor {
                return Err(invalid("checkpoint source changed before publish"));
            }
            // A planned restart may have saved a newer checkpoint while the
            // background writer was streaming events. Do not replace it.
            if let Some((old_pos, verified)) = newer {
                if old_pos <= s.position && fs::symlink_metadata(&path).is_ok_and(|current| same_file(&verified, &current)) {
                    return Ok(0);
                }
            }
            #[cfg(test)]
            tests_alloc56::write_fault(&path, "before_rename")?;
            fs::rename(&temp, &path)?;
            #[cfg(test)]
            tests_alloc56::write_fault(&path, "after_rename")?;
            drop(slot);
            File::open(parent)?.sync_all()?;
            eprintln!("cm-daemon: periodic messaging checkpoint maximum event lock {:.3}s", max_event_lock.as_secs_f64());
            Ok(length + HEADER)
        })();
        let _ = fs::remove_file(&temp);
        result.map(|bytes| (bytes, captured.position)).map_err(ChatError::from)
    }

    fn read_startup_checkpoint(&self) -> io::Result<(Snapshot, ContinuitySnapshot, Vec<Published>, u64, usize)> {
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.root.join(FILE))?;
        if !file.metadata()?.is_file() {
            return Err(invalid("startup checkpoint is not a regular file"));
        }
        let mut header = [0; HEADER as usize];
        file.read_exact(&mut header)?;
        let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
        if &header[..8] != MAGIC || ![LEGACY_VERSION,CONTINUITY_VERSION].contains(&version)
        {
            return Err(invalid("unsupported startup checkpoint schema"));
        }
        let length = u64::from_le_bytes(header[12..20].try_into().unwrap());
        let position = u64::from_le_bytes(header[20..28].try_into().unwrap());
        if length > MAX_BYTES || file.metadata()?.len() != length + HEADER {
            return Err(invalid("invalid startup checkpoint length"));
        }
        let count = u32::from_le_bytes(header[124..128].try_into().unwrap()) as usize;
        if !(2..=EVENT_SECTIONS + 1).contains(&count) {
            return Err(invalid("invalid checkpoint section count"));
        }
        let mut sections = Vec::with_capacity(count);
        let mut offset = HEADER;
        for i in 0..count {
            let n = u64::from_le_bytes(header[128 + i * 8..136 + i * 8].try_into().unwrap());
            if n == 0 || n > length || offset.saturating_add(n) > length + HEADER {
                return Err(invalid("invalid checkpoint section length"));
            }
            sections.push((offset, n));
            offset += n;
        }
        if offset != length + HEADER {
            return Err(invalid("checkpoint sections do not cover payload"));
        }
        if header[28..60] != self.checkpoint_identity()?
            || header[60..92] != self.checkpoint_anchor(position)?
        {
            return Err(invalid(
                "startup checkpoint source or journal anchor changed",
            ));
        }
        let mut digest = Sha256::new();
        let mut block = [0; 64 * 1024];
        loop {
            let n = file.read(&mut block)?;
            if n == 0 {
                break;
            }
            digest.update(&block[..n]);
        }
        if header[92..124] != digest.finalize()[..] {
            return Err(invalid("startup checkpoint digest mismatch"));
        }
        let (mut snapshot, continuity, events) = decode_sections(&file, &sections, version)?;
        if snapshot.position != position || events.len() != snapshot.event_index.len() {
            return Err(invalid("startup checkpoint model shape mismatch"));
        }
        let mut previous = 0;
        let stale_names: HashSet<String> = snapshot.names.iter()
            .filter(|(_, name)| name.checkpoint_successor_version < SUCCESSOR_PROJECTION_VERSION)
            .map(|(id, _)| id.clone()).collect();
        let mut repaired_names = HashSet::new();
        for (i, event) in events.iter().enumerate() {
            if event.position <= previous
                || event.position > position
                || &*event.event.space != self.space_id
                || snapshot.event_index.get(&*event.event.id) != Some(&i)
            {
                return Err(invalid("startup checkpoint publication index mismatch"));
            }
            previous = event.position;
            if &*event.event.kind != "message.create" {
                Self::index_activity(&mut snapshot.read_model, event, i);
            }
            // Reuse the mandatory cached-event validation walk. No journal
            // reads, message decoding, or membership/read-model replay.
            if !stale_names.is_empty() && &*event.event.kind == "identity.update" {
                event.event.with_value(|e| -> io::Result<()> {
                    let identity = &e["data"]["identity"];
                    let Some(id) = identity["participant_id"].as_str().filter(|id| stale_names.contains(*id)) else { return Ok(()) };
                    let mut name: Name = serde_json::from_value(identity.clone()).map_err(|e| invalid(e.to_string()))?;
                    if snapshot.names.get(id).is_none_or(|old| old.revision <= name.revision) {
                        name.checkpoint_successor_version = SUCCESSOR_PROJECTION_VERSION;
                        snapshot.names.insert(id.to_owned(), name);
                        repaired_names.insert(id.to_owned());
                    }
                    Ok(())
                })?;
            }
        }
        let continuity = match continuity {
            Some(state) => state,
            None => ContinuitySnapshot::from_legacy(&snapshot,&events)?,
        };
        Ok((snapshot, continuity, events, length + HEADER, repaired_names.len()))
    }

    pub(super) fn restore_startup_checkpoint(&mut self) {
        let began = Instant::now();
        match self.read_startup_checkpoint() {
            Ok((snapshot, continuity, events, bytes, repaired_names)) => {
                let position = snapshot.position;
                self.install_checkpoint(snapshot);
                self.member_routes = continuity.member_routes;
                self.member_route_event = continuity.member_route_event;
                self.member_channels = continuity.member_channels;
                self.member_channel_sources = continuity.member_channel_sources;
                self.events = events;
                self.attestations = AttestationIndex::rebuild(&self.events, &self.event_index);
                self.checkpoint_prefix = Some(position);
                self.open_report = format!(
                    "checkpoint=hit prefix={position} bytes={bytes} identity_rebuilt={repaired_names} load={:.3}s",
                    began.elapsed().as_secs_f64()
                );
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.open_report = "checkpoint=missing".into();
            }
            Err(e) => {
                self.open_report = format!("checkpoint=fallback ({e})");
            }
        }
    }

    /// Start housekeeping after the model is installed, never on the RPC
    /// readiness path. Directory IO is outside the writer lock; current-index
    /// checks and moves happen in bounded batches under that lock.
    pub(crate) fn start_checkpoint_sweep(handle: &Arc<Mutex<Option<Store>>>) {
        let root = {
            let mut slot = handle.lock().unwrap_or_else(|p| p.into_inner());
            let Some(store) = slot.as_mut().filter(|s| s.checkpoint_sweep_pending) else {
                return;
            };
            store.checkpoint_sweep_pending = false;
            store.root.clone()
        };
        let weak = Arc::downgrade(handle);
        if let Err(e) = std::thread::Builder::new()
            .name("cm-chat-reconcile".into())
            .spawn(move || {
                if let Err(e) = sweep(&root, &weak) {
                    if let Some(handle) = weak.upgrade() {
                        if let Some(store) =
                            handle.lock().unwrap_or_else(|p| p.into_inner()).as_mut()
                        {
                            store.degraded = Some(format!("Recovery reconciliation failed: {e}"));
                        }
                    }
                }
            })
        {
            eprintln!("cm-daemon: checkpoint reconciliation worker: {e}");
        }
    }
}

fn sweep(root: &Path, handle: &Weak<Mutex<Option<Store>>>) -> io::Result<()> {
    fn flush(batch: &mut Vec<PathBuf>, handle: &Weak<Mutex<Option<Store>>>) -> io::Result<()> {
        let handle = handle
            .upgrade()
            .ok_or_else(|| io::Error::other("store closed"))?;
        let mut slot = crate::messaging::health::messaging_store_lock(&handle);
        let store = slot
            .as_mut()
            .ok_or_else(|| io::Error::other("store closed"))?;
        for path in batch.drain(..) {
            let id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.split_once("--"))
                .map(|(origin, event)| format!("{origin}:{event}"));
            if let Some(p) = id.as_deref().and_then(|id| store.published(id)) {
                if store.event_path_indexed(&p.event).map_err(io::Error::other)? == path {
                    continue;
                }
            }
            if !path.exists() {
                continue;
            }
            let destination = store
                .root
                .join("_quarantine")
                .join(format!("staged-{}.json", uuid()));
            mkdir(destination.parent().unwrap())?;
            atomic_replace(
                &destination.with_extension("source"),
                &json!({"source":path.strip_prefix(&store.root).unwrap().to_string_lossy(),"reason":"No retained publication; original request may now be retried"}),
            )?;
            fs::rename(&path, &destination)?;
            File::open(path.parent().unwrap())?.sync_all()?;
            File::open(destination.parent().unwrap())?.sync_all()?;
        }
        Ok(())
    }
    fn visit(
        dir: &Path,
        batch: &mut Vec<PathBuf>,
        handle: &Weak<Mutex<Option<Store>>>,
    ) -> io::Result<()> {
        if !dir.exists() {
            return Ok(());
        }
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_symlink() {
                return Err(invalid("Symlink in event tree"));
            }
            if kind.is_dir() {
                visit(&path, batch, handle)?;
            } else if dir.file_name().is_some_and(|s| s == "_events")
                && path.extension().is_some_and(|s| s == "json")
            {
                batch.push(path);
                if batch.len() == 256 {
                    flush(batch, handle)?;
                }
            }
        }
        Ok(())
    }
    let mut batch = Vec::with_capacity(256);
    for folder in ["_events", "channels", "direct"] {
        visit(&root.join(folder), &mut batch, handle)?;
    }
    flush(&mut batch, handle)
}

#[cfg(test)]
mod tests;
