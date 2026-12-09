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
#[cfg(test)]
thread_local! { static MATERIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[cfg(test)]
pub(super) fn reset_materializations() { MATERIALIZATIONS.with(|count| count.set(0)); }
#[cfg(test)]
pub(super) fn materializations() -> usize { MATERIALIZATIONS.with(|count| count.get()) }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source { Original, CheckpointModel }

pub(super) struct LazyEvent {
    // Original publication bytes where available. Checkpoint v2 has only a
    // Value, so that source is explicitly marked and re-encoded for the
    // in-memory model only. Original event files are never rewritten.
    model_json: Arc<[u8]>,
    source: Source,
    pub(super) conversation: Box<str>,
    pub(super) has_conversation: bool,
    pub(super) conversation_is_null: bool,
    pub(super) id: Box<str>,
    pub(super) id_is_string: bool,
    pub(super) space: Box<str>,
    pub(super) kind: Box<str>,
    pub(super) origin: Box<str>,
    pub(super) actor: Option<Box<str>>,
    pub(super) created_at: Box<str>,
    pub(super) logical_time: u64,
    pub(super) reply_to: Option<Box<str>>,
    pub(super) thread_root: Option<Box<str>>,
    pub(super) has_attestation: bool,
    // Present only for a host.update whose active field is exactly false.
    pub(super) revoked_host: Option<Box<str>>,
    pub(super) channel_targets: Box<[Box<str>]>,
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
        let mut channel_targets: Vec<Box<str>> = value["data"]["channels"].as_array().into_iter().flatten()
            .filter_map(|channel| channel["id"].as_str().map(Box::from)).collect();
        let target = match strv(value, "type") {
            "channel.update" => value["data"]["channel"]["id"].as_str(),
            "channel.membership.initialize" => value["data"]["channel_id"].as_str(),
            _ => None,
        };
        if let Some(target) = target { channel_targets.push(target.into()); }
        Self {
            model_json: bytes.into(), source,
            conversation: strv(value, "conversation_id").into(),
            has_conversation: value["conversation_id"].is_string(),
            conversation_is_null: value["conversation_id"].is_null(),
            id: strv(value, "id").into(),
            id_is_string: value["id"].is_string(),
            space: strv(value, "space_id").into(),
            kind: strv(value, "type").into(),
            origin: strv(value, "origin_daemon_id").into(),
            actor: value["actor"]["id"].as_str().map(Box::from),
            created_at: strv(value, "created_at").into(),
            logical_time: strv(value, "logical_time").parse().unwrap_or(0),
            reply_to: value["data"]["reply_to"].as_str().map(Box::from),
            thread_root: value["data"]["thread_root"].as_str().map(Box::from),
            has_attestation: value["data"]["identity_attestation"].as_str().is_some(),
            revoked_host: if value["type"] == "host.update" && value["data"]["active"] == false {
                value["data"]["host_id"].as_str().map(Box::from)
            } else { None },
            channel_targets: channel_targets.into_boxed_slice(),
            recipients: mention_recipients(value).into_iter().map(Box::<str>::from).collect::<Vec<_>>().into_boxed_slice(),
            parsed: OnceLock::new(),
        }
    }

    pub(super) fn from_original(value: &Value, bytes: Vec<u8>) -> Self {
        Self::from_parts(value, bytes, Source::Original)
    }

    pub(super) fn value(&self) -> &Value { self.deref() }

    /// Inspect a payload without retaining a decoded tree during a long scan.
    pub(super) fn with_value<T>(&self, f: impl FnOnce(&Value) -> T) -> T {
        if let Some(value) = self.parsed.get() { return f(value); }
        #[cfg(test)]
        MATERIALIZATIONS.with(|count| count.set(count.get() + 1));
        let value = serde_json::from_slice(&self.model_json).expect("validated event model JSON");
        f(&value)
    }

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
            #[cfg(test)]
            MATERIALIZATIONS.with(|count| count.set(count.get() + 1));
            let value = serde_json::from_slice(&self.model_json).expect("validated event model JSON");
            CACHED_WEIGHT.fetch_add(self.weight(), Ordering::Relaxed);
            value
        })
    }
}
impl Clone for LazyEvent {
    fn clone(&self) -> Self {
        Self { model_json: self.model_json.clone(), source: self.source,
            conversation: self.conversation.clone(), has_conversation: self.has_conversation, conversation_is_null: self.conversation_is_null,
            id: self.id.clone(), id_is_string: self.id_is_string, space: self.space.clone(), kind: self.kind.clone(),
            origin: self.origin.clone(), actor: self.actor.clone(), created_at: self.created_at.clone(), logical_time: self.logical_time, reply_to: self.reply_to.clone(),
            thread_root: self.thread_root.clone(), has_attestation: self.has_attestation,
            revoked_host: self.revoked_host.clone(),
            channel_targets: self.channel_targets.clone(),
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
                "actor":if n % 7 == 0 {json!({"id":null})} else {json!({"id":format!("a-{}", n % 11)})},
                "origin_daemon_id":if n % 13 == 0 {json!(7)} else {json!("origin")},
                "created_at":if n % 17 == 0 {json!(null)} else {json!("2000-01-01T00:00:00Z")},
                "logical_time":if n % 19 == 0 {json!(n)} else {json!(n.to_string())},
                "data":{"mentions":["alpha", "beta"], "unknown":{"sequence":[n, n.wrapping_mul(17)], "nullable":null},
                    "reply_to":if n % 3 == 0 {json!("parent")} else {json!(null)},
                    "thread_root":if n % 4 == 0 {json!("root")} else {json!(17)},
                    "channels":if n % 5 == 0 {json!([{"id":format!("c-{n}")}])} else {json!([])}},
                "extensions":{"future": {"unicode":"é中", "bool":n % 2 == 0, "value":n}}});
            let bytes = serde_json::to_vec_pretty(&value).unwrap();
            let lazy = LazyEvent::from_original(&value, bytes.clone());
            assert_eq!(&*lazy.model_json, bytes);
            assert_eq!(lazy.value(), &value);
            assert_eq!(lazy.has_conversation, value["conversation_id"].is_string());
            assert_eq!(lazy.conversation_is_null, value["conversation_id"].is_null());
            assert_eq!(lazy.actor.as_deref(), value["actor"]["id"].as_str());
            assert_eq!(&*lazy.origin, strv(&value, "origin_daemon_id"));
            assert_eq!(&*lazy.created_at, strv(&value, "created_at"));
            assert_eq!(lazy.logical_time, strv(&value, "logical_time").parse().unwrap_or(0));
            assert_eq!(lazy.reply_to.as_deref(), value["data"]["reply_to"].as_str());
            assert_eq!(lazy.thread_root.as_deref(), value["data"]["thread_root"].as_str());
            assert_eq!(lazy.recipients.iter().map(|v| &**v).collect::<Vec<_>>(), mention_recipients(&value));
            let expected_channels: Vec<_> = value["data"]["channels"].as_array().unwrap().iter()
                .filter_map(|channel| channel["id"].as_str()).collect();
            assert_eq!(lazy.channel_targets.iter().map(|id| &**id).collect::<Vec<_>>(), expected_channels);
            let checkpoint = rmp_serde::to_vec(&lazy).unwrap();
            let old_reader: Value = rmp_serde::from_slice(&checkpoint).unwrap();
            assert_eq!(old_reader, value);
        }
    }

    #[test]
    fn channel_targets_cover_all_projection_inputs() {
        for (kind, data, expected) in [
            ("future.kind", json!({"channels":[{"id":"a"},{"id":7},{"id":"b"}]}), vec!["a", "b"]),
            ("channel.update", json!({"channels":[{"id":"a"}],"channel":{"id":"b"}}), vec!["a", "b"]),
            ("channel.membership.initialize", json!({"channel_id":"b"}), vec!["b"]),
            ("channel.update", json!({"channel":{"id":null}}), vec![]),
        ] {
            let event = LazyEvent::from(json!({"id":"event","type":kind,"data":data}));
            assert_eq!(event.channel_targets.iter().map(|id| &**id).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn indexed_filters_match_value_filters_for_extended_and_unusual_fields() {
        use super::super::{Store, watches::Scope};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let cid = store.channels["general"].clone();
        for id in [json!(null), json!(""), json!("root"), json!(17)] {
            for thread_root in [json!(null), json!(""), json!("root"), json!(false)] {
                for conversation in [json!(null), json!(cid), json!(9)] {
                    for kind in [json!("message.create"), json!("reaction"), json!(null)] {
                        let value = json!({"id":id,"type":kind,"conversation_id":conversation,
                            "data":{"thread_root":thread_root,"future":{"nested":[1,true,null]}},
                            "extensions":{"unrecognized":"preserved"}});
                        let event = LazyEvent::from(value.clone());
                        assert_eq!(Store::readable_indexed(&event), Store::readable_event(&value));
                        for thread in [None, Some(""), Some("root")] {
                            let scope = Scope { thread: thread.map(str::to_owned), ..Scope::default() };
                            assert_eq!(store.scope_matches_indexed("owner", &scope, &event),
                                store.scope_matches("owner", &scope, &value));
                        }
                    }
                }
            }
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

    #[test]
    fn review_replica_alarm_does_not_decode_all_retained_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = super::super::Store::open(dir.path()).unwrap();
        store.replication.enabled = true;
        store.replication.coordinator_id = "different-coordinator".into();
        store.events.clear();
        let foreign = json!({"id":"fixture", "origin_daemon_id":"foreign-host", "type":"message.create",
            "space_id":"space", "conversation_id":"conversation", "body":"x".repeat(128 * 1024), "data":{}});
        for i in 0..128 {
            store.events.push(super::super::Published { event: LazyEvent::from(foreign.clone()),
                position:i+1, received_at:String::new(), event_sha256:String::new() });
        }
        let handle = std::sync::Mutex::new(Some(store));
        let mut parsed_during = 0usize;
        let over_budget_during;
        {
            let slot = crate::messaging::health::try_messaging_store_lock(&handle).unwrap();
            let store = slot.as_ref().unwrap();
            assert!(store.outbox_overdue().is_empty());
            parsed_during = store.events.iter().filter(|event| event.event.parsed.get().is_some()).count();
            over_budget_during = LazyEvent::cache_over_budget();
            println!("during alarm parsed={parsed_during}/128; over_budget={over_budget_during}");
        }
        let slot = handle.lock().unwrap();
        let parsed_after = slot.as_ref().unwrap().events.iter().filter(|event| event.event.parsed.get().is_some()).count();
        println!("after guard drop parsed={parsed_after}/128");
        assert!(!over_budget_during, "the recurring outbox scan must not materialize an unbounded history while holding the store lock");
        assert!(parsed_during < 128, "foreign history is irrelevant to the local outbox");
    }

    #[test]
    fn periodic_scans_do_not_materialize_unrelated_payloads() {
        use super::super::{Published, Store};
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let start = store.position;
        let cid = store.channels["general"].clone();
        let local = store.daemon_id.clone();
        let viewer = store.participant_id("viewer");
        let foreign = "ffffffff-ffff-4fff-8fff-ffffffffffff";
        store.replication.enabled = true;
        store.replication.coordinator_id = "different-coordinator".into();
        store.read_model.pending_local.clear();
        for i in 0..1026usize {
            let origin = if i >= 1024 { local.as_str() } else { foreign };
            let id = format!("{origin}:{i:08x}-0000-4000-8000-{i:012x}");
            let event = json!({"id":id,"origin_daemon_id":origin,"type":"message.create",
                "actor":{"id":"sender"},"conversation_id":cid,"created_at":"2000-01-01T00:00:00Z",
                "logical_time":i.to_string(),"body":"record ".repeat(1024),"data":{"mention_recipients":[viewer]}});
            store.position += 1;
            store.push_published(Published { event: event.into(), position: store.position,
                received_at:String::new(), event_sha256:String::new() });
        }
        for event in &mut store.events { event.event.discard(); }
        reset_materializations();
        let outbox = store.outbox_overdue();
        assert_eq!(outbox["sender"]["pending_sync"], 2);
        assert_eq!(materializations(), 0, "periodic outbox decoded event payloads");

        let mut monitor: super::super::watches::Monitor = serde_json::from_value(json!({
            "id":"monitor", "scope":{"channel":null,"conversation":cid,"peer":null,"dms":false,"thread":null,"include_children":false},
            "mode":"continuous","notify":"wake","include_self":false,"created_at":"2000-01-01T00:00:00Z",
            "expires_at":null,"state":"active","start":start,"scanned":start,"hit_high":start,
            "hits":0,"acknowledged":start,"closing_fence":null
        })).unwrap();
        reset_materializations();
        assert!(store.scan_monitor(&viewer, &mut monitor, chrono::Utc::now()).unwrap());
        assert_eq!(monitor.hits, 1026);
        assert_eq!(materializations(), 0, "monitor catch-up decoded event payloads");

        reset_materializations();
        assert_eq!(store.wake_intents_for_session("viewer").len(), 1026);
        assert_eq!(materializations(), 0, "wake catch-up decoded event payloads");

        store.replication.hosts.insert("uninterested-host".into(), json!({"active":true,"owner_access":false}));
        reset_materializations();
        let page = store.export_live("uninterested-host", &Default::default(), start, start, store.position).unwrap();
        assert!(page["items"].as_array().unwrap().is_empty());
        assert_eq!(materializations(), 0, "sync interest scan decoded unrelated payloads");

        reset_materializations();
        store.quarantine_staged().unwrap();
        let _ = store.memory_snapshot(std::time::Instant::now() + std::time::Duration::from_secs(1), 10);
        assert_eq!(materializations(), 0, "file reconciliation or metrics decoded event payloads");

        let handle = std::sync::Arc::new(std::sync::Mutex::new(Some(store)));
        let mut slot = handle.lock().unwrap();
        let store = slot.as_mut().unwrap();
        store.configure_search(&handle, 64 * 1024 * 1024);
        assert_eq!(store.prepare_search(&viewer, Some(&cid), false, false).unwrap_err().code, "search_indexing");
        reset_materializations();
        store.finish_search_for_test();
        assert!(materializations() >= 1026, "the fixture must exercise the complete search rebuild");
        assert!(store.events.iter().all(|event| event.event.parsed.get().is_none()),
            "search rebuilding retained decoded payloads during the scan");
        let page = store.read(&viewer, &json!({"conversation":cid,"query":"record","limit":2,"mark_read":false}), &[]).unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 2);
        assert!(store.events.iter().all(|event| event.event.parsed.get().is_none()),
            "search reads retained decoded payloads during the scan");
        reset_materializations();
        let page = store.read(&viewer, &json!({"conversation":cid,"tags":["missing"],"mark_read":false}), &[]).unwrap();
        assert!(page["items"].as_array().unwrap().is_empty());
        assert!(materializations() >= 1026, "the fixture must scan all matching-scope payloads");
        assert!(store.events.iter().all(|event| event.event.parsed.get().is_none()),
            "a long filtered read retained decoded payloads");
        assert!(!LazyEvent::cache_over_budget());
    }

    #[test]
    fn long_norms_history_does_not_fill_the_event_cache() {
        use super::super::{Published, Store};
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let first = store.events.len();
        for i in 0..128usize {
            store.position += 1;
            let value = json!({"id":format!("fixture-{i}"),"type":"norms.update",
                "actor":{"id":"owner"},"created_at":"2000-01-01T00:00:00Z",
                "body":"x".repeat(128 * 1024),"data":{"scope":"global","revision":format!("r-{i}")}});
            store.events.push(Published { event:value.into(), position:store.position,
                received_at:String::new(), event_sha256:String::new() });
        }
        reset_materializations();
        let history = store.norms_document("owner", &json!({"action":"history","limit":50})).unwrap();
        assert_eq!(history["items"].as_array().unwrap().len(), 50);
        assert!(!history["next_cursor"].is_null());
        assert_eq!(materializations(), 51, "only one matching lookahead may be decoded");
        assert!(store.events[first..].iter().all(|event| event.event.parsed.get().is_none()),
            "a long history scan retained decoded event payloads");
        assert!(!LazyEvent::cache_over_budget());
    }

    #[test]
    fn review_revocation_does_not_decode_unrelated_history() {
        use super::super::{Published, Store};
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let host = "ffffffff-ffff-4fff-8fff-ffffffffffff";
        store.register_host(host, false, false, &[]).unwrap();
        let expected = store.revocation_wire(host).unwrap();
        // Re-registering the same revoked host does not publish a newer event.
        let before = store.events.len();
        store.register_host(host, false, false, &[]).unwrap();
        assert_eq!(store.events.len(), before);
        for i in 0..128u64 {
            store.position += 1;
            let e = json!({"id":format!("foreign-{i}"),"type":"message.create",
                "origin_daemon_id":"foreign", "body":"x".repeat(128 * 1024),"data":{}});
            store.events.push(Published { event:e.into(), position:store.position,
                received_at:String::new(), event_sha256:String::new() });
        }
        for i in 0..128u64 {
            store.position += 1;
            let e = json!({"id":format!("other-host-{i}"),"type":"host.update",
                "body":"y".repeat(128 * 1024),
                "data":{"host_id":if i % 2 == 0 {host} else {"other"},"active":i % 2 == 0}});
            store.events.push(Published { event:e.into(), position:store.position,
                received_at:String::new(), event_sha256:String::new() });
        }
        for e in &mut store.events { e.event.discard(); }
        reset_materializations();
        let handle = std::sync::Mutex::new(Some(store));
        let guard = crate::messaging::health::messaging_store_lock(&handle);
        let store = guard.as_ref().unwrap();
        assert_eq!(store.revocation_wire(host).unwrap(), expected);
        assert_eq!(materializations(), 0, "revocation lookup must not decode host updates");
        assert!(store.events.iter().all(|event| event.event.parsed.get().is_none()));
        assert!(!LazyEvent::cache_over_budget());
    }

    #[test]
    fn indexed_revocation_matches_exact_json_fields() {
        for kind in [json!("host.update"), json!("future.event"), json!(null)] {
            for id in [json!("host"), json!(""), json!(null), json!(17)] {
                for active in [json!(false), json!(true), json!(null), json!(0), json!("false")] {
                    let v = json!({"type":kind,"data":{"host_id":id,"active":active},
                        "extensions":{"future":[true,null]}});
                    let event = LazyEvent::from(v.clone());
                    let restored: LazyEvent = rmp_serde::from_slice(&rmp_serde::to_vec(&event).unwrap()).unwrap();
                    for host in ["host", "", "other"] {
                        let expected = v["type"] == "host.update" && v["data"]["host_id"] == host
                            && v["data"]["active"] == false;
                        assert_eq!(event.revoked_host.as_deref() == Some(host), expected);
                        assert_eq!(event.clone().revoked_host.as_deref() == Some(host), expected);
                        assert_eq!(restored.revoked_host.as_deref() == Some(host), expected);
                    }
                }
            }
        }
    }
}
