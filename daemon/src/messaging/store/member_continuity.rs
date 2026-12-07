//! API-authored member routes. Only daemon coordinator code publishes these;
//! no messaging RPC accepts a route map or a route revision from a participant.
use super::*;

pub(super) const ROUTES_EVENT: &str = "member.routes";

impl Store {
    pub(crate) fn member_continuity_enabled(&self) -> bool {
        self.member_routes["enabled"] == true
    }

    pub(crate) fn publish_member_routes(&mut self, projection: &Value) -> Result<()> {
        if !self.is_coordinator() {
            return Err(err("coordinator_required", "Only the coordinator publishes API member routes"));
        }
        Self::validate_member_projection(projection)?;
        let revision = projection["revision"].as_u64().unwrap();
        if self.member_routes["revision"].as_u64().is_some_and(|old| old >= revision) {
            if self.member_routes["revision"] == projection["revision"] && self.member_routes != *projection {
                return Err(err("identity_conflict", "Conflicting API member route revision"));
            }
            return Ok(());
        }
        let key = format!("api-member-routes:{revision}");
        self.publish(ROUTES_EVENT, None, "Member routes updated", projection.clone(),
            "system", "System", "system", &key, &hash(&serde_json::to_vec(projection)?))?;
        Ok(())
    }

    fn validate_member_projection(data: &Value) -> Result<()> {
        if data["revision"].as_u64().is_none() || !data["enabled"].is_boolean() {
            return Err(err("invalid_record", "Member routes need API revision and enabled flag"));
        }
        let records = data["members"].as_array().ok_or_else(|| err("invalid_record", "Member routes need a complete member array"))?;
        let mut ids = BTreeSet::new();
        let mut pids = BTreeSet::new();
        for record in records {
            let id = required(record, "id")?;
            if !ids.insert(id) || record["org_id"].as_str().is_none()
                || record["handle"].as_str().is_none()
                || !record["aliases"].is_array() || !record["main_history"].is_array()
                || !record["participants"].is_array() {
                return Err(err("invalid_record", "Invalid or duplicate member route"));
            }
            if let Some(pid) = record["pid"].as_str() {
                if !pid.starts_with("agent:") || !pids.insert(pid.to_owned())
                    || record["occupancy_id"].as_u64().is_none()
                    || !record["main_history"].as_array().unwrap().iter().any(|p| p == pid) {
                    return Err(err("invalid_record", "A handle destination must be its unique API main incarnation"));
                }
            } else if !record["pid"].is_null() {
                return Err(err("invalid_record", "Invalid member main destination"));
            }
        }
        Ok(())
    }

    pub(super) fn validate_member_event(&self, event: &Value) -> Result<()> {
        if event["type"] != ROUTES_EVENT { return Ok(()); }
        if event["origin_daemon_id"] != self.coordinator_id()
            || event["actor"]["id"] != "system" || event["actor"]["kind"] != "system"
            || !event["conversation_id"].is_null() {
            return Err(err("unauthorized", "Member routes are API-authored at the coordinator"));
        }
        Self::validate_member_projection(&event["data"])?;
        if self.member_routes["revision"] == event["data"]["revision"] && self.member_routes != event["data"] {
            return Err(err("identity_conflict", "Conflicting API member route revision"));
        }
        Ok(())
    }

    pub(super) fn reduce_member_event(&mut self, event: &Value) -> Result<()> {
        if event["type"] != ROUTES_EVENT { return Ok(()); }
        self.validate_member_event(event)?;
        if self.member_routes["revision"].as_u64().is_some_and(|old| old >= event["data"]["revision"].as_u64().unwrap()) {
            return Ok(());
        }
        self.member_routes = event["data"].clone();
        Ok(())
    }

    pub(super) fn route_records(&self) -> impl Iterator<Item = &Value> {
        self.member_routes["members"].as_array().into_iter().flatten()
    }

