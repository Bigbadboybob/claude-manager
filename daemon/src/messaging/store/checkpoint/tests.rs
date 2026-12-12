use super::*;

#[test]
fn review_periodic_capture_replaces_corrupt_same_position_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    send(&mut store, "review-corrupt", "survives");
    let path = store.root.join(FILE);
    let handle = Arc::new(Mutex::new(Some(store)));
    Store::save_periodic_checkpoint(&handle).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    fs::write(&path, &bytes).unwrap();
    let saved = Store::save_periodic_checkpoint(&handle).unwrap();
    assert!(saved > 0);
    drop(handle);
    let restored = Store::open(dir.path()).unwrap();
    assert!(restored.degraded.is_none());
    assert!(restored.open_report.contains("checkpoint=hit"), "a corrupt old checkpoint must be replaced by the healthy new capture");
}

#[test]
fn periodic_checkpoint_defers_for_an_old_messaging_request_and_retries() {
    let dir = tempfile::tempdir().unwrap();
    let handle = Arc::new(Mutex::new(Some(Store::open(dir.path()).unwrap())));
    let health = Arc::new(crate::messaging::health::Health::default());
    let old = Instant::now() - std::time::Duration::from_secs(2);
    crate::messaging::health::measure(health.clone(), Default::default(), "messaging.send", old, || {
        let error = Store::save_periodic_checkpoint_when_idle(&handle, &health).unwrap_err();
        assert_eq!(error.code, "checkpoint_busy");
        Ok(())
    }).unwrap();
    assert!(Store::save_periodic_checkpoint_when_idle(&handle, &health).is_ok());
}

#[test]
fn periodic_checkpoint_does_not_queue_behind_the_store_lock() {
    let dir = tempfile::tempdir().unwrap();
    let handle = Arc::new(Mutex::new(Some(Store::open(dir.path()).unwrap())));
    let health = crate::messaging::health::Health::default();
    let held = handle.lock().unwrap();
    assert_eq!(Store::save_periodic_checkpoint_when_idle(&handle, &health).unwrap_err().code, "checkpoint_busy");
    drop(held);
    assert!(Store::save_periodic_checkpoint_when_idle(&handle, &health).is_ok());
}

// Frozen pre-C3 model layout, independent of the current snapshot field list.
// A rollback's v2 decoder must consume exactly these fields and model bytes.
#[derive(Serialize,Deserialize)]
struct LegacyName {
    name:String, revision:u64, revision_id:String, aliases:Vec<String>,
    session_uid:String, released:bool,
}
macro_rules! legacy_type {
    (names,$ty:ty) => {BTreeMap<String,LegacyName>};
    ($field:ident,$ty:ty) => {$ty};
}
macro_rules! v2_reference {
    ($($field:ident: $ty:ty),* $(,)?) => {
        #[derive(Serialize)]
        struct V2Borrowed<'a> { $($field: &'a $ty,)* }
        #[allow(dead_code)]
        #[derive(Serialize,Deserialize)]
        struct V2Reader { $($field: legacy_type!($field,$ty),)* }
        fn v2_bytes(store: &Store) -> Vec<u8> {
            let model = V2Borrowed { $($field: &store.$field,)* };
            let mut payload = rmp_serde::to_vec(&model).unwrap();
            let mut lengths = vec![payload.len() as u64];
            let count = store.events.len().clamp(1,8);
            for i in 0..count {
                let bytes = rmp_serde::to_vec(&store.events[store.events.len()*i/count..store.events.len()*(i+1)/count]).unwrap();
                lengths.push(bytes.len() as u64);
                payload.extend(bytes);
            }
            let mut header = vec![0_u8;200];
            header[..8].copy_from_slice(b"CMCHATCP");
            header[8..12].copy_from_slice(&2_u32.to_le_bytes());
            header[12..20].copy_from_slice(&(payload.len() as u64).to_le_bytes());
            header[20..28].copy_from_slice(&store.position.to_le_bytes());
            header[28..60].copy_from_slice(&store.checkpoint_identity().unwrap());
            header[60..92].copy_from_slice(&store.checkpoint_anchor(store.position).unwrap());
            header[92..124].copy_from_slice(&Sha256::digest(&payload));
            header[124..128].copy_from_slice(&(lengths.len() as u32).to_le_bytes());
            for (i,length) in lengths.iter().enumerate() { header[128+i*8..136+i*8].copy_from_slice(&length.to_le_bytes()); }
            header.extend(payload);
            header
        }
    }
}

