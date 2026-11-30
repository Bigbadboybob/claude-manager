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
fn post(s: &mut Store, p: &Person, target: Value, key: &str, people: &[Person]) -> Value {
    let mut q = target;
    q["body"] = json!(key);
    q["request_id"] = json!(key);
    q["name"] = json!(format!("{} builder", p.name));
    s.send(&p.id, &p.session_uid, "agent", &q, people).unwrap()
}

#[test]
fn channel_wake_guardrail_defaults_and_daily_reminder() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let a = person(&s, "a");
    let b = person(&s, "b");
    let people = vec![a.clone(), b.clone()];
    s.enroll_participants(&people).unwrap();
    post(&mut s, &a, json!({"channel":"general"}), "ordinary-new", &people);
    assert!(s.wake_intents_for_session("b").is_empty());
    s.channel_action(&b.id, &json!({"action":"join","path":"general","request_id":"join-b"}), &people).unwrap();
    post(&mut s, &a, json!({"channel":"general"}), "ordinary-joined", &people);
    assert!(s.wake_intents_for_session("b").is_empty());
    post(&mut s, &a, json!({"channel":"general","mentions":[b.id]}), "mention", &people);
    post(&mut s, &a, json!({"channel":"general","mention_here":true}), "here", &people);
    post(&mut s, &a, json!({"dm":b.id}), "dm", &people);
    assert_eq!(s.wake_intents_for_session("b").len(), 3);
    s.mark_read(&b.id, &json!({"channel":"general"}), &people).unwrap();
    s.mark_read(&b.id, &json!({"dm":a.id}), &people).unwrap();
    s.follow(&b.id, &json!({"action":"set","scope":{"channel":"general"},"request_id":"quiet"}), &people).unwrap();
    post(&mut s, &a, json!({"channel":"general"}), "ordinary-followed", &people);
    assert!(s.wake_intents_for_session("b").is_empty());
    post(&mut s, &a, json!({"channel":"general","mentions":[b.id]}), "mention-followed", &people);
    assert_eq!(s.wake_intents_for_session("b").len(), 1);
    let unconfirmed = json!({"action":"set","scope":{"channel":"general"},"wake":true,"expected_revision":1,"request_id":"loud"});
    assert_eq!(s.follow(&b.id, &unconfirmed, &people).unwrap_err().code, "confirmation_required");
    let mut wildcard = unconfirmed.clone();
    wildcard["scope"] = json!({"channel":"*"});
    assert_eq!(s.follow(&b.id, &wildcard, &people).unwrap_err().code, "confirmation_required");
    let mut confirmed = unconfirmed.clone();
    confirmed["confirm"] = json!(true);
    confirmed["reason"] = json!("incident triage");
    s.follow(&b.id, &confirmed, &people).unwrap();
    let monitor = json!({"scope":{"channel":"general"},"mode":"continuous","request_id":"monitor"});
    assert_eq!(s.register_monitor(&b.id, &monitor, &people).unwrap_err().code, "confirmation_required");
    assert!(s.register_monitor(&b.id, &json!({"scope":{"channel":"general"},"mode":"once","request_id":"one-answer"}), &people).is_ok());
    assert!(s.register_monitor(&b.id, &json!({"scope":{"dm":a.id},"mode":"continuous","request_id":"dm-monitor"}), &people).is_ok());
    let mut monitor_confirmed = monitor;
    monitor_confirmed["confirm"] = json!(true);
    monitor_confirmed["reason"] = json!("tracking incident");
    let m = s.register_monitor(&b.id, &monitor_confirmed, &people).unwrap();
    assert_eq!(m["reason"], "tracking incident");
    s.remind_channel_wakes(tmp.path(), "b", 100_000).unwrap();
    let notice = crate::notifications::snapshot(tmp.path(), "b").unwrap().0;
    assert_eq!(notice.len(), 1);
    let text = notice[0]["text"].as_str().unwrap();
    assert!(text.contains("incident triage") && text.contains("tracking incident") && text.contains("chat_follow") && text.contains("chat_monitors"));
    s.remind_channel_wakes(tmp.path(), "b", 186_399).unwrap();
    assert_eq!(crate::notifications::snapshot(tmp.path(), "b").unwrap().0.len(), 1);
    drop(s);
    let mut s = Store::open(tmp.path()).unwrap();
    s.remind_channel_wakes(tmp.path(), "b", 186_400).unwrap();
    assert_eq!(crate::notifications::snapshot(tmp.path(), "b").unwrap().0.len(), 2);
    let mut personal = s.personal_state(&b.id);
    personal.preferences.rules.clear();
    let saved = personal.monitors.get_mut(m["id"].as_str().unwrap()).unwrap();
    saved.task_subscription = Some("scheduler-owned".into());
    s.save_personal(personal).unwrap();
    s.remind_channel_wakes(tmp.path(), "b", 300_000).unwrap();
    s.remind_channel_wakes(tmp.path(), "owner", 300_000).unwrap();
    assert_eq!(crate::notifications::snapshot(tmp.path(), "b").unwrap().0.len(), 2);
    assert!(crate::notifications::snapshot(tmp.path(), "owner").unwrap().0.is_empty());
}

