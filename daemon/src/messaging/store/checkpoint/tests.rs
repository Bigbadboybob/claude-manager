use super::*;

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
    let template = store.events.last().unwrap().event.clone();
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