fn rewrite_with_legacy_name_decoder(store:&Store) {
    let path=store.root.join(FILE);
    let bytes=fs::read(&path).unwrap();
    let model_len=u64::from_le_bytes(bytes[128..136].try_into().unwrap()) as usize;
    let old:V2Reader=rmp_serde::from_slice(&bytes[HEADER as usize..HEADER as usize+model_len]).unwrap();
    let model=rmp_serde::to_vec(&old).unwrap();
    let mut payload=model.clone();
    payload.extend_from_slice(&bytes[HEADER as usize+model_len..]);
    let mut header=bytes[..HEADER as usize].to_vec();
    header[12..20].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    header[92..124].copy_from_slice(&Sha256::digest(&payload));
    header[128..136].copy_from_slice(&(model.len() as u64).to_le_bytes());
    header.extend(payload);
    fs::write(path,header).unwrap();
}

#[test]
fn successor_old_checkpoint_repairs_only_names_and_keeps_the_checkpoint_hit() {
    for periodic in [false,true] {
        let dir=tempfile::tempdir().unwrap();
        let mut store=Store::open(dir.path()).unwrap();
        let old=store.participant_id("old");
        let new=store.participant_id("new");
        for (pid,uid,name) in [(&old,"old","Old"),(&new,"new","New")] {
            store.rename(pid,uid,&json!({"name":name,"request_id":format!("name-{uid}")})).unwrap();
        }
        mkdir(store.root.join(FILE).parent().unwrap()).unwrap();
        fs::write(store.root.join(FILE),v2_bytes(&store)).unwrap();
        drop(store);
        let mut store=Store::open(dir.path()).unwrap();
        assert!(store.open_report.contains("checkpoint=hit"),"pre-upgrade checkpoint: {}",store.open_report);
        store.set_successor("owner",&json!({"participant":old,"successor":new,"note":"new agent","request_id":"replace"}),&[]).unwrap();
        for i in 0..200 {send(&mut store,&format!("message-{i}"),"unchanged message history");}
        let expected=fingerprint(&store);
        let handle=Arc::new(Mutex::new(Some(store)));
        if periodic {Store::save_periodic_checkpoint(&handle).unwrap();}
        else {handle.lock().unwrap().as_ref().unwrap().save_startup_checkpoint().unwrap();}
        assert_eq!(handle.lock().unwrap().as_ref().unwrap().read_startup_checkpoint().unwrap().4,0,"current cache must skip the repair");
        rewrite_with_legacy_name_decoder(handle.lock().unwrap().as_ref().unwrap());
        drop(handle);
        lazy_event::reset_materializations();
        let mut restored=Store::open(dir.path()).unwrap();
        assert!(restored.degraded.is_none(),"{:?}",restored.degraded);
        assert!(restored.open_report.contains("checkpoint=hit"),"{}",restored.open_report);
        assert!(restored.open_report.contains("journal_read=0"),"{}",restored.open_report);
        assert!(restored.open_report.contains("identity_rebuilt=2"),"{}",restored.open_report);
        assert!(lazy_event::materializations()<100,"repair decoded ordinary message bodies");
        assert_eq!(fingerprint(&restored),expected,"non-identity models changed");
        assert_eq!(restored.names[&old].successor.as_deref(),Some(new.as_str()));
        assert_eq!(restored.names[&old].final_note.as_deref(),Some("new agent"));
        // A clear after recovery must not resurrect the previous pointer on
        // another rollback/re-upgrade.
        restored.set_successor("owner",&json!({"participant":old,"clear":true,"request_id":"clear"}),&[]).unwrap();
        restored.save_startup_checkpoint().unwrap();
        rewrite_with_legacy_name_decoder(&restored);
        drop(restored);
        let restored=Store::open(dir.path()).unwrap();
        assert!(restored.open_report.contains("checkpoint=hit"),"{}",restored.open_report);
        assert!(restored.names[&old].successor.is_none());
    }
}
v2_reference! {
    event_index: HashMap<String, usize>, lookups: EventLookups,
    names: BTreeMap<String, Name>, replication: replication::Replication,
    channels: BTreeMap<String,String>, channel_paths: HashMap<String,BTreeSet<String>>,
    memberships: BTreeMap<String,BTreeSet<String>>, membership_revisions: BTreeMap<String,String>,
    enrolled: BTreeSet<String>, conversations: BTreeMap<String,Vec<String>>,
    member_dms: HashMap<String,BTreeSet<String>>, requests: BTreeMap<String,(String,String,String)>,
    position: u64, clock: u64, reads: BTreeMap<String,ReadState>, read_model: ReadModel,
    norms: Value, owner_availability: Value, channel_norms: BTreeMap<String,Value>,
    enrollment_revision: String, owner_identity_revision: String,
}

