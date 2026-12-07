use super::*;

fn send(store: &mut Store, key: &str) -> Value {
    store
        .send(
            "owner",
            "",
            "owner",
            &json!({"channel":"general","body":key,"request_id":key}),
            &[],
        )
        .unwrap()
}

#[test]
fn send_repairs_affected_projection_and_sweep_repairs_unrelated_files() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = Store::open(tmp.path()).unwrap();
    send(&mut store, "initial");
    let channel = store.root.join("channels/general/CHANNEL.json");
    let protocol = store.root.join("PROTOCOL.md");
    fs::remove_file(&channel).unwrap();
    fs::remove_file(&protocol).unwrap();
    assert!(send(&mut store, "targeted")["projection_status"].is_null());
    assert!(channel.is_file());
    assert!(
        !protocol.exists(),
        "unrelated repair is deferred to the sweep"
    );
    let handle = Arc::new(Mutex::new(Some(store)));
    let health = super::super::super::health::Health::default();
    assert!(Sweep::default().tick(&Arc::downgrade(&handle), &health));
    assert!(protocol.is_file());
    assert!(health.snapshot(&Default::default())["projection_error"].is_null());
}

#[test]
fn affected_and_background_failures_are_reported_and_clear_on_repair() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = Store::open(tmp.path()).unwrap();
    let channel = store.root.join("channels/general/CHANNEL.json");
    fs::remove_file(&channel).unwrap();
    fs::create_dir(&channel).unwrap();
    let result = send(&mut store, "bad-projection");
    assert!(result["projection_status"].is_string());
    let handle = Arc::new(Mutex::new(Some(store)));
    let health = super::super::super::health::Health::default();
    let mut sweep = Sweep::default();
    assert!(sweep.tick(&Arc::downgrade(&handle), &health));
    let failed = health.snapshot(&Default::default());
    assert!(failed["projection_error"].is_string());
    assert_eq!(failed["state"], "degraded");
    fs::remove_dir(&channel).unwrap();
    assert!(sweep.tick(&Arc::downgrade(&handle), &health));
    let recovered = health.snapshot(&Default::default());
    assert!(recovered["projection_error"].is_null());
    assert_eq!(recovered["state"], "ok");
    assert!(channel.is_file());
}

#[test]
fn sweep_ignores_stale_channel_keys_and_stops_after_store_drops() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = Store::open(tmp.path()).unwrap();
    let original_id = store.channels["general"].clone();
    let stale = Key::Channel("general".into(), original_id);
    let channel = store.root.join("channels/general/CHANNEL.json");
    fs::write(&channel, b"sentinel").unwrap();
    store
        .channels
        .insert("general".into(), "replacement-id".into());
    store.project_key(&stale).unwrap();
    assert_eq!(fs::read(&channel).unwrap(), b"sentinel");
    let handle = Arc::new(Mutex::new(Some(store)));
    let weak = Arc::downgrade(&handle);
    drop(handle);
    let health = super::super::super::health::Health::default();
    assert!(!Sweep::default().tick(&weak, &health));
}

fn many_participants(store: &mut Store, count: usize) -> Vec<std::path::PathBuf> {
    (0..count)
        .map(|i| {
            let actor = format!("sweep-actor-{i:03}");
            let name = store
                .allocate(&actor, &format!("Sweep Person {i}"), &actor)
                .unwrap();
            store.names.insert(actor.clone(), name);
            store
                .root
                .join("participants")
                .join(format!("{}.json", hash(actor.as_bytes())))
        })
        .collect()
}

#[test]
fn sweep_tick_repairs_at_most_the_key_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = Store::open(tmp.path()).unwrap();
    let paths = many_participants(&mut store, 40);
    let handle = Arc::new(Mutex::new(Some(store)));
    let health = super::super::super::health::Health::default();
    let mut sweep = Sweep::default();
    let mut unlocked_between_keys = 0;
    assert!(sweep.tick_with(&Arc::downgrade(&handle), &health, || {
        assert!(
            handle.try_lock().is_ok(),
            "the store must be unlocked between keys"
        );
        unlocked_between_keys += 1;
    }));
    assert_eq!(unlocked_between_keys, KEYS_PER_TICK);
    let repaired = paths.iter().filter(|path| path.exists()).count();
    assert!(repaired > 0 && repaired < paths.len());
    assert!(repaired <= KEYS_PER_TICK);
    assert!(
        sweep.after.is_some(),
        "the next tick must continue the pass"
    );
}