#[test]
fn monitor_badges_skip_unrelated_unread_backlog() {
    use super::watches::MONITOR_COUNT_VISITS;
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let a = person(&s, "a");
    let b = person(&s, "b");
    let people = vec![a.clone(), b.clone()];
    for i in 0..40 {
        post(&mut s, &a, json!({"dm":b.id}), &format!("backlog-{i}"), &people);
    }
    let m = s.register_monitor(&b.id, &json!({"scope":{"channel":"general"},"mode":"continuous","confirm":true,"reason":"test coverage","request_id":"watch"}), &people).unwrap();
    assert_eq!(m["unacknowledged"], 0);
    MONITOR_COUNT_VISITS.with(|n| n.set(0));
    assert_eq!(s.monitor_status(&b.id)["unacknowledged"], 0);
    let visited = MONITOR_COUNT_VISITS.with(|n| n.get());
    assert!(visited < 5, "empty monitor interval scanned {visited} unrelated messages");

    post(&mut s, &a, json!({"channel":"general"}), "watched", &people);
    MONITOR_COUNT_VISITS.with(|n| n.set(0));
    assert_eq!(s.monitor_status(&b.id)["unacknowledged"], 1);
    let visited = MONITOR_COUNT_VISITS.with(|n| n.get());
    assert!(visited < 5, "one-hit monitor scanned {visited} unrelated messages");
    s.mark_read(&b.id, &json!({"channel":"general"}), &people).unwrap();
    assert_eq!(s.monitor_status(&b.id)["unacknowledged"], 0);
}