#[test]
fn off_checkpoint_is_byte_identical_to_v2_and_accepted_by_a_v2_reader() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    send(&mut store,"v2-compat","keep legacy bytes");
    store.publish_member_routes(&json!({"revision":1,"enabled":false,"members":[]})).unwrap();
    store.member_channels.insert("mem_cached".into(),BTreeSet::from(["cached".into()]));
    store.member_channel_sources.insert("mem_cached".into(),"agent:old:main".into());
    let expected = v2_bytes(&store);
    store.save_startup_checkpoint().unwrap();
    assert_eq!(fs::read(store.root.join(FILE)).unwrap(),expected,"the public OFF writer preserves v2 too");
    store.save_checkpoint_with_capabilities(&[crate::capabilities::MEMBER_CONTINUITY_V1.into()]).unwrap();
    let actual = fs::read(store.root.join(FILE)).unwrap();
    assert_eq!(actual,expected,"OFF writes the entire original v2 frame and payload");
    assert_eq!(u32::from_le_bytes(actual[8..12].try_into().unwrap()),2);
    let model_length = u64::from_le_bytes(actual[128..136].try_into().unwrap()) as usize;
    let _: V2Reader = rmp_serde::from_slice(&actual[200..200+model_length]).unwrap();
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    assert!(store.open_report.contains("checkpoint=hit"),"{}",store.open_report);
}

#[test]
fn v3_requires_on_and_a_safe_rollback_pin_and_v2_recovers_continuity_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let pid = store.participant_id("main");
    let route = json!({"revision":1,"enabled":true,"members":[{"id":"mem_main","org_id":"main",
        "handle":"main","aliases":["main"],"pid":pid,"occupancy_id":1,
        "main_history":[pid],"participants":[pid]}]});
    store.absorb_api_member_projection(&route).unwrap();
    store.save_checkpoint_with_capabilities(&[]).unwrap();
    assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&2_u32.to_le_bytes());
    drop(store);
    let mut store = Store::open(dir.path()).unwrap();
    assert_eq!(store.member_routes,route,"v2 rebuilds only C3 metadata from cached events");
    assert!(store.open_report.contains("checkpoint=hit"),"{}",store.open_report);
    store.save_checkpoint_with_capabilities(&[crate::capabilities::MEMBER_CONTINUITY_V1.into()]).unwrap();
    assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&2_u32.to_le_bytes(),"a restored ON projection is not fresh fleet evidence");
    store.absorb_api_member_projection(&route).unwrap();
    store.save_checkpoint_with_capabilities(&[crate::capabilities::MEMBER_CONTINUITY_V1.into()]).unwrap();
    assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&3_u32.to_le_bytes());
    drop(store);
    let mut store = Store::open(dir.path()).unwrap();
    assert_eq!(store.member_routes,route);
    assert!(store.open_report.contains("checkpoint=hit"),"{}",store.open_report);
    store.publish_member_routes(&json!({"revision":2,"enabled":false,"members":[]})).unwrap();
    store.save_checkpoint_with_capabilities(&[crate::capabilities::MEMBER_CONTINUITY_V1.into()]).unwrap();
    assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&2_u32.to_le_bytes());
}

#[test]
fn persisted_on_withdrawal_restart_and_stale_fleet_evidence_keep_v2_until_fresh_compatibility() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let compatible = json!({"revision":1,"enabled":true,"members":[]});
    let pins = [crate::capabilities::MEMBER_CONTINUITY_V1.into()];
    store.absorb_api_member_projection(&compatible).unwrap();
    store.save_checkpoint_with_capabilities(&pins).unwrap();
    assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&3_u32.to_le_bytes());
    // Another host withdraws while this host is disconnected. The persisted
    // ON cache survives; its freshness proof must not survive this brain.
    let withdrawn = json!({"revision":2,"enabled":false,"members":[]});
    drop(store);
    let mut store = Store::open(dir.path()).unwrap();
    store.save_checkpoint_with_capabilities(&pins).unwrap();
    assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&2_u32.to_le_bytes());
    store.absorb_api_member_projection(&withdrawn).unwrap();
    store.absorb_api_member_projection(&compatible).unwrap(); // delayed pre-withdrawal reply
    store.save_checkpoint_with_capabilities(&pins).unwrap();
    assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&2_u32.to_le_bytes());
    let recovered = json!({"revision":3,"enabled":true,"members":[]});
    store.absorb_api_member_projection(&recovered).unwrap();
    store.save_checkpoint_with_capabilities(&pins).unwrap();
    assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&3_u32.to_le_bytes());
    store.member_projection_received = Some((3,true,Instant::now()-member_continuity::FLEET_MAX_AGE-std::time::Duration::from_secs(1)));
    store.save_checkpoint_with_capabilities(&pins).unwrap();
    assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&2_u32.to_le_bytes(),"stale proof cannot select v3");
    store.absorb_api_member_projection(&recovered).unwrap(); // same revision renews its bounded lease
    store.save_checkpoint_with_capabilities(&pins).unwrap();
    assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&3_u32.to_le_bytes());
}

