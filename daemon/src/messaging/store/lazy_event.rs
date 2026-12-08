//! In-memory event projection. The event file remains the authority for its
//! original bytes and digest; v2 checkpoints contain a semantic JSON value,
//! not those original bytes. Never use `model_json` for a wire or digest.
use super::{membership::mention_recipients, strv};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use std::{ops::Deref, sync::{atomic::{AtomicUsize, Ordering}, Arc, OnceLock}};

// Approximate decoded tree cost. This deliberately overestimates the measured
// expansion so a request cannot leave an indefinitely growing cache behind.
const CACHE_BUDGET: usize = 32 * 1024 * 1024;
const CACHE_TARGET: usize = 16 * 1024 * 1024;
static CACHED_WEIGHT: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source { Original, CheckpointModel }

pub(super) struct LazyEvent {
    // Original publication bytes where available. Checkpoint v2 has only a
    // Value, so that source is explicitly marked and re-encoded for the
    // in-memory model only. Original event files are never rewritten.
    model_json: Arc<[u8]>,
    source: Source,
    pub(super) conversation: Box<str>,
    pub(super) id: Box<str>,
    pub(super) space: Box<str>,
    pub(super) kind: Box<str>,
    pub(super) has_attestation: bool,
    pub(super) has_channels: bool,
    pub(super) recipients: Box<[Box<str>]>,
    parsed: OnceLock<Value>,
}

impl std::fmt::Debug for LazyEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyEvent").field("bytes", &self.model_json.len())
            .field("source", &self.source).field("cached", &self.parsed.get().is_some()).finish()
    }
}

impl LazyEvent {
    fn from_parts(value: &Value, bytes: Vec<u8>, source: Source) -> Self {
        Self {
            model_json: bytes.into(), source,
            conversation: strv(value, "conversation_id").into(),
            id: strv(value, "id").into(),
            space: strv(value, "space_id").into(),
            kind: strv(value, "type").into(),
            has_attestation: value["data"]["identity_attestation"].as_str().is_some(),
            has_channels: value["data"]["channels"].as_array().is_some_and(|a| !a.is_empty()),
            recipients: mention_recipients(value).into_iter().map(Box::<str>::from).collect::<Vec<_>>().into_boxed_slice(),
            parsed: OnceLock::new(),
        }
    }

    pub(super) fn from_original(value: &Value, bytes: Vec<u8>) -> Self {
        Self::from_parts(value, bytes, Source::Original)
    }

    pub(super) fn value(&self) -> &Value { self.deref() }

    fn weight(&self) -> usize { self.model_json.len().saturating_mul(8).saturating_add(1024) }

    pub(super) fn discard(&mut self) -> bool {
        if self.parsed.take().is_some() {
            CACHED_WEIGHT.fetch_sub(self.weight(), Ordering::Relaxed);
            true
        } else { false }
    }