#[test]
fn monitor_status_counts_receipts_without_delivery_reads() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let a = person(&s, "a");
    let b = person(&s, "b");
    let people = vec![a.clone(), b.clone()];
    s.enroll_participants(&people).unwrap();
    assert_eq!(s.monitor_status(&b.id), json!({
        "active":0,"unacknowledged":0,"badges":0,"recently_expired":[]
    }));
    let mut monitors = BTreeMap::new();
    for (key, mode, notify) in [
        ("wake", "continuous", "wake"),
        ("badge", "continuous", "badge"),
        ("silent", "continuous", "none"),
        ("once", "once", "wake"),
        ("cancel", "continuous", "wake"),
        ("dismiss", "continuous", "badge"),
        ("expire", "continuous", "wake"),
    ] {
        let mut p = json!({"scope":{"dm":a.id},"mode":mode,"notify":notify,"request_id":key});
        if key == "expire" {
            p["expires_in"] = json!("1m");
        }
        monitors.insert(key, s.register_monitor(&b.id, &p, &people).unwrap());
    }
    let first = post(&mut s, &a, json!({"dm":b.id}), "first", &people);
    post(&mut s, &a, json!({"dm":b.id}), "second", &people);
    for action in ["cancel", "dismiss"] {
        s.monitors(&b.id, &json!({
            "action":action,"monitor_id":monitors[action]["id"],
            "request_id":format!("{action}-now")
        })).unwrap();
    }
    s.advance_monitors_at(Utc::now() + chrono::Duration::minutes(2)).unwrap();

    // A real retained receipt must remain visible to explicit monitor reads.
    let wake_id = monitors["wake"]["id"].as_str().unwrap();
    let queue = s.root.join("_delivery").join(format!("{}.json", hash(b.session_uid.as_bytes())));
    atomic_replace(&queue, &json!({"last_attempt":0,"batches":[{
        "wake_id":"retained","ids":[format!("monitor:{wake_id}:{}", first["event_id"].as_str().unwrap())],
        "status":"confirmed","released":true
    }]})).unwrap();
    let check = |s: &Store, unread: u64, badges: u64| {
        let before = super::super::delivery::queue_load_count();
        let status = s.monitor_status(&b.id);
        assert_eq!(super::super::delivery::queue_load_count(), before,
            "aggregate chat decoration must perform zero delivery queue loads");
        assert_eq!(status["active"], 3);
        assert_eq!(status["unacknowledged"], unread);
        assert_eq!(status["badges"], badges);
        assert_eq!(status["recently_expired"][0]["id"], monitors["expire"]["id"]);
    };
    check(&s, 11, 9);
    let before = super::super::delivery::queue_load_count();
    let listing = s.monitors(&b.id, &json!({"action":"list"})).unwrap();
    assert_eq!(super::super::delivery::queue_load_count() - before, 6);
    let rich = listing["items"].as_array().unwrap().iter()
        .find(|m| m["id"] == wake_id).unwrap();
    assert_eq!(rich["delivery"], json!({"confirmed":1}));
    assert_eq!(rich["unacknowledged"], 2);

    // A result receipt affects one watch, whereas a read receipt affects all
    // matching watches. Overlap must not decrement the same hit twice.
    let page = s.monitors(&b.id, &json!({
        "action":"get","monitor_id":wake_id,"limit":1,"unacknowledged_only":true
    })).unwrap();
    s.monitors(&b.id, &json!({"action":"ack","monitor_id":wake_id,
        "receipt":page["receipt"],"request_id":"ack-first"})).unwrap();
    check(&s, 10, 8);
    s.acknowledge(&b.id, &json!({"actor":b.id,"space_id":s.space_id,
        "ids":[first["event_id"]]})).unwrap();
    check(&s, 5, 4);
    s.mark_read(&b.id, &json!({"all":true}), &people).unwrap();
    check(&s, 0, 0);
}

#[test]
fn monitor_status_recent_expiries_keep_order_limit_and_horizon() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let m = s.register_monitor("owner", &json!({
        "scope":{"channel":"general"},"mode":"continuous","confirm":true,"reason":"test coverage","request_id":"template"
    }), &[]).unwrap();
    let mut state = s.personal_state("owner");
    let template = state.monitors.remove(m["id"].as_str().unwrap()).unwrap();
    let now = Utc::now();
    for hours in 1..=7 {
        let mut expired = template.clone();
        expired.id = format!("expired-{hours}");
        expired.state = "expired".into();
        expired.expires_at = Some((now - chrono::Duration::hours(hours)).to_rfc3339());
        state.monitors.insert(expired.id.clone(), expired);
    }
    for (id, status, expiry) in [
        ("old", "expired", Some((now - chrono::Duration::hours(25)).to_rfc3339())),
        ("invalid", "expired", Some("invalid".into())),
        ("missing", "expired", None),
        ("dismissed", "dismissed", Some(now.to_rfc3339())),
    ] {
        let mut monitor = template.clone();
        monitor.id = id.into();
        monitor.state = status.into();
        monitor.expires_at = expiry;
        state.monitors.insert(id.into(), monitor);
    }
    s.save_personal(state).unwrap();
    let status = s.monitor_status("owner");
    assert_eq!(status["active"], 0);
    assert_eq!(status["unacknowledged"], 0);
    assert_eq!(status["badges"], 0);
    let expired = status["recently_expired"].as_array().unwrap();
    assert_eq!(expired.len(), 5);
    for (i, entry) in expired.iter().enumerate() {
        assert_eq!(entry["id"], format!("expired-{}", i + 1));
        assert_eq!(entry["mode"], "continuous");
        assert_eq!(entry["scope"], m["scope"]);
        assert_eq!(entry["expired_at"], (now - chrono::Duration::hours(i as i64 + 1)).to_rfc3339());
    }
}