#[test]
fn unavailable_api_projection_keeps_cached_routes_without_renewing_v3_freshness() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let pid = store.participant_id("main");
    let route = json!({"revision":1,"enabled":true,"members":[{"id":"mem_ep","org_id":"main",
        "handle":"ep","aliases":["ep"],"pid":pid,"occupancy_id":1,"main_history":[pid],"participants":[pid]}]});
    let pins = [crate::capabilities::MEMBER_CONTINUITY_V1.into()];
    store.absorb_api_member_projection(&route).unwrap();
    let received = store.member_projection_received.unwrap().2;
    let events = store.events.len();
    for _ in 0..12 {
        store.absorb_api_member_projection(&json!({"unavailable":true,"revision":1})).unwrap();
        assert_eq!(store.member_routes,route);
        assert_eq!(store.events.len(),events,"an unavailable reply never publishes routing state");
        assert_eq!(store.member_projection_received.unwrap().2,received,"no freshness renewal");
        store.save_checkpoint_with_capabilities(&pins).unwrap();
        assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&2_u32.to_le_bytes());
        assert!(matches!(store.resolve_member_participant_ref("owner","main/ep",&[]),
            mentions::ParticipantRef::Found(ref actual) if actual==&pid));
    }
    store.absorb_api_member_projection(&route).unwrap();
    store.save_checkpoint_with_capabilities(&pins).unwrap();
    assert_eq!(&fs::read(store.root.join(FILE)).unwrap()[8..12],&3_u32.to_le_bytes());
}

fn send(store: &mut Store, id: &str, body: &str) -> Value {
    store
        .send(
            "owner",
            "owner",
            "owner",
            &json!({"channel":"general","body":body,"request_id":id}),
            &[],
        )
        .unwrap()
}

fn fingerprint(store: &Store) -> Vec<u8> {
    // MessagePack supports tuple map keys. JSON doesn't; use named direct
    // observable model state for a stable comparison instead.
    let value = json!({"events":store.events.iter().map(|p| json!([p.event,p.position,p.received_at,p.event_sha256])).collect::<Vec<_>>(),
        "position":store.position,"clock":store.clock,"names":store.names,"channels":store.channels(),
        "memberships":store.memberships,"conversations":store.conversations,"requests":store.requests,
        "receipts":store.replication.receipts,"rejections":store.replication.rejections,"norms":store.norms,
        "reactions":store.read_model.reactions,"reads":store.reads.iter().filter(|(_, s)| !s.cursors.is_empty() || !s.legacy_pending.is_empty()).collect::<BTreeMap<_, _>>()});
    serde_json::to_vec(&value).unwrap()
}

#[test]
fn periodic_checkpoint_preserves_v2_format_and_replays_a_concurrent_tail() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    send(&mut store, "periodic-before", "before capture");
    let expected_v2 = v2_bytes(&store);
    let path = store.root.join(FILE);
    let handle = Arc::new(Mutex::new(Some(store)));
    Store::save_periodic_checkpoint_with_hook(&handle, || {
        let mut slot = handle.try_lock().expect("capture kept the store lock");
        send(slot.as_mut().unwrap(), "periodic-tail", "after capture");
    }).unwrap();
    assert_eq!(fs::read(&path).unwrap(), expected_v2);
    let expected = fingerprint(handle.lock().unwrap().as_ref().unwrap());
    drop(handle);
    let fast = Store::open(dir.path()).unwrap();
    assert!(fast.open_report.contains("checkpoint=hit"), "{}", fast.open_report);
    assert_eq!(fingerprint(&fast), expected);
    drop(fast);
    fs::remove_file(&path).unwrap();
    let raw = Store::open(dir.path()).unwrap();
    assert_eq!(fingerprint(&raw), expected);
}

#[test]
fn periodic_checkpoint_does_not_replace_a_newer_restart_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    send(&mut store, "periodic-old", "old");
    let path = store.root.join(FILE);
    let handle = Arc::new(Mutex::new(Some(store)));
    let bytes = Store::save_periodic_checkpoint_with_hook(&handle, || {
        let mut slot = handle.lock().unwrap();
        let store = slot.as_mut().unwrap();
        send(store, "periodic-new", "new");
        store.save_startup_checkpoint().unwrap();
    }).unwrap();
    assert_eq!(bytes, 0, "a newer checkpoint must remain in place");
    let current = handle.lock().unwrap().as_ref().unwrap().position;
    let header = fs::read(&path).unwrap();
    assert_eq!(u64::from_le_bytes(header[20..28].try_into().unwrap()), current);
}

