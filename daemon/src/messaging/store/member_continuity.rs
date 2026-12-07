//! API-authored member routes. Only daemon coordinator code publishes these;
//! no messaging RPC accepts a route map or a route revision from a participant.
use super::*;

pub(super) const ROUTES_EVENT: &str = "member.routes";
pub(super) const FLEET_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(120);

impl Store {
    pub(crate) fn member_continuity_enabled(&self) -> bool {
        self.member_routes["enabled"] == true
    }

    pub(crate) fn absorb_api_member_projection(&mut self, projection: &Value) -> Result<()> {
        if projection["unavailable"] == true {
            let revision = projection["revision"].as_u64().ok_or_else(||err("invalid_record","Unavailable projection needs its last revision"))?;
            let (old,_,received) = self.member_projection_received.unwrap_or((0,false,std::time::Instant::now()));
            // Preserve cached routing and the old receipt time. This marker
            // supplies no compatible fleet evidence and never publishes routes.
            self.member_projection_received = Some((old.max(revision),false,received));
            return Ok(());
        }
        Self::validate_member_projection(projection)?;
        let revision = projection["revision"].as_u64().unwrap();
        if self.member_routes["revision"].as_u64().is_some_and(|old|old>revision)
            || self.member_projection_received.is_some_and(|(old,_,_)|old>revision) { return Ok(()); }
        if self.member_routes["revision"] == projection["revision"] && self.member_routes != *projection {
            return Err(err("identity_conflict","Conflicting authenticated member projection"));
        }
        // Withdrawal invalidates local evidence before any publication IO.
        // A failed ON publication cannot renew the safe-checkpoint interval.
        self.member_projection_received = Some((revision,false,std::time::Instant::now()));
        if self.is_coordinator() { self.publish_member_routes(projection)?; }
        self.member_projection_received = Some((revision,projection["enabled"]==true,std::time::Instant::now()));
        Ok(())
    }