    pub(super) fn cache_over_budget() -> bool { CACHED_WEIGHT.load(Ordering::Relaxed) > CACHE_BUDGET }
    pub(super) fn cache_above_target() -> bool { CACHED_WEIGHT.load(Ordering::Relaxed) > CACHE_TARGET }
}
impl From<Value> for LazyEvent {
    fn from(value: Value) -> Self {
        let bytes = serde_json::to_vec(&value).expect("JSON Value is serializable");
        Self::from_parts(&value, bytes, Source::CheckpointModel)
    }
}
impl Deref for LazyEvent {
    type Target = Value;
    fn deref(&self) -> &Value {
        self.parsed.get_or_init(|| {
            let value = serde_json::from_slice(&self.model_json).expect("validated event model JSON");
            CACHED_WEIGHT.fetch_add(self.weight(), Ordering::Relaxed);
            value
        })
    }
}
impl Clone for LazyEvent {
    fn clone(&self) -> Self {
        Self { model_json: self.model_json.clone(), source: self.source,
            conversation: self.conversation.clone(), id: self.id.clone(), space: self.space.clone(),
            kind: self.kind.clone(), has_attestation: self.has_attestation, has_channels: self.has_channels,
            recipients: self.recipients.clone(), parsed: OnceLock::new() }
    }
}
impl Drop for LazyEvent {
    fn drop(&mut self) { self.discard(); }
}
impl Serialize for LazyEvent {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        if let Some(value) = self.parsed.get() {
            value.serialize(s)
        } else {
            // Checkpoint serialization must not populate a store-wide cache.
            let value: Value = serde_json::from_slice(&self.model_json)
                .map_err(serde::ser::Error::custom)?;
            value.serialize(s)
        }
    }
}
impl<'de> Deserialize<'de> for LazyEvent {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Value::deserialize(d).map(Self::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn original_bytes_are_kept_and_v2_model_is_compatible() {
        let bytes = br#" { "id" : "a", "space_id":"s", "type":"message.create", "data":{"mention_recipients":["one"],"extended":{"n":1}}, "extensions":{"future":[1,true,null]} }\n"#.to_vec();
        // Use a literal newline rather than a JSON escape outside the object.
        let mut bytes = bytes[..bytes.len() - 2].to_vec();
        bytes.push(b'\n');
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        let lazy = LazyEvent::from_original(&value, bytes.clone());
        assert_eq!(&*lazy.model_json, bytes);
        assert_eq!(lazy.source, Source::Original);
        assert_eq!(lazy.value(), &value);
        let old = rmp_serde::to_vec(&value).unwrap();
        assert_eq!(rmp_serde::to_vec(&lazy).unwrap(), old);
        let restored: LazyEvent = rmp_serde::from_slice(&old).unwrap();
        assert_eq!(restored.source, Source::CheckpointModel);
        assert_eq!(restored.value(), &value);
        assert_eq!(rmp_serde::to_vec(&restored).unwrap(), old);
    }

    #[test]
    fn generated_unknown_and_extended_fields_round_trip_without_loss() {
        for n in 0..2048u64 {
            let value = json!({"id":format!("event-{n}"), "space_id":"space", "type":if n % 2 == 0 {"future.event"} else {"message.create"},
                "conversation_id":if n % 3 == 0 {json!(null)} else {json!(format!("c-{}", n % 19))},
                "data":{"mentions":["alpha", "beta"], "unknown":{"sequence":[n, n.wrapping_mul(17)], "nullable":null},
                    "channels":if n % 5 == 0 {json!([{"id":format!("c-{n}")}])} else {json!([])}},
                "extensions":{"future": {"unicode":"é中", "bool":n % 2 == 0, "value":n}}});
            let bytes = serde_json::to_vec_pretty(&value).unwrap();
            let lazy = LazyEvent::from_original(&value, bytes.clone());
            assert_eq!(&*lazy.model_json, bytes);
            assert_eq!(lazy.value(), &value);
            assert_eq!(lazy.recipients.iter().map(|v| &**v).collect::<Vec<_>>(), mention_recipients(&value));
            assert_eq!(lazy.has_channels, n % 5 == 0);
            let checkpoint = rmp_serde::to_vec(&lazy).unwrap();
            let old_reader: Value = rmp_serde::from_slice(&checkpoint).unwrap();
            assert_eq!(old_reader, value);
        }
    }

    #[test]
    fn background_store_guards_trim_decoded_events() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = super::super::Store::open(dir.path()).unwrap();
        let value = json!({"id":"fixture", "body":"x".repeat(1024 * 1024)});
        for i in 0..6 {
            store.events.push(super::super::Published {
                event: LazyEvent::from(value.clone()), position: i, received_at: String::new(),
                event_sha256: String::new(),
            });
        }
        let handle = std::sync::Mutex::new(Some(store));
        for nonblocking in [false, true] {
            {
                let slot = if nonblocking {
                    crate::messaging::health::try_messaging_store_lock(&handle).unwrap()
                } else {
                    crate::messaging::health::messaging_store_lock(&handle)
                };
                for event in &slot.as_ref().unwrap().events { let _ = event.event.value(); }
                assert!(LazyEvent::cache_over_budget());
            }
            let slot = handle.lock().unwrap();
            assert!(slot.as_ref().unwrap().events.iter().rev().take(6).any(|event| event.event.parsed.get().is_none()));
        }
    }
}