#[test]
fn periodic_checkpoint_replaces_a_corrupt_checkpoint_at_the_same_position() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    send(&mut store, "corrupt-same", "survives");
    let path = store.root.join(FILE);
    let handle = Arc::new(Mutex::new(Some(store)));
    Store::save_periodic_checkpoint(&handle).unwrap();
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, bytes).unwrap();
    assert!(Store::save_periodic_checkpoint(&handle).unwrap() > 0);
    drop(handle);
    let reopened = Store::open(dir.path()).unwrap();
    assert!(reopened.degraded.is_none());
    assert!(reopened.open_report.contains("checkpoint=hit"));
}

#[test]
fn periodic_checkpoint_does_not_trust_a_corrupt_newer_payload() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    send(&mut store, "capture-before", "before");
    let path = store.root.join(FILE);
    let handle = Arc::new(Mutex::new(Some(store)));
    let written = Store::save_periodic_checkpoint_with_hook(&handle, || {
        let mut slot = handle.lock().unwrap();
        let store = slot.as_mut().unwrap();
        send(store, "capture-after", "after");
        store.save_startup_checkpoint().unwrap();
        let mut bytes = fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&path, bytes).unwrap();
    }).unwrap();
    assert!(written > 0, "a corrupt newer payload must not suppress a valid capture");
    drop(handle);
    let reopened = Store::open(dir.path()).unwrap();
    assert!(reopened.degraded.is_none());
    assert!(reopened.open_report.contains("checkpoint=hit"));
}

#[test]
fn periodic_checkpoint_failure_keeps_the_previous_cache() {
    for phase in ["before_rename", "after_rename"] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        send(&mut store, "periodic-one", "one");
        store.save_startup_checkpoint().unwrap();
        let path = store.root.join(FILE);
        let previous = fs::read(&path).unwrap();
        send(&mut store, "periodic-two", "two");
        let handle = Arc::new(Mutex::new(Some(store)));
        tests_alloc56::with_fault(path.clone(), phase, || {
            assert!(Store::save_periodic_checkpoint(&handle).is_err());
        });
        if phase == "before_rename" { assert_eq!(fs::read(&path).unwrap(), previous); }
        let expected = fingerprint(handle.lock().unwrap().as_ref().unwrap());
        drop(handle);
        let reopened = Store::open(dir.path()).unwrap();
        assert!(reopened.open_report.contains("checkpoint=hit"));
        assert_eq!(fingerprint(&reopened), expected, "{phase}");
    }
}

#[test]
fn periodic_checkpoint_aborts_if_the_store_instance_changes() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    send(&mut store, "instance-one", "one");
    let path = store.root.join(FILE);
    let handle = Arc::new(Mutex::new(Some(store)));
    let result = Store::save_periodic_checkpoint_with_hook(&handle, || {
        let old = handle.lock().unwrap().take();
        drop(old);
        let replacement = Store::open(dir.path()).unwrap();
        *handle.lock().unwrap() = Some(replacement);
    });
    assert!(result.is_err());
    assert!(!path.exists());
}

#[test]
fn periodic_v2_checkpoint_preserves_member_continuity_state() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let pid = store.participant_id("main");
    let route = json!({"revision":1,"enabled":true,"members":[{"id":"mem_main","org_id":"main",
        "handle":"main","aliases":["main"],"pid":pid,"occupancy_id":1,
        "main_history":[pid],"participants":[pid]}]});
    store.absorb_api_member_projection(&route).unwrap();
    let expected_routes = store.member_routes.clone();
    let expected_channels = store.member_channels.clone();
    let expected_sources = store.member_channel_sources.clone();
    let handle = Arc::new(Mutex::new(Some(store)));
    Store::save_periodic_checkpoint(&handle).unwrap();
    drop(handle);
    let restored = Store::open(dir.path()).unwrap();
    assert!(restored.open_report.contains("checkpoint=hit"));
    assert_eq!(restored.member_routes, expected_routes);
    assert_eq!(restored.member_channels, expected_channels);
    assert_eq!(restored.member_channel_sources, expected_sources);
}