    pub(super) fn fresh_member_projection(&self) -> bool {
        self.member_projection_received.is_some_and(|(revision,enabled,received)|
            enabled && self.member_routes["revision"].as_u64()==Some(revision)
                && received.elapsed() <= FLEET_MAX_AGE)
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
        let mut data = projection.clone();
        if projection["enabled"] == true {
            data["channel_state"] = self.member_channel_state(projection)?;
        }
        self.publish(ROUTES_EVENT, None, "Member routes updated", data,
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
        let projection = Self::route_projection(event);
        if self.member_routes["revision"] == projection["revision"] && self.member_routes != projection {
            return Err(err("identity_conflict", "Conflicting API member route revision"));
        }
        if event["data"]["enabled"] == true {
            let state = &event["data"]["channel_state"];
            let memberships: BTreeMap<String,BTreeSet<String>> = serde_json::from_value(state["memberships"].clone())?;
            let _: BTreeMap<String,BTreeSet<String>> = serde_json::from_value(state["member_channels"].clone())?;
            let _: BTreeMap<String,String> = serde_json::from_value(state["sources"].clone())?;
            if memberships.keys().any(|id|!self.memberships.contains_key(id)) {
                return Err(err("dependency_missing","Member route channel metadata is not available yet"));
            }
        }
        Ok(())
    }

    fn route_projection(event: &Value) -> Value {
        let mut projection = event["data"].clone();
        if let Some(object) = projection.as_object_mut() { object.remove("channel_state"); }
        projection
    }

    pub(super) fn reduce_member_event(&mut self, event: &Value) -> Result<()> {
        if event["type"] != ROUTES_EVENT {
            if self.member_continuity_enabled() {
                let actor = if event["type"] == "channel.membership" || event["type"] == "membership.enrollment" {
                    event["data"]["participant_id"].as_str()
                } else if event["type"] == "channel.create" { event["actor"]["id"].as_str() } else { None };
                if let Some(member) = actor.and_then(|actor| self.route_records().find(|r| r["pid"] == actor)) {
                    let member = required(member,"id")?;
                    let pid = actor.unwrap();
                    let channels = self.memberships.iter().filter(|(_,ms)| ms.contains(pid)).map(|(id,_)|id.clone()).collect();
                    self.member_channels.insert(member,channels);
                }
            }
            return Ok(());
        }
        self.validate_member_event(event)?;
        if self.member_routes["revision"].as_u64().is_some_and(|old| old >= event["data"]["revision"].as_u64().unwrap()) {
            return Ok(());
        }
        let next = Self::route_projection(event);
        if next["enabled"] == true {
            let state = &event["data"]["channel_state"];
            let memberships: BTreeMap<String,BTreeSet<String>> = serde_json::from_value(state["memberships"].clone())?;
            for (id,members) in memberships {
                self.memberships.insert(id.clone(),members);
                self.membership_revisions.insert(id,strv(event,"id").into());
            }
            self.member_channels = serde_json::from_value(state["member_channels"].clone())?;
            self.member_channel_sources = serde_json::from_value(state["sources"].clone())?;
        }
        self.member_routes = next;
        self.member_route_event = event["id"].as_str().map(str::to_owned);
        Ok(())
    }

    fn member_channel_state(&self, next: &Value) -> Result<Value> {
        let records = next["members"].as_array().unwrap();
        let mut memberships = self.memberships.clone();
        let mut member_channels = self.member_channels.clone();
        let mut sources = self.member_channel_sources.clone();
        let mut retiring: BTreeMap<String,BTreeSet<String>> = BTreeMap::new();
        let current: BTreeMap<String,String> = records.iter().filter_map(|r|
            Some((r["pid"].as_str()?.to_owned(),r["id"].as_str()?.to_owned()))).collect();
        // Capture every source before changing any PID set. This also handles
        // two members exchanging PIDs across an OFF interval.
        for record in records {
            let member = required(record,"id")?;
            let mut source_pids = BTreeSet::new();
            if let Some(old) = self.member_channel_sources.get(&member) { source_pids.insert(old.clone()); }
            if !self.member_continuity_enabled() || !member_channels.contains_key(&member) {
                source_pids.extend(record["pid"].as_str().map(str::to_owned));
                source_pids.extend(record["main_history"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned));
                source_pids.retain(|pid| current.get(pid).is_none_or(|m| m==&member));
                let channels = self.memberships.iter().filter(|(_,ms)| source_pids.iter().any(|p|ms.contains(p))).map(|(id,_)|id.clone()).collect();
                member_channels.insert(member.clone(),channels);
            }
            source_pids.retain(|pid| current.get(pid).is_none_or(|m|m==&member));
            retiring.insert(member,source_pids);
        }
        for (member, old_sources) in &retiring {
            for source in old_sources {
                for channel in member_channels.get(member).into_iter().flatten() {
                    if let Some(members) = memberships.get_mut(channel) { members.remove(source); }
                }
            }
        }
        for record in records {
            let member = required(record,"id")?;
            if let Some(pid) = record["pid"].as_str() {
                for channel in member_channels.get(&member).into_iter().flatten() {
                    if let Some(members) = memberships.get_mut(channel) { members.insert(pid.into()); }
                }
                sources.insert(member,pid.into());
            }
        }
        memberships.retain(|id,ms| self.memberships.get(id)!=Some(ms));
        Ok(json!({"memberships":memberships,"member_channels":member_channels,"sources":sources}))
    }

    pub(crate) fn apply_member_preferences(&mut self) -> Result<()> {
        if !self.member_continuity_enabled() { return Ok(()); }
        let fence = self.member_route_event.as_ref().and_then(|id| self.replication.receipts.get(id))
            .and_then(|r| r["position"].as_str()).and_then(|s|s.parse::<u64>().ok());
        if self.sync_enabled() && fence.is_none() { return Ok(()); }
        let local = format!("agent:{}:",self.daemon_id);
        let records: Vec<_> = self.route_records().filter(|r|r["pid"].as_str().is_some_and(|p|p.starts_with(&local))).cloned().collect();
        for record in records {
            let actor = required(&record,"pid")?;
            let binding = format!("{}:{}",strv(&record,"id"),record["occupancy_id"]);
            let mut state = self.personal_state(&actor);
            if state.member_follow_binding.as_deref()==Some(&binding) { continue; }
            if let Some(rules) = record["channel_follows"].get("rules") {
                let mut rules: BTreeMap<String,preferences::Follow> = serde_json::from_value(rules.clone())?;
                for (key, rule) in rules.iter_mut() {
                    if !self.public_follow(rule) { continue; }
                    rule.since = self.position;
                    rule.wake_since = Some(self.position);
                    rule.hub_since = fence;
                    state.preferences.rules.insert(key.clone(),rule.clone());
                }
                state.preferences.revision += 1;
            }
            state.member_follow_binding = Some(binding);
            self.save_personal(state)?;
        }
        Ok(())
    }

    pub(crate) fn continuity_resource_facts(&mut self) -> Result<Vec<Value>> {
        self.apply_member_preferences()?;
        if !self.member_continuity_enabled() { return Ok(Vec::new()); }
        let local = format!("agent:{}:",self.daemon_id);
        Ok(self.route_records().filter(|r|r["pid"].as_str().is_some_and(|p|p.starts_with(&local))).map(|record| {
            let actor = strv(record,"pid");
            let personal = self.personal_state(actor);
            let monitors: Vec<_> = personal.monitors.values().filter(|m|m.state=="active").map(|m|
                json!({"id":m.id,"scope":m.scope,"mode":m.mode,"expires_at":m.expires_at})).collect();
            let mut resources = json!({"monitors":monitors});
            let binding = format!("{}:{}",strv(record,"id"),record["occupancy_id"]);
            if personal.member_follow_binding.as_deref()==Some(&binding) {
                let rules: BTreeMap<_,_> = personal.preferences.rules.iter().filter(|(_,r)|self.public_follow(r)).collect();
                resources["channel_follows"] = json!({"source_pid":actor,"source_occupancy_id":record["occupancy_id"],"rules":rules});
            }
            if personal.member_private_follow_binding.as_deref()==Some(&binding) {
                let rules: BTreeMap<_,_> = personal.preferences.rules.iter().filter(|(_,r)|
                    r.scope.thread.is_none() && r.scope.conversation.is_none() && (r.scope.peer.is_some() || r.scope.dms)).collect();
                resources["dm_follows"] = json!({"source_pid":actor,"source_occupancy_id":record["occupancy_id"],"rules":rules});
            }
            let tied: Vec<_> = personal.preferences.rules.iter().filter(|(_,r)|!self.public_follow(r)
                && (r.scope.thread.is_some() || r.scope.conversation.is_some())).map(|(id,r)|
                    json!({"id":id,"scope":r.scope,"state":"tied to outgoing session"})).collect();
            resources["private_follows"] = json!(tied);
            json!({"pid":actor,"member_id":record["id"],"occupancy_id":record["occupancy_id"],"resources":resources})
        }).collect())
    }

    fn public_follow(&self, rule: &preferences::Follow) -> bool {
        rule.scope.channel.is_some() || rule.scope.conversation.as_ref().is_some_and(|id|self.channels.values().any(|c|c==id))
    }

    /// Private preferences arrive only in the owning daemon's authenticated
    /// API reply. They never enter globally replicated route metadata.
    pub(crate) fn absorb_private_member_preferences(&mut self, records: &Value) -> Result<()> {
        let local = format!("agent:{}:",self.daemon_id);
        for record in records.as_array().into_iter().flatten() {
            let actor = required(record,"pid")?;
            if !actor.starts_with(&local) || record["occupancy_id"].as_u64().is_none() { continue; }
            let binding = format!("{}:{}",strv(record,"member_id"),record["occupancy_id"]);
            let mut state = self.personal_state(&actor);
            let incoming = record["occupancy_id"].as_u64().unwrap();
            if state.member_private_follow_binding.as_deref().and_then(|b|b.rsplit(':').next())
                .and_then(|n|n.parse::<u64>().ok()).is_some_and(|old|old>incoming)
                || self.route_records().any(|r|r["id"]==record["member_id"]
                    && r["occupancy_id"].as_u64().is_some_and(|id|id>incoming)) { continue; }
            if state.member_private_follow_binding.as_deref()==Some(&binding) { continue; }
            if let Some(rules) = record["follows"].get("rules") {
                let mut rules: BTreeMap<String,preferences::Follow> = serde_json::from_value(rules.clone())?;
                for (key,rule) in rules.iter_mut() {
                    if rule.scope.thread.is_some() || rule.scope.conversation.is_some()
                        || rule.scope.peer.as_deref()==Some(&actor) || !(rule.scope.peer.is_some() || rule.scope.dms) { continue; }
                    rule.since = self.position;
                    rule.wake_since = Some(self.position);
                    rule.hub_since = None;
                    state.preferences.rules.insert(key.clone(),rule.clone());
                }
                state.preferences.revision += 1;
            }
            state.member_private_follow_binding = Some(binding);
            self.save_personal(state)?;
        }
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
            let sent = send(&mut store,&people,&format!("mention-{index}"),&format!("@{token}: ready"));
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
        let legacy = send(&mut store,&people,"legacy-name","@other: please check");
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
        assert_eq!(after.warnings.iter().map(|w|w["token"].as_str().unwrap()).collect::<Vec<_>>(),
            vec!["@main"], "OFF keeps slash as the legacy token boundary");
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
        assert_eq!(sent["event"]["data"]["mentions"],json!([]));
        assert_eq!(sent["warnings"][0]["code"],"body_mention_not_member");
        assert_eq!(sent["warnings"][0]["id"],json!(people[1].id));
        // Disabling retains committed channel membership. A former main
        // may join explicitly and its ordinary participant name still works.
        store.channel_action(&people[1].id,&json!({"action":"join","path":"general","request_id":"old-rejoin"}),&people).unwrap();
        let sent = send(&mut store,&people,"disabled-rejoined","@ep legacy");
        assert_eq!(sent["event"]["data"]["mentions"],json!([people[1].id]));
    }

    #[test]
    fn channel_memberships_and_follows_transfer_once_without_replaying_history_as_wakes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let people = people(&mut store);
        let mut first = projection(&people,1,true);
        first["members"][0]["pid"] = json!(people[1].id);
        first["members"][0]["occupancy_id"] = json!(1);
        store.publish_member_routes(&first).unwrap();
        store.channel_action(&people[1].id,&json!({"action":"create","path":"work","request_id":"mk-work"}),&people).unwrap();
        store.channel_action(&people[0].id,&json!({"action":"join","path":"work","request_id":"join-work"}),&people).unwrap();
        store.follow(&people[1].id,&json!({"action":"set","scope":{"channel":"work"},"inbox":true,"wake":true,
            "confirm":true,"reason":"member channel","request_id":"follow-work"}),&people).unwrap();
        let history = store.send(&people[0].id,"sender","agent",&json!({"channel":"work","body":"old history","request_id":"old-history"}),&people).unwrap();
        let facts = store.continuity_resource_facts().unwrap();
        let mut next = projection(&people,2,true);
        next["members"][0]["channel_follows"] = facts[0]["resources"]["channel_follows"].clone();
        store.publish_member_routes(&next).unwrap();
        let work = store.channels["work"].clone();
        assert!(store.joined(&people[2].id,&work));
        assert!(!store.joined(&people[1].id,&work));
        store.follow(&people[2].id,&json!({"action":"get"}),&people).unwrap();
        assert!(!store.wake_intents().get("new").into_iter().flatten().any(|w|w.event_id==history["event_id"].as_str().unwrap()));
        let fresh = store.send(&people[0].id,"sender","agent",&json!({"channel":"work","body":"new work","request_id":"new-work"}),&people).unwrap();
        assert!(store.wake_intents()["new"].iter().any(|w|w.event_id==fresh["event_id"].as_str().unwrap()));
        let saved = serde_json::to_value(store.personal_state(&people[2].id)).unwrap();
        store.publish_member_routes(&next).unwrap();
        store.apply_member_preferences().unwrap();
        assert_eq!(saved,serde_json::to_value(store.personal_state(&people[2].id)).unwrap());
        drop(store);
        let mut store = Store::open(tmp.path()).unwrap();
        store.apply_member_preferences().unwrap();
        assert_eq!(saved,serde_json::to_value(store.personal_state(&people[2].id)).unwrap());
    }