#[test]
fn messaging_monitors_first_contact_privacy_restart_and_receipt_boundary() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let a = person(&s, "a");
    let b = person(&s, "b");
    let c = person(&s, "c");
    let people = vec![a.clone(), b.clone(), c.clone()];
    let before = s.position_token(s.position);
    let one = post(&mut s, &a, json!({"dm":b.id}), "one", &people);
    let p = json!({"scope":{"dm":a.id},"mode":"continuous","after":before,"request_id":"register"});
    let m = s.register_monitor(&b.id, &p, &people).unwrap();
    assert_eq!(m["hits"], 1);
    assert_eq!(
        s.register_monitor(&b.id, &p, &people).unwrap()["id"],
        m["id"]
    );
    assert_eq!(
        s.monitors(&c.id, &json!({"action":"get","monitor_id":m["id"]}))
            .unwrap_err()
            .code,
        "not_found"
    );
    assert!(s.register_monitor(&c.id,&json!({"scope":{"conversation":one["event"]["conversation_id"]},"request_id":"private"}),&people).is_err());
    post(&mut s, &a, json!({"dm":b.id}), "two", &people);
    let q = json!({"action":"get","monitor_id":m["id"],"limit":1,"unacknowledged_only":true});
    let first = s.monitors(&b.id, &q).unwrap();
    assert!(!first["next_cursor"].is_null());
    let mut invalid_page = q.clone();
    invalid_page["cursor"] = first["next_cursor"].clone();
    invalid_page["cursor"]["last_position"] = json!(0);
    assert_eq!(
        s.monitors(&b.id, &invalid_page).unwrap_err().code,
        "invalid_cursor"
    );
    invalid_page = q.clone();
    invalid_page["cursor"] = first["next_cursor"].clone();
    invalid_page["unacknowledged_only"] = json!(false);
    assert_eq!(
        s.monitors(&b.id, &invalid_page).unwrap_err().code,
        "invalid_cursor"
    );
    post(&mut s, &a, json!({"dm":b.id}), "three", &people);
    let mut forged = first["receipt"].clone();
    forged["through"] = json!(s.position);
    assert!(s
        .monitors(
            &b.id,
            &json!({"action":"ack","monitor_id":m["id"],"receipt":forged,"request_id":"forged"})
        )
        .is_err());
    s.monitors(&b.id,&json!({"action":"ack","monitor_id":m["id"],"receipt":first["receipt"],"request_id":"ack1"})).unwrap();
    let mut next = q.clone();
    next["cursor"] = first["next_cursor"].clone();
    let second = s.monitors(&b.id, &next).unwrap();
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    s.monitors(&b.id,&json!({"action":"ack","monitor_id":m["id"],"receipt":second["receipt"],"request_id":"ack2"})).unwrap();
    assert_eq!(s.dms(&b.id, true).unwrap()["items"][0]["unread"], 3);
    drop(s);
    let mut s = Store::open(tmp.path()).unwrap();
    let result = s.monitors(&b.id, &q).unwrap();
    assert_eq!(result["monitor"]["unacknowledged"], 1);
    assert_eq!(result["items"][0]["preview"], "three");
}
#[test]
fn messaging_monitors_once_descendants_threads_expiry_and_tombstones() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let a = person(&s, "a");
    let people = vec![a.clone()];
    s.create_channel(
        "owner",
        &json!({"action":"create","path":"work/sub","request_id":"channel"}),
    )
    .unwrap();
    let m = s
        .register_monitor(
            "owner",
            &json!({"scope":{"channel":"work","include_children":true},"request_id":"once"}),
            &people,
        )
        .unwrap();
    s.channel_action(&a.id, &json!({"action":"join","path":"work/sub","request_id":"join"}), &people).unwrap();
    let root = post(&mut s, &a, json!({"channel":"work/sub"}), "root", &people);
    let thread=s.register_monitor("owner",&json!({"scope":{"thread":root["event_id"]},"mode":"continuous","expires_in":"10m","request_id":"thread"}),&people).unwrap();
    post(
        &mut s,
        &a,
        json!({"channel":"work/sub","reply_to":root["event_id"]}),
        "reply",
        &people,
    );
    post(
        &mut s,
        &a,
        json!({"channel":"work/sub"}),
        "unrelated",
        &people,
    );
    let first = s
        .monitors("owner", &json!({"action":"get","monitor_id":m["id"]}))
        .unwrap();
    assert_eq!(first["monitor"]["hits"], 1);
    assert_eq!(first["monitor"]["state"], "matched");
    s.advance_monitors_at(Utc::now() + chrono::Duration::minutes(11))
        .unwrap();
    post(
        &mut s,
        &a,
        json!({"channel":"work/sub","reply_to":root["event_id"]}),
        "late",
        &people,
    );
    let hit = s
        .monitors("owner", &json!({"action":"get","monitor_id":thread["id"]}))
        .unwrap();
    assert_eq!(hit["monitor"]["hits"], 1);
    assert_eq!(hit["monitor"]["state"], "expired");
    let dismiss = json!({"action":"dismiss","monitor_id":thread["id"],"request_id":"dismiss"});
    s.monitors("owner", &dismiss).unwrap();
    drop(s);
    let mut s = Store::open(tmp.path()).unwrap();
    s.monitors("owner", &dismiss).unwrap();
    assert!(s
        .monitors("owner", &json!({"action":"get","monitor_id":thread["id"]}))
        .is_err());
}
#[test]
fn messaging_follows_are_quiet_by_default_start_now_and_hard_mute_monitors() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let a = person(&s, "a");
    let b = person(&s, "b");
    let people = vec![a.clone(), b.clone()];
    post(&mut s, &a, json!({"channel":"general"}), "old", &people);
    let follow = json!({"action":"set","scope":{"channel":"general"},"inbox":true,"wake":true,"confirm":true,"reason":"test coverage","request_id":"follow"});
    s.follow(&b.id, &follow, &people).unwrap();
    s.follow("owner", &follow, &people).unwrap();
    post(&mut s, &a, json!({"channel":"general"}), "new", &people);
    assert_eq!(
        s.read("owner", &json!({"inbox":true}), &people).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(s.wake_intents().get("owner").is_none());
    assert_eq!(
        s.follow("owner", &json!({"scope":{"channel":"general"}}), &people)
            .unwrap()["effective"]["wake"],
        false
    );
    assert_eq!(s.wake_intents()["b"].len(), 1);
    let m = s
        .register_monitor(
            &b.id,
            &json!({"scope":{"channel":"general"},"request_id":"watch"}),
            &people,
        )
        .unwrap();
    let dnd = json!({"action":"set","dnd":true,"expected_revision":1,"request_id":"dnd"});
    s.follow(&b.id, &dnd, &people).unwrap();
    post(&mut s, &a, json!({"channel":"general"}), "muted", &people);
    assert!(s.wake_intents()["b"].is_empty());
    assert_eq!(
        s.monitors(&b.id, &json!({"action":"get","monitor_id":m["id"]}))
            .unwrap()["monitor"]["hits"],
        1
    );
    let conflict = s
        .follow(
            &b.id,
            &json!({"action":"set","dnd":false,"expected_revision":1,"request_id":"stale"}),
            &people,
        )
        .unwrap();
    assert_eq!(conflict["status"], "conflict");
    drop(s);
    let mut s = Store::open(tmp.path()).unwrap();
    assert_eq!(s.follow(&b.id, &json!({}), &people).unwrap()["dnd"], true);
}
#[test]
fn messaging_monitor_scope_validation_limits_and_cancel_all() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    assert!(s
        .register_monitor(
            "owner",
            &json!({"scope":{"channel":12},"request_id":"bad"}),
            &[]
        )
        .is_err());
    for n in 0..64 {
        s.register_monitor(
            "owner",
            &json!({"scope":{"dms":true},"request_id":format!("m{n}")}),
            &[],
        )
        .unwrap();
    }
    assert_eq!(
        s.register_monitor(
            "owner",
            &json!({"scope":{"dms":true},"request_id":"overflow"}),
            &[]
        )
        .unwrap_err()
        .code,
        "monitor_limit"
    );
    assert_eq!(
        s.monitors(
            "owner",
            &json!({"action":"cancel_all","request_id":"cancel"})
        )
        .unwrap()["cancelled"],
        64
    );
    s.register_monitor(
        "owner",
        &json!({"scope":{"dms":true},"request_id":"again"}),
        &[],
    )
    .unwrap();
}
#[test]
fn messaging_first_dm_monitor_and_owner_bell_claim_survive_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let a = person(&s, "a");
    let b = person(&s, "b");
    let people = vec![a.clone(), b.clone()];
    let m = s
        .register_monitor(
            &b.id,
            &json!({"scope":{"dm":a.id},"request_id":"first"}),
            &people,
        )
        .unwrap();
    assert!(s.conversations.is_empty());
    post(&mut s, &a, json!({"dm":b.id}), "first contact", &people);
    assert_eq!(
        s.monitors(&b.id, &json!({"action":"get","monitor_id":m["id"]}))
            .unwrap()["monitor"]["hits"],
        1
    );
    post(&mut s, &a, json!({"dm":"owner"}), "owner old", &people);
    assert_eq!(s.attention("owner", true).unwrap()["ring"], false);
    s.follow(
        "owner",
        &json!({"action":"set","bell":true,"request_id":"bell"}),
        &people,
    )
    .unwrap();
    assert_eq!(s.attention("owner", true).unwrap()["ring"], false);
    post(&mut s, &a, json!({"dm":"owner"}), "owner new", &people);
    assert_eq!(s.attention("owner", true).unwrap()["ring"], true);
    drop(s);
    let mut s = Store::open(tmp.path()).unwrap();
    assert_eq!(s.attention("owner", true).unwrap()["ring"], false);
    assert_eq!(s.attention("owner", false).unwrap()["unread"], 2);
}