#[test]
fn checkpoint_and_tail_match_full_replay_and_keep_request_dedup() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let first = send(&mut store, "before", "before checkpoint");
    store
        .react(
            "owner",
            &json!({"message_id":first["event_id"],"emoji":"✅","request_id":"react"}),
        )
        .unwrap();
    let person = Person {
        id: store.participant_id("scout"),
        name: "Scout".into(),
        session_uid: "scout".into(),
        task: None,
        present: true,
        kind: "agent".into(),
        engine: None,
    };
    store.send(&person.id, "scout", "agent", &json!({"channel":"general","name":"Checkpoint Scout","body":"named","request_id":"name"}), std::slice::from_ref(&person)).unwrap();
    store
        .send(
            "owner",
            "owner",
            "owner",
            &json!({"dm":person.id,"body":"private","request_id":"dm"}),
            std::slice::from_ref(&person),
        )
        .unwrap();
    let channel = store.channels["general"].clone();
    let revision = store.channel_info("general", &channel)["revision"].clone();
    store.channel_action("owner", &json!({"action":"update","path":"general","description":"checkpoint metadata","expected_revision":revision,"request_id":"channel-update"}), &[]).unwrap();
    store.read("owner", &json!({"channel":"general"}), &[]).unwrap();
    assert!(!store.reads["owner"].cursors.is_empty());
    store.save_startup_checkpoint().unwrap();
    send(&mut store, "after", "after checkpoint");
    let expected = fingerprint(&store);
    drop(store);
    let mut fast = Store::open(dir.path()).unwrap();
    assert!(
        fast.open_report.contains("checkpoint=hit"),
        "{}",
        fast.open_report
    );
    assert!(
        fast.open_report.contains("journal_read=1"),
        "{}",
        fast.open_report
    );
    assert_eq!(fingerprint(&fast), expected);
    assert!(
        !fast.lookups.channel_revisions.is_empty(),
        "tuple-key indexes round-trip through MessagePack"
    );
    let again = send(&mut fast, "before", "before checkpoint");
    assert_eq!(again["event_id"], first["event_id"]);
    drop(fast);
    fs::remove_file(dir.path().join("messages/main").join(FILE)).unwrap();
    let full = Store::open(dir.path()).unwrap();
    assert_eq!(fingerprint(&full), expected);
}

#[test]
fn corrupt_truncated_versioned_and_wrong_source_caches_fall_back_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    send(&mut store, "saved", "saved body");
    store.save_startup_checkpoint().unwrap();
    let expected = fingerprint(&store);
    let path = store.root.join(FILE);
    let good = fs::read(&path).unwrap();
    drop(store);
    for offset in [0, 8, 12, 28, 60, 92, 124, 128, HEADER as usize + 1] {
        let mut bad = good.clone();
        bad[offset] ^= 0x7f;
        fs::write(&path, bad).unwrap();
        let reopened = Store::open(dir.path()).unwrap();
        assert!(reopened.degraded.is_none(), "{}", reopened.open_report);
        assert!(
            reopened.open_report.contains("checkpoint=fallback"),
            "{}",
            reopened.open_report
        );
        assert_eq!(fingerprint(&reopened), expected);
    }
    fs::write(&path, &good[..good.len() / 2]).unwrap();
    let reopened = Store::open(dir.path()).unwrap();
    assert!(reopened.degraded.is_none());
    assert_eq!(fingerprint(&reopened), expected);
}

#[test]
fn checkpoint_failure_preserves_prior_cache_and_tail_corruption_stays_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    send(&mut store, "saved", "prefix");
    store.save_startup_checkpoint().unwrap();
    let path = store.root.join(FILE);
    let good = fs::read(&path).unwrap();
    send(&mut store, "tail", "tail");
    tests_alloc56::with_fault(path.clone(), "before_rename", || {
        assert!(store.save_startup_checkpoint().is_err());
    });
    assert_eq!(fs::read(&path).unwrap(), good);
    assert!(store.degraded.is_none());
    let tail = store
        .journal_dir()
        .join(format!("{:020}.json", store.position));
    drop(store);
    let reopened = Store::open(dir.path()).unwrap();
    assert!(reopened.open_report.contains("checkpoint=hit"));
    assert!(reopened.degraded.is_none());
    drop(reopened);
    fs::write(tail, "broken journal tail").unwrap();
    let broken = Store::open(dir.path()).unwrap();
    assert!(
        broken.degraded.is_some(),
        "the authoritative tail is never hidden by the cache"
    );
}