    pub(super) fn member_for_participant(&self, actor: &str) -> Option<&Value> {
        if !self.member_continuity_enabled() { return None; }
        self.route_records().find(|r| r["pid"] == actor)
            .or_else(|| self.route_records().find(|r| r["participants"].as_array().is_some_and(|ps| ps.iter().any(|p| p == actor))))
    }

    pub(super) fn resolve_member_participant_ref(&self, actor: &str, reference: &str, people: &[Person]) -> mentions::ParticipantRef {
        use mentions::ParticipantRef;
        let legacy = self.resolve_participant_ref(reference, people);
        // Explicit PIDs retain their historical meaning. Name changes and
        // member replacement never rewrite a DM's fixed participant IDs.
        if !self.member_continuity_enabled() || reference == "owner" || reference.starts_with("agent:") {
            return legacy;
        }
        let key = reference.to_ascii_lowercase();
        let explicit = key.contains('/') || key.starts_with("member:");
        let org = self.member_for_participant(actor).and_then(|m| m["org_id"].as_str()).unwrap_or("main");
        let matches = |record: &&Value| {
            let alias = |name: &str| record["handle"] == name
                || record["aliases"].as_array().is_some_and(|aliases| aliases.iter().any(|a| a == name));
            if let Some(id) = key.strip_prefix("member:") { return record["id"] == id; }
            if let Some((left, right)) = key.split_once('/') {
                return record["org_id"] == left && alias(right)
                    || record["org_id"] == right && alias(left);
            }
            record["org_id"] == org && alias(&key)
        };
        let hits: Vec<_> = self.route_records().filter(matches).collect();
        let record = match hits.as_slice() {
            [] => return if explicit { ParticipantRef::NotFound } else { legacy },
            [record] => *record,
            _ => return ParticipantRef::Ambiguous,
        };
        if !explicit {
            let belongs = |id: &str| {
                let own_history = record["main_history"].as_array().is_some_and(|ps| ps.iter().any(|p| p == id));
                let other_current = self.route_records().any(|r| r["id"] != record["id"] && r["pid"] == id);
                own_history && !other_current
            };
            match &legacy {
                ParticipantRef::Found(id) if !belongs(id) => return ParticipantRef::Ambiguous,
                ParticipantRef::Ambiguous => {
                    if self.names.iter().any(|(id, name)| !belongs(id) &&
                        (name_key(&name.name) == name_key(reference)
                         || name.aliases.iter().any(|a| name_key(a) == name_key(reference)))) {
                        return ParticipantRef::Ambiguous;
                    }
                }
                _ => {}
            }
        }
        record["pid"].as_str().map(|p| ParticipantRef::Found(p.to_owned())).unwrap_or(ParticipantRef::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn people(store: &mut Store) -> Vec<Person> {
        let people: Vec<_> = ["sender", "old", "new", "other"].into_iter().map(|uid| Person {
            id: store.participant_id(uid), name: uid.into(), session_uid: uid.into(), task: None,
            present: true, kind: "agent".into(), engine: Some("codex".into()),
        }).collect();
        for p in &people {
            store.send(&p.id, &p.session_uid, "agent", &json!({"channel":"general","body":"ready",
                "name":if p.session_uid=="old" {"ep"} else {&p.session_uid},
                "request_id":format!("hello-{}",p.session_uid)}), &people).unwrap();
        }
        people
    }
    fn projection(people: &[Person], revision: u64, enabled: bool) -> Value {
        json!({"revision":revision,"enabled":enabled,"members":[{
            "id":"mem_ep","org_id":"main","handle":"ep","aliases":["ep","task-orchestrator"],
            "pid":people[2].id,"occupancy_id":2,"occupancy_generation":2,"status":"active",
            "main_history":[people[1].id,people[2].id],"participants":[people[1].id,people[2].id]
        }]})
    }
    fn send(store: &mut Store, people: &[Person], key: &str, body: &str) -> Value {
        store.send(&people[0].id, "sender", "agent", &json!({"channel":"general","body":body,"request_id":key}), people).unwrap()
    }

    #[test]
    fn handles_and_all_qualified_forms_follow_the_current_main_without_moving_dm_history() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let people = people(&mut store);
        let prior = store.send(&people[0].id,"sender","agent",&json!({"dm":"ep","body":"old DM","request_id":"before"}),&people).unwrap();
        store.publish_member_routes(&projection(&people, 1, true)).unwrap();
        for (index, token) in ["ep","main/ep","ep/main","member:mem_ep","task-orchestrator"].into_iter().enumerate() {
            let sent = send(&mut store,&people,&format!("mention-{index}"),&format!("@{token} ready"));
            assert_eq!(sent["event"]["data"]["mentions"], json!([people[2].id]), "{token}");
        }
        let next = store.send(&people[0].id,"sender","agent",&json!({"dm":"ep","body":"new DM","request_id":"after"}),&people).unwrap();
        assert_ne!(prior["event"]["conversation_id"], next["event"]["conversation_id"]);
        let retry = store.send(&people[0].id,"sender","agent",&json!({"dm":"ep","body":"old DM","request_id":"before"}),&people).unwrap();
        assert_eq!(prior["event"],retry["event"], "a retry preserves its old PID audience");
    }

    #[test]
    fn unrelated_name_collision_warns_without_notifying_and_explicit_references_disambiguate() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let people = people(&mut store);
        store.publish_member_routes(&projection(&people,1,true)).unwrap();
        let mut stranger = store.names[&people[3].id].clone();
        stranger.aliases.push("ep".into());
        store.names.insert(people[3].id.clone(),stranger);
        let sent = send(&mut store,&people,"collision","@ep please check");
        assert_eq!(sent["event"]["data"]["mentions"],json!([]));
        assert_eq!(sent["warnings"][0]["code"],"ambiguous_body_mention");
        let explicit = send(&mut store,&people,"qualified","@main/ep please check");
        assert_eq!(explicit["event"]["data"]["mentions"],json!([people[2].id]));
        let legacy = send(&mut store,&people,"legacy-name","@other please check");
        assert_eq!(legacy["event"]["data"]["mentions"],json!([people[3].id]));
    }