#[test]
fn messaging_group_dms_are_canonical_private_and_survive_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let a = person(&s, "a"); let b = person(&s, "b"); let c = person(&s, "c"); let outsider = person(&s, "outsider");
    let people = vec![a.clone(), b.clone(), c.clone(), outsider.clone()];
    assert!(s.read(&a.id, &json!({"dm":[b.id,c.id]}), &people).unwrap()["items"].as_array().unwrap().is_empty());
    assert!(s.dms(&a.id,false).unwrap()["items"].as_array().unwrap().is_empty());
    let first = post(&mut s,&a,json!({"dm":[c.id,b.id]}),"group first",&people);
    let cid = first["event"]["conversation_id"].clone();
    let retry = post(&mut s,&a,json!({"dm":[c.id,b.id]}),"group first",&people);
    assert_eq!(first["event"]["id"],retry["event"]["id"]);
    let reply = post(&mut s,&b,json!({"dm":[a.id,c.id]}),"group reply",&people);
    assert_eq!(reply["event"]["conversation_id"],cid);
    assert_eq!(s.dms(&c.id,true).unwrap()["items"][0]["unread"],2);
    let listing=s.dms_page(&a.id,&json!({"peer":c.id})).unwrap();
    assert_eq!(listing["items"][0]["members"].as_array().unwrap().len(),3);
    assert_eq!(listing["items"][0]["peer"],Value::Null);
    assert!(s.dms(&outsider.id,false).unwrap()["items"].as_array().unwrap().is_empty());
    assert!(s.read(&outsider.id,&json!({"conversation":cid}),&people).is_err());
    assert!(s.read("owner",&json!({"conversation":cid}),&people).is_err());
    assert!(s.send(&outsider.id,"outsider","agent",&json!({"conversation":cid,"body":"intrude","request_id":"intrude","name":"Other"}),&people).is_err());
    assert!(s.send(&a.id,"a","agent",&json!({"conversation":cid,"body":"mention","request_id":"mention","mentions":[outsider.id]}),&people).is_err());
    let pair=post(&mut s,&a,json!({"dm":b.id}),"pair only",&people);
    assert_ne!(cid,pair["event"]["conversation_id"]);
    let wakes=s.wake_intents();
    for uid in ["b","c"] { assert!(wakes[uid].iter().any(|w| w.event_id == first["event"]["id"].as_str().unwrap())); }
    assert!(!wakes.contains_key("outsider"));
    drop(s);
    let mut restored=Store::open(tmp.path()).unwrap();
    assert!(restored.degraded.is_none(),"{:?}",restored.degraded);
    assert_eq!(restored.read(&c.id,&json!({"conversation":cid}),&people).unwrap()["items"].as_array().unwrap().len(),2);
    for target in [json!([]),json!([a.id]),json!([b.id,b.id]),json!([b.id,42]),json!(["missing"])] {
        assert!(restored.send(&a.id,"a","agent",&json!({"dm":target,"body":"invalid","request_id":"invalid"}),&people).is_err());
    }
}