#[test]
fn current_personal_sidecars_override_checkpoint_age_and_sweep_preserves_new_publications() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    send(&mut store, "saved", "prefix");
    store.save_startup_checkpoint().unwrap();
    store
        .register_monitor(
            "owner",
            &json!({"scope":{"channel":"general"},"request_id":"new-watch","notify":"none"}),
            &[],
        )
        .unwrap();
    store.read("owner", &json!({"channel":"general"}), &[]).unwrap();
    let cursor = store.reads["owner"].cursors.clone();
    let personal = serde_json::to_value(store.personal_state("owner")).unwrap();
    let orphan = store.root.join("_events/orphan.json");
    fs::write(&orphan, "unpublished evidence").unwrap();
    drop(store);
    let mut fast = Store::open(dir.path()).unwrap();
    assert!(fast.open_report.contains("checkpoint=hit"));
    assert_eq!(
        serde_json::to_value(fast.personal_state("owner")).unwrap(),
        personal
    );
    assert_eq!(fast.reads["owner"].cursors, cursor, "post-checkpoint read sidecars stay current");
    assert!(
        orphan.exists(),
        "orphan custody is deferred until after readiness"
    );
    let committed = send(&mut fast, "new-after-open", "new committed body");
    let event_path = fast.event_path(&committed["event"]).unwrap();
    let root = fast.root.clone();
    let handle = Arc::new(Mutex::new(Some(fast)));
    sweep(&root, &Arc::downgrade(&handle)).unwrap();
    assert!(!orphan.exists());
    assert!(
        event_path.exists(),
        "the sweep checks the live index before moving files"
    );
    assert!(fs::read_dir(root.join("_quarantine")).unwrap().any(|e| e
        .unwrap()
        .path()
        .extension()
        .is_some_and(|s| s == "source")));
}

#[test]
fn checkpoint_size_limit_does_not_require_a_large_allocation() {
    let mut writer = DigestWriter {
        inner: Vec::new(),
        digest: Sha256::new(),
        bytes: MAX_BYTES - 1,
    };
    assert!(writer.write_all(b"xx").is_err());
    assert!(writer.inner.is_empty());
}

#[test]
#[ignore = "disposable filesystem timing probe; run explicitly with --nocapture"]
fn checkpoint_startup_benchmark() {
    let count = std::env::var("CM_CHECKPOINT_BENCH_EVENTS")
        .ok()
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(50_000);
    assert!((1..=1_000_000).contains(&count));
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = tempfile::tempdir_in(target).unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    send(&mut store, "template", &"benchmark body ".repeat(20));
    let template = store.events.last().unwrap().event.value().clone();
    let original = load(
        &store
            .journal_dir()
            .join(format!("{:020}.json", store.position)),
    )
    .unwrap();
    for i in 1..=count {
        let mut event = template.clone();
        event["id"] = json!(format!(
            "{}:{}",
            store.daemon_id,
            Uuid::from_u128(i as u128)
        ));
        event["logical_time"] = json!((store.clock + i).to_string());
        event["request"]["key"] = json!(format!("bench-{i}"));
        let bytes = serde_json::to_vec_pretty(&event).unwrap();
        let path = store.event_path(&event).unwrap();
        let mut journal = original.clone();
        journal["position"] = json!(format!("{:020}", store.position + i));
        journal["event_id"] = event["id"].clone();
        journal["event_sha256"] = json!(hash(&bytes));
        journal["data"]["event_path"] =
            json!(path.strip_prefix(&store.root).unwrap().to_string_lossy());
        journal["data"]["logical_clock"] = json!(store.clock + i);
        journal["data"]["hub_receipt"] = json!({"space_id":store.space_id,"coordinator_id":store.daemon_id,
            "generation":store.generation,"position":format!("{:020}", store.position + i),
            "event_id":event["id"],"event_sha256":hash(&bytes)});
        fs::write(path, bytes).unwrap();
        fs::write(
            store
                .journal_dir()
                .join(format!("{:020}.json", store.position + i)),
            serde_json::to_vec_pretty(&journal).unwrap(),
        )
        .unwrap();
    }
    drop(store);
    let began = Instant::now();
    let full = Store::open(dir.path()).unwrap();
    let full_seconds = began.elapsed().as_secs_f64();
    assert!(full.degraded.is_none(), "{:?}", full.degraded);
    let expected = (
        full.events.len(),
        full.position,
        full.clock,
        full.requests.len(),
    );
    let began = Instant::now();
    let bytes = full.save_startup_checkpoint().unwrap();
    let save_seconds = began.elapsed().as_secs_f64();
    drop(full);
    let began = Instant::now();
    let fast = Store::open(dir.path()).unwrap();
    let fast_seconds = began.elapsed().as_secs_f64();
    assert!(fast.degraded.is_none(), "{:?}", fast.degraded);
    assert!(
        fast.open_report.contains("checkpoint=hit"),
        "{}",
        fast.open_report
    );
    assert_eq!(
        (
            fast.events.len(),
            fast.position,
            fast.clock,
            fast.requests.len()
        ),
        expected
    );
    println!(
        "{}",
        json!({"events":count,"full_open_s":full_seconds,"save_s":save_seconds,"fast_open_s":fast_seconds,"checkpoint_bytes":bytes,"open_report":fast.open_report})
    );
}