    #[test]
    fn private_audiences_stay_fixed_while_peer_preferences_apply_only_to_future_dms() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let people = people(&mut store);
        let mut first = projection(&people,1,true);
        first["members"][0]["pid"] = json!(people[1].id);
        first["members"][0]["occupancy_id"] = json!(1);
        store.publish_member_routes(&first).unwrap();
        store.absorb_private_member_preferences(&json!([{"member_id":"mem_ep","pid":people[1].id,"occupancy_id":1,"follows":null}])).unwrap();
        let group = store.send(&people[1].id,"old","agent",&json!({"dm":[people[0].id,people[3].id],
            "body":"private group","request_id":"private-group"}),&people).unwrap();
        let direct = store.send(&people[1].id,"old","agent",&json!({"dm":people[0].id,
            "body":"private thread root","request_id":"private-root"}),&people).unwrap();
        let public = send(&mut store,&people,"public-root","public thread root");
        for (index,scope) in [json!({"conversation":group["event"]["conversation_id"]}),
            json!({"thread":direct["event_id"]}),json!({"thread":public["event_id"]}),
            json!({"dm":people[3].id}),json!({"dms":true})].into_iter().enumerate() {
            let revision = store.personal_state(&people[1].id).preferences.revision;
            store.follow(&people[1].id,&json!({"action":"set","scope":scope,"inbox":true,"wake":false,
                "expected_revision":revision,"request_id":format!("scope-{index}")}),&people).unwrap();
        }
        let facts = store.continuity_resource_facts().unwrap();
        let resources = &facts[0]["resources"];
        assert_eq!(resources["private_follows"].as_array().unwrap().len(),2);
        assert_eq!(resources["dm_follows"]["rules"].as_object().unwrap().len(),2);
        assert_eq!(resources["channel_follows"]["rules"].as_object().unwrap().len(),1);
        let mut next = projection(&people,2,true);
        next["members"][0]["channel_follows"] = resources["channel_follows"].clone();
        store.publish_member_routes(&next).unwrap();
        let shared = serde_json::to_string(&store.events.last().unwrap().event).unwrap();
        assert!(!shared.contains(group["event"]["conversation_id"].as_str().unwrap()));
        assert!(!shared.contains(direct["event_id"].as_str().unwrap()));
        store.absorb_private_member_preferences(&json!([{"member_id":"mem_ep","pid":people[2].id,
            "occupancy_id":2,"follows":resources["dm_follows"]}])).unwrap();
        store.apply_member_preferences().unwrap();
        let inherited = store.personal_state(&people[2].id);
        assert_eq!(inherited.preferences.rules.len(),3);
        assert!(inherited.preferences.rules.values().any(|r|r.scope.peer.as_deref()==Some(&people[3].id)));
        assert!(inherited.preferences.rules.values().any(|r|r.scope.dms));
        assert_eq!(store.send(&people[2].id,"new","agent",&json!({"conversation":group["event"]["conversation_id"],
            "body":"must not enter old group","request_id":"no-history"}),&people).unwrap_err().code,"not_found");
        let future = store.send(&people[3].id,"other","agent",&json!({"dm":people[2].id,
            "body":"future DM","request_id":"future-dm"}),&people).unwrap();
        assert!(!store.wake_intents().get("new").into_iter().flatten().any(|w|w.event_id==future["event_id"].as_str().unwrap()));
    }

    #[test]
    fn stale_private_replies_cannot_overwrite_a_newer_binding_or_route() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let people = people(&mut store);
        store.publish_member_routes(&projection(&people, 2, true)).unwrap();
        let old = json!([{"member_id":"mem_ep","pid":people[2].id,"occupancy_id":1,
            "follows":{"rules":{"stale":{"scope":{"dms":true,"include_children":false},"inbox":true,"wake":false,"muted":false,"since":0}}}}]);
        let before = serde_json::to_value(store.personal_state(&people[2].id)).unwrap();
        store.absorb_private_member_preferences(&old).unwrap();
        assert_eq!(serde_json::to_value(store.personal_state(&people[2].id)).unwrap(), before);
        // A per-host private reply may get ahead of the hub's route stream.
        store.absorb_private_member_preferences(&json!([{"member_id":"mem_ep","pid":people[2].id,
            "occupancy_id":3,"follows":null}])).unwrap();
        let newer = serde_json::to_value(store.personal_state(&people[2].id)).unwrap();
        let mut delayed = old;
        delayed[0]["occupancy_id"] = json!(2);
        store.absorb_private_member_preferences(&delayed).unwrap();
        assert_eq!(serde_json::to_value(store.personal_state(&people[2].id)).unwrap(), newer);
    }

    #[test]
    fn first_activation_removes_off_period_historical_mains_from_inherited_channels() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let people = people(&mut store);
        store.channel_action(&people[1].id,&json!({"action":"create","path":"work","request_id":"off-channel"}),&people).unwrap();
        store.channel_action(&people[0].id,&json!({"action":"join","path":"work","request_id":"off-join"}),&people).unwrap();
        store.publish_member_routes(&projection(&people,1,false)).unwrap();
        let enabled = projection(&people,2,true);
        store.publish_member_routes(&enabled).unwrap();
        let work = store.channels["work"].clone();
        assert!(!store.joined(&people[1].id,&work),"the old live main is removed on first enable");
        assert!(store.joined(&people[2].id,&work));
        let here = store.send(&people[0].id,"sender","agent",&json!({"channel":"work","body":"new main only",
            "mention_here":true,"request_id":"first-enable-here"}),&people).unwrap();
        let recipients = here["event"]["data"]["mention_recipients"].as_array().unwrap();
        assert!(!recipients.contains(&json!(people[1].id)));
        assert!(recipients.contains(&json!(people[2].id)));
        let before = store.memberships.clone();
        store.publish_member_routes(&enabled).unwrap();
        store.save_startup_checkpoint().unwrap();
        drop(store);
        let store = Store::open(tmp.path()).unwrap();
        assert_eq!(store.memberships,before,"activation is idempotent across a cached restart");
    }
}