#[test]
fn messaging_group_monitors_and_mutes_do_not_spill_into_other_dms() {
    let tmp=tempfile::tempdir().unwrap(); let mut s=Store::open(tmp.path()).unwrap();
    let a=person(&s,"a");let b=person(&s,"b");let c=person(&s,"c");
    let people=vec![a.clone(),b.clone(),c.clone()];
    let first=post(&mut s,&a,json!({"dm":[b.id,c.id]}),"start",&people);
    let cid=first["event"]["conversation_id"].clone();
    let group=s.register_monitor(&b.id,&json!({"scope":{"conversation":cid},"mode":"continuous","request_id":"group-watch"}),&people).unwrap();
    let pair=s.register_monitor(&b.id,&json!({"scope":{"dm":a.id},"mode":"continuous","request_id":"pair-watch"}),&people).unwrap();
    let all=s.register_monitor(&b.id,&json!({"scope":{"dms":true},"mode":"continuous","request_id":"all-watch"}),&people).unwrap();
    post(&mut s,&a,json!({"dm":b.id}),"pair",&people);
    post(&mut s,&c,json!({"conversation":cid}),"group",&people);
    for (monitor,count) in [(&group,1),(&pair,1),(&all,2)] {
        assert_eq!(s.monitors(&b.id,&json!({"action":"get","monitor_id":monitor["id"]})).unwrap()["monitor"]["hits"],count);
    }
    s.follow(&b.id,&json!({"action":"set","scope":{"conversation":cid},"muted":true,"request_id":"mute"}),&people).unwrap();
    let group_msg=post(&mut s,&c,json!({"conversation":cid}),"muted group",&people);
    let pair_msg=post(&mut s,&a,json!({"dm":b.id}),"unmuted pair",&people);
    let wakes=s.wake_intents();
    assert!(!wakes["b"].iter().any(|w| w.event_id == group_msg["event"]["id"].as_str().unwrap()));
    assert!(wakes["b"].iter().any(|w| w.event_id == pair_msg["event"]["id"].as_str().unwrap()));
}

