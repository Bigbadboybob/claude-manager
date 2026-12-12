//! Successors are additive identity metadata, committed only by the coordinator.
use super::*;

const MAX_HOPS: usize = 8;

impl Store {
    pub(crate) fn successor_participant(
        &self,
        reference: &str,
        people: &[Person],
    ) -> Result<String> {
        match self.resolve_participant_ref(reference, people) {
            mentions::ParticipantRef::Found(id)
                if id.starts_with("agent:") && self.names.contains_key(&id) =>
            {
                Ok(id)
            }
            _ => Err(err(
                "invalid_target",
                "Choose an enrolled agent participant ID or unambiguous name",
            )),
        }
    }

    pub(crate) fn successor_retry(&self, actor: &str, p: &Value) -> Result<Option<Value>> {
        Ok(self
            .request(actor, p, "participant.successor")?
            .2
            .map(|e| self.send_response(&e)))
    }

    /// The caller has checked Owner/global/manager authority on the home daemon.
    /// Remote access is restricted to the internal, paired-daemon sync operation.
    #[cfg(test)]
    pub(crate) fn set_successor(
        &mut self,
        actor: &str,
        p: &Value,
        people: &[Person],
    ) -> Result<Value> {
        let target = self.successor_participant(&required(p, "participant")?, people)?;
        self.set_successor_for(actor, p, people, &target)
    }

    pub(crate) fn set_successor_for(
        &mut self,
        actor: &str,
        p: &Value,
        people: &[Person],
        target: &str,
    ) -> Result<Value> {
        if p.get("from").is_some() || p.get("_authenticated_actor").is_some() {
            return Err(err("invalid_params", "Sender is authenticated"));
        }
        let (key, digest, prior) = self.request(actor, p, "participant.successor")?;
        if let Some(e) = prior {
            return Ok(self.send_response(&e));
        }
        self.shared_mutation_allowed()?;
        let target = self.successor_participant(target, people)?;
        if p.get("clear").is_some_and(|v| !v.is_boolean()) {
            return Err(err("invalid_params", "clear must be a boolean"));
        }
        let clear = p["clear"] == true;
        let note = match p.get("note").filter(|v| !v.is_null()) {
            Some(Value::String(note)) if note.chars().count() <= 300 => note.clone(),
            None => String::new(),
            _ => {
                return Err(err(
                    "invalid_params",
                    "note must be a string of at most 300 characters",
                ))
            }
        };
        if clear && (p["successor"].is_string() || !note.is_empty()) {
            return Err(err(
                "invalid_params",
                "clear removes the successor and final note; omit successor and note",
            ));
        }
        let successor = if clear {
            None
        } else {
            Some(self.successor_participant(&required(p, "successor")?, people)?)
        };
        // Check every starting point: extending an intermediate pointer must
        // not make an already-valid predecessor chain exceed the depth limit.
        for start in self.names.keys() {
            let mut current = start.as_str();
            let mut seen = HashSet::new();
            let mut hops = 0;
            loop {
                if !seen.insert(current) {
                    return Err(err(
                        "successor_cycle",
                        "Successor pointers must not form a cycle",
                    ));
                }
                let next = if current == target {
                    successor.as_deref()
                } else {
                    self.names.get(current).and_then(|n| n.successor.as_deref())
                };
                let Some(next) = next else {
                    break;
                };
                hops += 1;
                if hops > MAX_HOPS {
                    return Err(err(
                        "successor_depth",
                        "Successor chains are limited to eight edges",
                    ));
                }
                current = next;
            }
        }
        let mut identity = self.names[&target].clone();
        identity.successor = successor;
        identity.final_note = (!clear).then_some(note);
        identity.revision = identity
            .revision
            .checked_add(1)
            .ok_or_else(|| err("revision_overflow", "Identity revision exhausted"))?;
        identity.revision_id = uuid();
        let mut value = serde_json::to_value(&identity)?;
        value["participant_id"] = json!(target);
        let name = self.participant_display_name(actor, people);
        let event = self.publish(
            "identity.update",
            None,
            &format!(
                "{name} {} the successor for {}",
                if clear { "cleared" } else { "set" },
                identity.name
            ),
            json!({"identity":value,"action":"successor"}),
            actor,
            &name,
            if actor == "owner" { "owner" } else { "agent" },
            &key,
            &digest,
        )?;
        let _ = self.project();
        Ok(self.send_response(&event))
    }

    fn terminal_successor(&self, id: &str) -> Result<String> {
        let mut current = id;
        let mut seen = HashSet::new();
        for _ in 0..=MAX_HOPS {
            if !seen.insert(current) {
                return Err(err("successor_cycle", "Successor chain contains a cycle"));
            }
            match self.names.get(current).and_then(|n| n.successor.as_deref()) {
                None => return Ok(current.to_owned()),
                Some(next) => current = next,
            }
        }
        Err(err(
            "successor_depth",
            "Successor chain exceeds eight edges",
        ))
    }

    fn participant_label(&self, id: &str, people: &[Person]) -> Value {
        json!({"id":id,"name":self.participant_display_name(id, people)})
    }