#[test]
fn sweep_cursor_covers_all_keys_across_ticks_and_wraps() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = Store::open(tmp.path()).unwrap();
    let paths = many_participants(&mut store, 40);
    let handle = Arc::new(Mutex::new(Some(store)));
    let health = super::super::super::health::Health::default();
    let mut sweep = Sweep::default();
    for _ in 0..10 {
        assert!(sweep.tick(&Arc::downgrade(&handle), &health));
        if sweep.after.is_none() {
            break;
        }
    }
    assert!(sweep.after.is_none(), "the cursor must complete a pass");
    assert!(paths.iter().all(|path| path.is_file()));
    fs::remove_file(&paths[0]).unwrap();
    for _ in 0..10 {
        assert!(sweep.tick(&Arc::downgrade(&handle), &health));
        if paths[0].is_file() {
            break;
        }
    }
    assert!(paths[0].is_file(), "the next pass must wrap around");
}

#[test]
fn sweep_error_persists_until_a_complete_clean_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = Store::open(tmp.path()).unwrap();
    let paths = many_participants(&mut store, 40);
    fs::create_dir_all(paths[0].parent().unwrap()).unwrap();
    fs::create_dir(&paths[0]).unwrap();
    let handle = Arc::new(Mutex::new(Some(store)));
    let health = super::super::super::health::Health::default();
    let mut sweep = Sweep::default();
    assert!(sweep.tick(&Arc::downgrade(&handle), &health));
    assert!(health.snapshot(&Default::default())["projection_error"].is_string());
    fs::remove_dir(&paths[0]).unwrap();
    while sweep.after.is_some() {
        assert!(sweep.tick(&Arc::downgrade(&handle), &health));
        assert!(health.snapshot(&Default::default())["projection_error"].is_string());
    }
    loop {
        assert!(sweep.tick(&Arc::downgrade(&handle), &health));
        if sweep.after.is_none() {
            break;
        }
        assert!(health.snapshot(&Default::default())["projection_error"].is_string());
    }
    assert!(health.snapshot(&Default::default())["projection_error"].is_null());
}

#[test]
fn dm_send_repairs_its_conversation_and_participant() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = Store::open(tmp.path()).unwrap();
    let actor = store.participant_id("dm-actor");
    let person = Person {
        id: actor.clone(),
        name: "dm-actor".into(),
        session_uid: "dm-actor".into(),
        task: None,
        present: true,
        kind: "agent".into(),
        engine: None,
    };
    let people = vec![person];
    store.enroll_participants(&people).unwrap();
    let params = |key| json!({"dm":"owner", "name":"DM Actor", "body":key, "request_id":key});
    store
        .send(&actor, "dm-actor", "agent", &params("dm-first"), &people)
        .unwrap();
    let id = store.conversations.keys().next().unwrap().clone();
    let conversation = store.root.join("direct").join(id).join("CONVERSATION.json");
    let participant = store
        .root
        .join("participants")
        .join(format!("{}.json", hash(actor.as_bytes())));
    fs::remove_file(&conversation).unwrap();
    fs::remove_file(&participant).unwrap();
    let result = store
        .send(&actor, "dm-actor", "agent", &params("dm-second"), &people)
        .unwrap();
    assert!(result["projection_status"].is_null());
    assert!(conversation.is_file());
    assert!(participant.is_file());
    let expected_conversation = fs::read(&conversation).unwrap();
    let expected_participant = fs::read(&participant).unwrap();
    store.project().unwrap();
    assert_eq!(fs::read(conversation).unwrap(), expected_conversation);
    assert_eq!(fs::read(participant).unwrap(), expected_participant);
}

#[test]
fn pending_legacy_attestation_keeps_full_projection_repair() {
    let tmp = tempfile::tempdir().unwrap();
    let mut store = Store::open(tmp.path()).unwrap();
    let participant = store.participant_id("legacy");
    let name = store
        .allocate(&participant, "Legacy Name", "legacy")
        .unwrap();
    let mut identity = serde_json::to_value(name).unwrap();
    identity["participant_id"] = json!(participant);
    let attestation = store
        .event(
            "identity.update",
            None,
            "legacy identity",
            json!({"identity":identity}),
            "system",
            "System",
            "system",
            "legacy-att",
            "",
        )
        .unwrap();
    let cid = store.channels["general"].clone();
    let carrier = store
        .event(
            "message.create",
            Some(&cid),
            "carrier",
            json!({"identity_attestation":attestation.to_string()}),
            "owner",
            "Owner",
            "owner",
            "carrier",
            "",
        )
        .unwrap();
    store.commit(carrier).unwrap();
    assert_eq!(store.attestations.pending.len(), 1);
    let protocol = store.root.join("PROTOCOL.md");
    fs::remove_file(&protocol).unwrap();
    assert!(send(&mut store, "repair-legacy")["projection_status"].is_null());
    assert!(store.has_event(strv(&attestation, "id")));
    assert!(
        protocol.is_file(),
        "legacy repair must retain the full projection pass"
    );
}
