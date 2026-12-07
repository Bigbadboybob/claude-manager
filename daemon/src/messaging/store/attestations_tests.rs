use super::*;

fn pending_attestation(s: &mut Store, key: &str) -> Value {
    let participant = format!("agent:{}:{key}", s.daemon_id);
    let name = s.allocate(&participant, "Pending Person", key).unwrap();
    let mut identity = serde_json::to_value(name).unwrap();
    identity["participant_id"] = json!(participant);
    s.event(
        "identity.update",
        None,
        "Pending identity",
        json!({"identity":identity}),
        "system",
        "System",
        "system",
        &format!("att-{key}"),
        "",
    )
    .unwrap()
}

fn reference_attestation(s: &mut Store, raw: &str, key: &str) {
    let cid = s.channels["general"].clone();
    let e = s
        .event(
            "message.create",
            Some(&cid),
            "Has attestation",
            json!({"identity_attestation":raw}),
            "owner",
            "Owner",
            "owner",
            key,
            "",
        )
        .unwrap();
    s.commit(e).unwrap();
}

#[test]
fn attestation_index_repairs_in_order_and_coalesces_duplicate_references() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let first = pending_attestation(&mut s, "first");
    let second = pending_attestation(&mut s, "second");
    reference_attestation(&mut s, &first.to_string(), "ref-first");
    reference_attestation(&mut s, &first.to_string(), "ref-first-again");
    reference_attestation(&mut s, &second.to_string(), "ref-second");
    assert_eq!(s.attestations.pending.len(), 3);
    let before = s.position;
    s.repair_attestations().unwrap();
    assert_eq!(s.position, before + 2);
    assert!(s.attestations.pending.is_empty());
    assert!(
        s.published(strv(&first, "id")).unwrap().position
            < s.published(strv(&second, "id")).unwrap().position
    );
    s.repair_attestations().unwrap();
    assert_eq!(s.position, before + 2);
    reference_attestation(&mut s, &first.to_string(), "ref-after-publication");
    assert!(s.attestations.pending.is_empty());
    let after_reference = s.position;
    s.repair_attestations().unwrap();
    assert_eq!(s.position, after_reference);
}

#[test]
fn malformed_attestation_prevents_all_repairs_as_before() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let pending = pending_attestation(&mut s, "valid");
    reference_attestation(&mut s, &pending.to_string(), "ref-valid");
    reference_attestation(&mut s, "{invalid", "ref-invalid");
    let before = s.position;
    let error = s.repair_attestations().unwrap_err();
    let original_error = serde_json::from_str::<Value>("{invalid").unwrap_err();
    assert_eq!(
        (error.code.as_str(), error.message.as_str()),
        ("invalid_record", original_error.to_string().as_str())
    );
    assert_eq!(s.position, before);
    assert!(!s.has_event(strv(&pending, "id")));
}

#[test]
fn checkpoint_restore_rebuilds_pending_attestations() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let pending = pending_attestation(&mut s, "checkpoint");
    reference_attestation(&mut s, &pending.to_string(), "ref-checkpoint");
    assert!(!s.has_event(strv(&pending, "id")));
    s.save_startup_checkpoint().unwrap();
    drop(s);
    let s = Store::open(tmp.path()).unwrap();
    assert!(
        s.open_report.contains("checkpoint=hit"),
        "{}",
        s.open_report
    );
    assert!(
        s.has_event(strv(&pending, "id")),
        "startup must repair the pending attestation"
    );
    assert!(s.attestations.pending.is_empty());
}

#[test]
fn journal_replay_rebuilds_pending_attestations() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let pending = pending_attestation(&mut s, "replay");
    reference_attestation(&mut s, &pending.to_string(), "ref-replay");
    drop(s);
    let s = Store::open(tmp.path()).unwrap();
    assert!(s.has_event(strv(&pending, "id")));
    assert!(s.attestations.pending.is_empty());
}

#[test]
fn identity_publication_compares_the_complete_claim_and_survives_checkpoint() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let actor = s.participant_id("identity-test");
    let sent = s.send(&actor, "identity-test", "agent", &json!({"channel":"general","name":"Index Test","body":"Hello","request_id":"identity"}), &[]).unwrap();
    let event = sent["event"].clone();
    assert_eq!(s.send_response(&event)["name_publication"], "published");
    let mut changed = event.clone();
    changed["data"]["identity_claim"]["name"] = json!("Different");
    assert_eq!(s.send_response(&changed)["name_publication"], "pending");
    changed["data"]["identity_claim"]
        .as_object_mut()
        .unwrap()
        .remove("revision_id");
    assert_eq!(s.send_response(&changed)["name_publication"], "pending");
    s.save_startup_checkpoint().unwrap();
    drop(s);
    let s = Store::open(tmp.path()).unwrap();
    assert!(s.open_report.contains("checkpoint=hit"));
    assert_eq!(s.send_response(&event)["name_publication"], "published");
    assert_eq!(s.send_response(&changed)["name_publication"], "pending");
}

#[test]
fn indexed_reply_parent_must_be_a_message_in_the_same_conversation() {
    let tmp = tempfile::tempdir().unwrap();
    let mut s = Store::open(tmp.path()).unwrap();
    let root = s
        .send(
            "owner",
            "",
            "owner",
            &json!({"channel":"general","body":"root","request_id":"root"}),
            &[],
        )
        .unwrap();
    let bad = s.send("owner", "", "owner", &json!({"channel":"cm-general","body":"wrong conversation","reply_to":root["event_id"],"request_id":"wrong"}), &[]).unwrap_err();
    assert_eq!(bad.code, "not_found");
    let reply = s.send("owner", "", "owner", &json!({"channel":"general","body":"reply","reply_to":root["event_id"],"request_id":"reply"}), &[]).unwrap();
    let nested = s.send("owner", "", "owner", &json!({"channel":"general","body":"nested","reply_to":reply["event_id"],"request_id":"nested"}), &[]).unwrap();
    assert_eq!(nested["event"]["data"]["thread_root"], root["event_id"]);
}