#[test]
#[ignore = "builds a disposable million-event store on a compute lease"]
fn successor_old_checkpoint_million_event_fixture() {
    let root=PathBuf::from(std::env::var_os("CM_CHECKPOINT_BENCH_ROOT").expect("set a disposable fixture root"));
    assert!(!root.exists(),"fixture root must be fresh");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("DISPOSABLE_CHECKPOINT_BENCH"),b"synthetic store only\n").unwrap();
    fs::write(root.join("OWNER.md"),format!("Session: Successor-Ptr / ts-18f06bc82e295717-a\nCreated: 2026-12-12\nPurpose: 1M-event checkpoint upgrade benchmark; over 5 GB is expected for canonical event/journal files and checkpoint\nkeep: benchmark timing logs in lease runs/ only\ndelete-after: benchmark completes\n")).unwrap();
    let count=std::env::var("CM_CHECKPOINT_BENCH_EVENTS").ok().and_then(|s|s.parse::<u64>().ok()).unwrap_or(1_000_000);
    assert!((1..=1_100_000).contains(&count));
    let began=Instant::now();
    let mut store=Store::open(&root).unwrap();
    for i in 0..128 {
        let uid=format!("synthetic-{i}");
        let pid=store.participant_id(&uid);
        store.rename(&pid,&uid,&json!({"name":format!("Synthetic-{i}"),"request_id":uid})).unwrap();
    }
    send(&mut store,"template",&"synthetic checkpoint body ".repeat(8));
    let template=store.events.last().unwrap().event.value().clone();
    let original=load(&store.journal_dir().join(format!("{:020}.json",store.position))).unwrap();
    for i in 1..=count {
        let mut event=template.clone();
        event["id"]=json!(format!("{}:{}",store.daemon_id,Uuid::from_u128(i as u128)));
        event["logical_time"]=json!((store.clock+i).to_string());
        event["request"]["key"]=json!(format!("synthetic-{i}"));
        let bytes=serde_json::to_vec(&event).unwrap();
        let path=store.event_path(&event).unwrap();
        let mut journal=original.clone();
        journal["position"]=json!(format!("{:020}",store.position+i));
        journal["event_id"]=event["id"].clone();
        journal["event_sha256"]=json!(hash(&bytes));
        journal["data"]["event_path"]=json!(path.strip_prefix(&store.root).unwrap().to_string_lossy());
        journal["data"]["logical_clock"]=json!(store.clock+i);
        journal["data"]["hub_receipt"]=json!({"space_id":store.space_id,"coordinator_id":store.daemon_id,
            "generation":store.generation,"position":format!("{:020}",store.position+i),"event_id":event["id"],"event_sha256":hash(&bytes)});
        fs::write(path,bytes).unwrap();
        fs::write(store.journal_dir().join(format!("{:020}.json",store.position+i)),serde_json::to_vec(&journal).unwrap()).unwrap();
        if i%100_000==0 {println!("fixture events={i} seconds={:.3}",began.elapsed().as_secs_f64());}
    }
    drop(store);
    let opened=Instant::now();
    let store=Store::open(&root).unwrap();
    assert!(store.degraded.is_none(),"{:?}",store.degraded);
    println!("{}",json!({"phase":"fixture_replay","events":store.events.len(),"open_s":opened.elapsed().as_secs_f64(),"open_report":store.open_report}));
    let checkpoint=v2_bytes(&store);
    mkdir(store.root.join(FILE).parent().unwrap()).unwrap();
    fs::write(store.root.join(FILE),&checkpoint).unwrap();
    println!("{}",json!({"phase":"fixture_ready","events":store.events.len(),"checkpoint_bytes":checkpoint.len(),"names":store.names.len(),"build_s":began.elapsed().as_secs_f64()}));
}
#[test]
fn review_checkpoint_reopen_refuses_corrupted_event_wire_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(dir.path()).unwrap();
    let result = send(&mut store, "review-corrupt-wire", "original message");
    let id = result["event_id"].as_str().unwrap().to_owned();
    let event_path = store.event_path(&store.published(&id).unwrap().event).unwrap();
    let original = store.wire_event(&id).unwrap();
    store.save_startup_checkpoint().unwrap();
    drop(store);
    fs::write(&event_path, br#"{"changed":"after-checkpoint"}"#).unwrap();
    let reopened = Store::open(dir.path()).unwrap();
    println!("open report: {}", reopened.open_report);
    let wire = reopened.wire_event(&id);
    println!("original digest={} returned={wire:?}",original["receipt"]["event_sha256"]);
    assert_eq!(wire.unwrap_err().code, "corrupt_event", "a wire response must not return event bytes inconsistent with the receipt digest");
}
