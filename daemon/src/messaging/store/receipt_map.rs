//! Compact in-memory acceptance receipts with the existing serialized shape.
use serde::{de::{MapAccess, Visitor}, ser::SerializeMap, Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use std::{collections::{BTreeMap, HashMap}, fmt, sync::Arc};

#[derive(Default)]
pub(super) struct ReceiptMap {
    entries: BTreeMap<String, Stored>,
    identities: HashMap<String, Arc<str>>,
}

enum Stored {
    Compact {
        space: Arc<str>, coordinator: Arc<str>, generation: Arc<str>,
        position: Box<str>, digest: Box<str>, extra: Option<Box<Map<String, Value>>>,
    },
    // Preserve unusual legacy values exactly instead of guessing their shape.
    Raw(Value),
}

impl ReceiptMap {
    fn intern(&mut self, value: &str) -> Arc<str> {
        if let Some(id) = self.identities.get(value) { return id.clone(); }
        let id: Arc<str> = Arc::from(value);
        self.identities.insert(value.to_owned(), id.clone());
        id
    }

    pub(super) fn insert(&mut self, id: String, value: Value) -> Option<Value> {
        let compactable = value.as_object().is_some_and(|m| {
            ["space_id", "coordinator_id", "generation", "position", "event_sha256"].iter()
                .all(|k| m.get(*k).is_some_and(Value::is_string))
                && m.get("event_id").and_then(Value::as_str) == Some(id.as_str())
        });
        let stored = if compactable {
            let Value::Object(mut map) = value else { unreachable!() };
            let take = |map: &mut Map<String, Value>, key: &str| {
                match map.remove(key).unwrap() {
                    Value::String(value) => value,
                    _ => unreachable!("receipt was checked before compaction"),
                }
            };
            let space = self.intern(&take(&mut map, "space_id"));
            let coordinator = self.intern(&take(&mut map, "coordinator_id"));
            let generation = self.intern(&take(&mut map, "generation"));
            let position = take(&mut map, "position").into_boxed_str();
            let digest = take(&mut map, "event_sha256").into_boxed_str();
            map.remove("event_id");
            let extra = (!map.is_empty()).then(|| Box::new(map));
            Stored::Compact { space, coordinator, generation, position, digest, extra }
        } else { Stored::Raw(value) };
        self.entries.insert(id.clone(), stored).map(|old| old.value(&id))
    }

    pub(super) fn get(&self, id: &str) -> Option<Value> {
        self.entries.get(id).map(|value| value.value(id))
    }
    pub(super) fn position(&self, id: &str) -> Option<&str> {
        match self.entries.get(id)? {
            Stored::Compact { position, .. } => Some(position),
            Stored::Raw(value) => value["position"].as_str(),
        }
    }
    pub(super) fn remove(&mut self, id: &str) -> Option<Value> {
        self.entries.remove(id).map(|value| value.value(id))
    }
    pub(super) fn contains_key(&self, id: &str) -> bool { self.entries.contains_key(id) }
    pub(super) fn len(&self) -> usize { self.entries.len() }
    pub(super) fn keys(&self) -> impl Iterator<Item = &String> { self.entries.keys() }
    pub(super) fn values_with_ids(&self) -> impl Iterator<Item = (&String, Value)> {
        self.entries.iter().map(|(id, value)| (id, value.value(id)))
    }
}

impl Stored {
    fn value(&self, id: &str) -> Value {
        match self {
            Self::Raw(value) => value.clone(),
            Self::Compact { space, coordinator, generation, position, digest, extra } => {
                let mut map = extra.as_deref().cloned().unwrap_or_default();
                for (key, value) in [("space_id", &**space), ("coordinator_id", &**coordinator),
                    ("generation", &**generation), ("position", &**position),
                    ("event_id", id), ("event_sha256", &**digest)] {
                    map.insert(key.into(), Value::String(value.into()));
                }
                Value::Object(map)
            }
        }
    }
}

struct ReceiptView<'a> { id: &'a str, value: &'a Stored }
impl Serialize for ReceiptView<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.value {
            Stored::Raw(value) => value.serialize(serializer),
            Stored::Compact { space, coordinator, generation, position, digest, extra } => {
                // serde_json's map order is sorted; preserve its byte order in
                // existing MessagePack checkpoints as well as JSON responses.
                let fixed = [("coordinator_id", &**coordinator), ("event_id", self.id),
                    ("event_sha256", &**digest), ("generation", &**generation),
                    ("position", &**position), ("space_id", &**space)];
                let mut output = serializer.serialize_map(Some(fixed.len() + extra.as_ref().map_or(0, |m| m.len())))?;
                let mut extras = extra.as_deref().into_iter().flat_map(|m| m.iter()).peekable();
                for (key, value) in fixed {
                    while extras.peek().is_some_and(|(k, _)| k.as_str() < key) {
                        let (k, v) = extras.next().unwrap();
                        output.serialize_entry(k, v)?;
                    }
                    output.serialize_entry(key, value)?;
                }
                for (key, value) in extras { output.serialize_entry(key, value)?; }
                output.end()
            }
        }
    }
}
impl Serialize for ReceiptMap {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut output = serializer.serialize_map(Some(self.entries.len()))?;
        for (id, value) in &self.entries { output.serialize_entry(id, &ReceiptView { id, value })?; }
        output.end()
    }
}
impl<'de> Deserialize<'de> for ReceiptMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ReceiptVisitor;
        impl<'de> Visitor<'de> for ReceiptVisitor {
            type Value = ReceiptMap;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("a receipt map") }
            fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<ReceiptMap, A::Error> {
                let mut result = ReceiptMap::default();
                while let Some((id, value)) = access.next_entry::<String, Value>()? { result.insert(id, value); }
                Ok(result)
            }
        }
        deserializer.deserialize_map(ReceiptVisitor)
    }
}
impl FromIterator<(String, Value)> for ReceiptMap {
    fn from_iter<T: IntoIterator<Item = (String, Value)>>(iter: T) -> Self {
        let mut map = Self::default();
        for (id, receipt) in iter { map.insert(id, receipt); }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compact_receipts_keep_json_and_checkpoint_bytes_identical() {
        let originals = BTreeMap::from([
            ("a".to_string(), json!({"space_id":"space", "coordinator_id":"hub", "generation":"gen",
                "event_id":"a", "event_sha256":"digest-a", "position":"001", "accepted_from_stale_revision":true})),
            ("b".to_string(), json!({"space_id":"space", "coordinator_id":"previous-hub", "generation":"gen2",
                "event_id":"b", "event_sha256":"digest-b", "position":"002", "zzz": [1,2]})),
            // A legacy malformed or extended value is preserved instead of normalized.
            ("c".to_string(), json!({"event_id":"different", "position":3})),
        ]);
        let compact: ReceiptMap = originals.clone().into_iter().collect();
        assert_eq!(serde_json::to_value(&compact).unwrap(), serde_json::to_value(&originals).unwrap());
        let bytes = rmp_serde::to_vec(&originals).unwrap();
        assert_eq!(rmp_serde::to_vec(&compact).unwrap(), bytes);
        let restored: ReceiptMap = rmp_serde::from_slice(&bytes).unwrap();
        for (id, expected) in &originals { assert_eq!(restored.get(id).as_ref(), Some(expected)); }
        assert_eq!(rmp_serde::to_vec(&restored).unwrap(), bytes);
        let older: BTreeMap<String, Value> = rmp_serde::from_slice(&rmp_serde::to_vec(&restored).unwrap()).unwrap();
        assert_eq!(older, originals);
    }

    #[test]
    fn repeated_identity_strings_are_shared() {
        let mut map = ReceiptMap::default();
        for id in ["a", "b"] {
            map.insert(id.into(), json!({"space_id":"space", "coordinator_id":"hub", "generation":"gen",
                "event_id":id, "event_sha256":"digest", "position":"1"}));
        }
        let (Stored::Compact { space: a, coordinator: b, generation: c, .. },
             Stored::Compact { space: d, coordinator: e, generation: f, .. }) = (&map.entries["a"], &map.entries["b"]) else { panic!("expected compact values") };
        assert!(Arc::ptr_eq(a, d) && Arc::ptr_eq(b, e) && Arc::ptr_eq(c, f));
        assert_eq!(map.remove("a").unwrap()["event_id"], "a");
        assert!(map.get("a").is_none());
    }

    #[test]
    #[ignore = "synthetic RSS measurement; run each mode in a fresh lease process"]
    fn synthetic_receipt_rss() {
        let mode = std::env::var("CM_RECEIPT_RSS_MODE").unwrap();
        let mut raw = BTreeMap::new();
        let mut compact = ReceiptMap::default();
        for i in 0..200_000u64 {
            let id = format!("{i:036}");
            let receipt = json!({"space_id":"00000000-0000-0000-0000-000000000001",
                "coordinator_id":"00000000-0000-0000-0000-000000000002",
                "generation":"00000000-0000-0000-0000-000000000003", "event_id":id,
                "event_sha256":format!("{i:064x}"), "position":format!("{i:020}")});
            if mode == "raw" { raw.insert(id, receipt); }
            else if mode == "compact" { compact.insert(id, receipt); }
            else { panic!("expected raw or compact mode"); }
        }
        std::hint::black_box((&raw, &compact));
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) }, 0);
        let usage = unsafe { usage.assume_init() };
        println!("mode={mode} count=200000 peak_rss_kib={}", usage.ru_maxrss);
    }
}