#[test]
fn owner_attention_splits_unread_dms_and_mentions_and_reading_clears_them() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let a = person(&s, "a");
    let people = vec![a.clone()];
    post(&mut s, &a, json!({"dm":"owner"}), "dm one", &people);
    post(&mut s, &a, json!({"dm":"owner"}), "dm two", &people);
    let mention = post(&mut s, &a, json!({"channel":"general","mentions":["owner"]}), "mention", &people);
    let mut here = json!({"channel":"general","mention_here":true});
    here["body"] = json!("here");
    here["request_id"] = json!("here");
    s.send(&a.id, "a", "agent", &here, &people).unwrap();
    post(&mut s, &a, json!({"channel":"general"}), "plain", &people);
    let att = s.attention("owner", false).unwrap();
    assert_eq!((att["dms"].as_u64(), att["mentions"].as_u64()), (Some(2), Some(2)), "{att}");
    // Reading the mention clears it from the count.
    s.acknowledge("owner", &json!({"actor":"owner","space_id":s.space_id,"ids":[mention["event_id"]]})).unwrap();
    assert_eq!(s.attention("owner", false).unwrap()["mentions"], 1);
    // Agents get nothing.
    assert!(s.attention(&a.id, false).unwrap().is_null());
}

/// A thread-scoped watch makes its own conversation a sync interest and no
/// other. The lookup is indexed: this runs on every sync-loop pass under the
/// store slot, and the old per-channel scan of every event starved messaging
/// RPCs on cm-sessions (2026-10-12).
#[test]
fn thread_watch_interest_is_its_own_conversation_only() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let a = person(&s, "a");
    let people = vec![a.clone()];
    for path in ["alpha", "beta"] {
        s.create_channel("owner", &json!({"action":"create","path":path,"request_id":path}))
            .unwrap();
        s.channel_action(&a.id, &json!({"action":"join","path":path,"request_id":format!("j-{path}")}), &people)
            .unwrap();
    }
    let root = post(&mut s, &a, json!({"channel":"alpha"}), "root", &people);
    post(&mut s, &a, json!({"channel":"beta"}), "other", &people);
    s.register_monitor(
        "owner",
        &json!({"scope":{"thread":root["event_id"]},"mode":"continuous","expires_in":"10m","request_id":"t"}),
        &people,
    )
    .unwrap();
    let interests = s.local_transport_interests();
    assert_eq!(
        interests,
        BTreeSet::from([s.channels["alpha"].clone()]),
        "only the thread's conversation"
    );
}