    fn redirect(&self, id: &str, people: &[Person]) -> Result<Option<Value>> {
        let to = self.terminal_successor(id)?;
        Ok((to != id).then(||json!({"from":self.participant_label(id, people),
            "to":self.participant_label(&to, people),
            "note":{"untrusted_text":self.names.get(id).and_then(|n|n.final_note.as_deref()).unwrap_or("")}})))
    }

    pub(crate) fn decorate_successor(&self, id: &str, row: &mut Value, people: &[Person]) {
        if let Some(n) = self.names.get(id) {
            if let Some(to) = &n.successor {
                row["replaced_by"] = self.participant_label(to, people);
                row["final_note"] = json!({"untrusted_text":n.final_note.as_deref().unwrap_or("")});
            }
        }
    }

    /// Expand only new sends, never reads. A fresh immutable DM cannot expose
    /// any history from the predecessor conversation to an added successor.
    pub(super) fn successor_dm(
        &self,
        actor: &str,
        p: &Value,
        people: &[Person],
    ) -> Result<(Value, Vec<Value>)> {
        if p["dm"].is_null()
            && !p["conversation"]
                .as_str()
                .is_some_and(|id| self.conversations.contains_key(id))
        {
            return Ok((p.clone(), Vec::new()));
        }
        let (conv, create) = self.resolve(actor, p, people, true)?;
        let members = create
            .as_ref()
            .and_then(|v| v["members"].as_array())
            .map(|v| {
                v.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .or_else(|| self.conversations.get(&conv).cloned())
            .unwrap_or_default();
        let mut expanded: BTreeSet<String> = members.iter().cloned().collect();
        let mut redirects = Vec::new();
        for member in members.iter().filter(|id| id.as_str() != actor) {
            if let Some(redirect) = self.redirect(member, people)? {
                expanded.insert(required(&redirect["to"], "id")?);
                redirects.push(redirect);
            }
        }
        if redirects.is_empty() {
            return Ok((p.clone(), redirects));
        }
        if expanded.len() > 32 {
            return Err(err(
                "invalid_target",
                "Adding DM successors exceeds the 32-member limit",
            ));
        }
        let mut routed = p.clone();
        routed.as_object_mut().unwrap().remove("conversation");
        routed["dm"] = json!(expanded
            .into_iter()
            .filter(|id| id != actor)
            .collect::<Vec<_>>());
        Ok((routed, redirects))
    }

    pub(super) fn successor_mentions(
        &self,
        conv: &str,
        dm: Option<&Vec<String>>,
        mentions: &BTreeSet<String>,
        people: &[Person],
        redirects: &mut Vec<Value>,
    ) -> Result<BTreeSet<String>> {
        let mut recipients = mentions.clone();
        for id in mentions {
            if let Some(redirect) = self.redirect(id, people)? {
                let to = required(&redirect["to"], "id")?;
                let member = dm.map_or_else(|| self.joined(&to, conv), |m| m.contains(&to));
                let mut redirect = redirect;
                redirect["notified"] = json!(member);
                if member {
                    recipients.insert(to);
                }
                if !redirects.iter().any(|r| r["from"] == redirect["from"]) {
                    redirects.push(redirect);
                }
            }
        }
        if recipients.len() > 32 {
            return Err(err(
                "invalid_mention",
                "Adding successors exceeds the 32-mention limit",
            ));
        }
        Ok(recipients)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup(count: usize) -> (tempfile::TempDir, Store, Vec<Person>) {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = Store::open(tmp.path()).unwrap();
        let people: Vec<Person> = (0..count)
            .map(|i| Person {
                id: store.participant_id(&format!("s{i}")),
                session_uid: format!("s{i}"),
                name: format!("Agent-{i}"),
                task: None,
                present: true,
                kind: "agent".into(),
                engine: None,
            })
            .collect();
        store.enroll_participants(&people).unwrap();
        for p in &people {
            store
                .rename(
                    &p.id,
                    &p.session_uid,
                    &json!({"name":p.name,"request_id":format!("name-{}",p.session_uid)}),
                )
                .unwrap();
        }
        (tmp, store, people)
    }
    fn set(store: &mut Store, people: &[Person], a: usize, b: usize, key: &str) -> Result<Value> {
        store.set_successor("owner",&json!({"participant":people[a].id,"successor":people[b].id,"note":"Use the new agent", "request_id":key}),people)
    }
    fn send(store: &mut Store, people: &[Person], p: Value) -> Value {
        store
            .send(&people[0].id, &people[0].session_uid, "agent", &p, people)
            .unwrap()
    }
    #[test]
    fn successor_dm_preserves_privacy_aliases_chain_and_frozen_retry() {
        let (tmp, mut s, p) = setup(4);
        let original = send(
            &mut s,
            &p,
            json!({"dm":p[1].id,"body":"private history","request_id":"history"}),
        );
        set(&mut s, &p, 1, 2, "replace-b").unwrap();
        set(&mut s, &p, 2, 3, "replace-c").unwrap();
        let revision = s.names[&p[1].id].revision;
        s.rename(&p[1].id,&p[1].session_uid,&json!({"name":"Old-Agent","expected_name_revision":revision,"request_id":"rename-old"})).unwrap();
        let request = json!({"dm":"Agent-1","body":"new work","request_id":"forward"});
        let sent = send(&mut s, &p, request.clone());
        assert_eq!(sent["redirected"]["to"]["id"], p[3].id);
        assert_eq!(
            sent["redirected"]["note"]["untrusted_text"],
            "Use the new agent"
        );
        assert_ne!(
            sent["event"]["conversation_id"],
            original["event"]["conversation_id"]
        );
        let conv = sent["event"]["conversation_id"].as_str().unwrap();
        assert_eq!(
            s.conversations[conv],
            vec![p[0].id.clone(), p[1].id.clone(), p[3].id.clone()]
        );
        assert!(!s.visible(
            &p[3].id,
            original["event"]["conversation_id"].as_str().unwrap()
        ));
        s.set_successor(
            "owner",
            &json!({"participant":p[1].id,"clear":true,"request_id":"clear"}),
            &p,
        )
        .unwrap();
        assert_eq!(
            send(&mut s, &p, request.clone())["redirected"],
            sent["redirected"]
        );
        drop(s);
        let mut s = Store::open(tmp.path()).unwrap();
        assert!(s.degraded.is_none(), "{:?}", s.degraded);
        assert!(s.names[&p[1].id].successor.is_none());
        assert_eq!(send(&mut s, &p, request)["event_id"], sent["event_id"]);
        s.save_startup_checkpoint().unwrap();
        drop(s);
        let mut s = Store::open(tmp.path()).unwrap();
        assert!(
            s.open_report.contains("checkpoint=hit"),
            "{}",
            s.open_report
        );
        assert!(s.names[&p[1].id].successor.is_none());
        assert_eq!(
            s.names[&p[2].id].successor.as_deref(),
            Some(p[3].id.as_str())
        );
        // An older reader can cache the new event while dropping its unknown
        // identity fields. Its cache fingerprint must force canonical replay.
        s.names.get_mut(&p[2].id).unwrap().successor = None;
        s.names.get_mut(&p[2].id).unwrap().final_note = None;
        s.save_startup_checkpoint().unwrap();
        let mut legacy_identity = Sha256::new();
        legacy_identity.update(fs::read(s.root.join("space.json")).unwrap());
        legacy_identity.update(b"standalone");
        legacy_identity.update(s.daemon_id.as_bytes());
        use std::os::unix::fs::FileExt;
        let cache = OpenOptions::new()
            .write(true)
            .open(s.root.join("_replication/startup-checkpoint.bin"))
            .unwrap();
        cache.write_all_at(&legacy_identity.finalize(), 28).unwrap();
        cache.sync_all().unwrap();
        drop(s);
        let s = Store::open(tmp.path()).unwrap();
        assert!(
            s.open_report.contains("checkpoint=fallback"),
            "{}",
            s.open_report
        );
        assert_eq!(
            s.names[&p[2].id].successor.as_deref(),
            Some(p[3].id.as_str())
        );
    }
    #[test]
    fn successor_mentions_respect_membership_without_joining() {
        let (_tmp, mut s, p) = setup(3);
        set(&mut s, &p, 1, 2, "replace").unwrap();
        let channel = s
            .channel_action(
                &p[0].id,
                &json!({"action":"create","path":"successor-test","request_id":"channel"}),
                &p,
            )
            .unwrap();
        let _ = channel;
        let body =
            json!({"channel":"successor-test","body":"@Agent-1 work","request_id":"nonmember"});
        let sent = send(&mut s, &p, body);
        assert_eq!(sent["redirected"]["notified"], false);
        assert!(!mention_recipients(&sent["event"]).contains(&p[2].id.as_str()));
        s.channel_action(
            &p[2].id,
            &json!({"action":"join","path":"successor-test","request_id":"join"}),
            &p,
        )
        .unwrap();
        let sent = send(
            &mut s,
            &p,
            json!({"channel":"successor-test","body":"@Agent-1 work","mentions":[p[1].id],"request_id":"member"}),
        );
        assert!(mention_recipients(&sent["event"]).contains(&p[2].id.as_str()));
        assert_eq!(sent["redirected"]["notified"], true);
        assert!(!s.joined(&p[1].id, s.channels["successor-test"].as_str()));
    }
    #[test]
    fn successor_rejects_cycles_and_extensions_of_existing_long_chains() {
        let (_tmp, mut s, p) = setup(10);
        for i in 0..8 {
            set(&mut s, &p, i, i + 1, &format!("edge-{i}")).unwrap();
        }
        assert_eq!(
            set(&mut s, &p, 8, 9, "too-deep").unwrap_err().code,
            "successor_depth"
        );
        assert_eq!(
            set(&mut s, &p, 5, 2, "cycle").unwrap_err().code,
            "successor_cycle"
        );
        assert!(s.set_successor("owner",&json!({"participant":p[1].id,"successor":p[2].id,"note":"🦀".repeat(301),"request_id":"long-note"}),&p).is_err());
    }
}