    #[test]
    fn off_with_loaded_routes_keeps_legacy_names_and_tokenizer_and_send_shape() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let people = people(&mut store);
        let body = "@ep and @main/ep `@member:mem_ep` https://x/@ep a@ep";
        let before = store.plan_mentions(&people[0].id,&store.channels["general"],None,&json!({}),body,&people).unwrap();
        store.publish_member_routes(&projection(&people,1,false)).unwrap();
        let after = store.plan_mentions(&people[0].id,&store.channels["general"],None,&json!({}),body,&people).unwrap();
        assert_eq!(serde_json::to_vec(&json!([before.mentions,before.resolved,before.warnings])).unwrap(),
            serde_json::to_vec(&json!([after.mentions,after.resolved,after.warnings])).unwrap());
        assert_eq!(after.mentions,BTreeSet::from([people[1].id.clone()]));
        let sent = store.send(&people[0].id,"sender","agent",&json!({"dm":"ep","body":"old","request_id":"off-dm"}),&people).unwrap();
        assert!(store.conversations[sent["event"]["conversation_id"].as_str().unwrap()].contains(&people[1].id));
    }

    #[test]
    fn cached_mapping_survives_restart_rejects_stale_api_replies_and_can_be_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let people = people(&mut store);
        store.publish_member_routes(&projection(&people,3,true)).unwrap();
        let count = store.events.len();
        store.publish_member_routes(&projection(&people,2,false)).unwrap();
        assert_eq!(store.events.len(),count);
        drop(store);
        let mut store = Store::open(tmp.path()).unwrap();
        let sent = send(&mut store,&people,"outage","@ep cached");
        assert_eq!(sent["event"]["data"]["mentions"],json!([people[2].id]));
        store.publish_member_routes(&projection(&people,4,false)).unwrap();
        let sent = send(&mut store,&people,"disabled","@ep legacy");
        assert_eq!(sent["event"]["data"]["mentions"],json!([people[1].id]));
    }
}