/// DM rows name every member, including agents that have since left the
/// people directory (which lists only present participants): the board
/// showed a departed peer's raw uid as the DM label (2026-10-13).
#[test]
fn dm_rows_carry_member_names_including_departed_agents() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let a = person(&s, "a");
    post(&mut s, &a, json!({"dm":"owner"}), "hello", &[a.clone()]);
    // The agent departs: nothing below passes a people list.
    let page = s.dms_page("owner", &json!({})).unwrap();
    let row = &page["items"][0];
    assert_eq!(row["member_names"][&a.id], "a-builder", "{row}");
    assert_eq!(row["member_names"]["owner"], "Owner");
    assert_eq!(row["peer"], json!(a.id), "existing fields unchanged");
}

/// A DM by NAME to a closed session is refused when a live session carries
/// that name plus a suffix (a replaced lead), and names the live one; the
/// closed participant stays reachable by ID, and a closed name with no live
/// successor still resolves (Owner 2026-11-08: "PP-Lead" went to a closed
/// session while "PP-Lead-6ef" was live).
#[test]
fn dm_by_name_refuses_closed_session_with_live_successor() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let old = person(&s, "old");
    let new = person(&s, "new");
    let lone = person(&s, "lone");
    let me = person(&s, "me");
    let send = |s: &mut Store, from: &Person, name: &str, target: Value, key: &str, people: &[Person]| {
        let mut q = target;
        q["body"] = json!(key);
        q["request_id"] = json!(key);
        q["name"] = json!(name);
        s.send(&from.id, &from.session_uid, "agent", &q, people)
    };
    send(&mut s, &old, "PP-Lead", json!({"dm":"owner"}), "o1", &[old.clone()]).unwrap();
    send(&mut s, &new, "PP-Lead-6ef", json!({"dm":"owner"}), "n1", &[new.clone()]).unwrap();
    send(&mut s, &lone, "Solo-Lead", json!({"dm":"owner"}), "l1", &[lone.clone()]).unwrap();
    // `old` and `lone` have exited: only `new` and `me` are present.
    let live = vec![new.clone(), me.clone()];
    let e = send(&mut s, &me, "Me", json!({"dm":"PP-Lead"}), "m1", &live).unwrap_err();
    assert_eq!(e.code, "not_found", "{e:?}");
    assert!(e.message.contains("PP-Lead-6ef") && e.message.contains("closed"), "{e:?}");
    // The live successor by name, and the closed one by explicit ID, both work.
    send(&mut s, &me, "Me", json!({"dm":"PP-Lead-6ef"}), "m2", &live).unwrap();
    send(&mut s, &me, "Me", json!({"dm":old.id.clone()}), "m3", &live).unwrap();
    // A closed name with no live successor keeps resolving as before.
    send(&mut s, &me, "Me", json!({"dm":"Solo-Lead"}), "m4", &live).unwrap();
}
