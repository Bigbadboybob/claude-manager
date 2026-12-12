//! S5: rank visibility-filtered API evidence with messaging's word postings.
//! Authored text is data. It never grants authority or broadens read scope.

use super::rpc::{bad, Ctx, RpcResult};
use crate::control::protocol::ErrorCode;
use crate::state::DaemonState;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Params {
    topic: Option<String>, query: Option<String>, intent: Option<String>, scope: Option<String>,
    available: bool, limit: Option<usize>, team: Option<String>, project: Option<String>,
    path: Option<String>, component: Option<String>, repo: Option<String>,
}

pub(crate) fn call(state: &Arc<Mutex<DaemonState>>, ctx: &Ctx, method: &str, raw: &Value) -> RpcResult {
    let p: Params = serde_json::from_value(raw.clone()).map_err(|e| bad(format!("discovery params: {e}")))?;
    let mode = match method { "org.who" => "who", "org.directory" => "directory", "org.owner_of" => "owner_of", _ => return Err(bad("unknown discovery method")) };
    let intent = p.intent.as_deref().unwrap_or("explain");
    let scope = if mode == "who" { p.scope.as_deref().unwrap_or("team") } else { "org" };
    if !["explain", "owner", "approve"].contains(&intent) || !["team", "org"].contains(&scope) {
        return Err(bad("intent must be explain/owner/approve; scope must be team/org"));
    }
    let limit = p.limit.unwrap_or(if mode == "directory" { 200 } else { 5 });
    if limit == 0 || limit > if mode == "directory" { 200 } else { 20 } {
        return Err(bad("limit must be 1..20 (directory 1..200)"));
    }
    for value in [&p.topic, &p.query, &p.path, &p.component, &p.repo, &p.team, &p.project].into_iter().flatten() {
        if value.trim().is_empty() || value.chars().count() > 1000 { return Err(bad("discovery text must be 1..1000 characters")); }
    }
    if mode == "who" && p.topic.is_none() { return Err(bad("who needs topic")); }
    if mode == "owner_of" && p.path.is_none() && p.component.is_none() && p.repo.is_none() {
        return Err(bad("owner_of needs path, component or repo"));
    }
    let mut body = json!({"actor": ctx.actor(), "mode":mode, "intent":intent, "scope":scope,
        "team":p.team, "project":p.project, "repo":p.repo});
    let pids: Vec<&str> = ctx.people.iter().filter(|p|p["replaced_by"].is_object()).filter_map(|p|p["id"].as_str()).collect();
    if !pids.is_empty() { body["successor_pids"] = json!(pids); }
    let mut input = super::org::api(ctx.api.post("/org/discovery", &body))?;
    crate::messaging::successors::decorate_member(state, &mut input);
    if mode == "directory" {
        let mut names = Vec::new();
        for member in input["members"].as_array().into_iter().flatten() {
            for participant in member["participants"].as_array().into_iter().flatten() {
                if let Some(person) = ctx.people.iter().find(|p|p["id"]==participant["pid"]) {
                    names.push(json!({"member":member["member"],"text":format!("{} {}",person["name"].as_str().unwrap_or_default(),person["aliases"]),
                        "weight":0,"ref":{"type":"profile","member":member["member"],"title":person["name"]},
                        "bucket":format!("profile:{}",member["member"]),"source":"evidence","verified":true}));
                }
            }
        }
        if let Some(documents) = input["documents"].as_array_mut() { documents.extend(names); }
    }
    rank(Some((state, ctx.daemon_id.as_str())), mode, intent, scope, &p, limit, input)
}

fn factor(state: &str) -> f64 {
    match state { "idle" | "awaiting_input" | "reported" => 1.0, "working" => 0.8, "vacant" | "exited" => 0.0, _ => 0.3 }
}

fn live_rows(state: &Arc<Mutex<DaemonState>>, daemon: &str, rows: &mut [Value]) {
    let state = state.lock().unwrap_or_else(|p| p.into_inner());
    for row in rows {
        let main = row["main"].clone();
        let local = main["daemon_id"].as_str() == Some(daemon);
        let uid = main["session_uid"].as_str().unwrap_or_default();
        let present = local && (state.sessions.contains_key(uid) || state.tui_sessions.contains_key(uid));
        row["reachable_here"] = json!(present);
        if row["status"] == "vacant" { continue; }
        if local {
            if let Some(session) = state.sessions.get(uid) {
                let current = crate::agent_state::current(session);
                let state_name = if row["availability"]["state"] == "reported"
                    && matches!(current.state.as_str(), "idle" | "awaiting_input") {
                    "reported"
                } else {
                    current.state.as_str()
                };
                row["availability"] = json!({"state":state_name, "seen":true, "source":"local_session"});
            } else if !present {
                row["availability"] = json!({"state":"unknown", "seen":false, "source":"local_missing"});
            }
        }
    }
}

fn path_match(needle: &str, text: &str) -> bool {
    let needle = needle.strip_prefix("./").unwrap_or(needle).trim_end_matches('/');
    if needle.is_empty() { return false; }
    text.match_indices(needle).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + needle.len()..].chars().next();
        let boundary = |c: char| !c.is_alphanumeric() && !['_', '-', '.'].contains(&c);
        before.is_none_or(boundary) && after.is_none_or(boundary)
    })
}

#[derive(Default)]
struct Score {
    buckets: HashMap<String, f64>,
    proofs: Vec<(f64, Value, String, bool)>,
    tag: bool,
    custodian: bool,
    verified_authority: bool,
    directory: f64,
}

fn eligible(mode: &str, intent: &str, doc: &Value) -> bool {
    let kind = doc["ref"]["type"].as_str().unwrap_or_default();
    let role = doc["ref"]["role"].as_str().unwrap_or_default();
    match mode {
        "directory" => ["profile", "item", "item_event", "receipt", "review_hold", "commit", "profile_tag"].contains(&kind),
        "owner_of" => (kind == "item" && role == "owner" && doc["source"] == "custodian")
            || (kind == "commit" && doc["source"] == "author"),
        _ if intent == "owner" => (kind == "item" && role == "owner") || ["team", "epic"].contains(&kind),
        _ if intent == "approve" => kind == "gate_grant" || (kind == "item" && role == "approver"),
        _ => ["item_event", "receipt", "review_hold", "commit", "profile_tag"].contains(&kind),
    }
}

fn rank(local: Option<(&Arc<Mutex<DaemonState>>, &str)>, mode: &str, intent: &str, scope: &str,
        p: &Params, limit: usize, input: Value) -> RpcResult {
    let Some(raw_docs) = input["documents"].as_array() else {
        return Err((ErrorCode::UnknownMethod, "discovery needs an S5 API deploy".into()));
    };
    let docs: Vec<&Value> = raw_docs.iter().filter(|doc| eligible(mode, intent, doc)).collect();
    let topic = if mode == "who" { p.topic.as_deref() } else if mode == "directory" { p.query.as_deref() } else { p.component.as_deref() };
    let bodies: Vec<String> = docs.iter().map(|d| d["text"].as_str().unwrap_or_default().to_string()).collect();
    let (terms, matches) = if let Some(topic) = topic {
        crate::messaging::evidence_overlap(topic, &bodies).ok_or_else(|| bad("query must contain at least one word"))?
    } else { (1, vec![1; docs.len()]) };
    let mut rows = input["members"].as_array().cloned().unwrap_or_default();
    if let Some((state, daemon)) = local { live_rows(state, daemon, &mut rows); }
    let mut scores: HashMap<String, Score> = HashMap::new();
    let cap = input["commit_cap_per_repo_ref"].as_f64().unwrap_or(10.0);
    for (i, doc) in docs.iter().enumerate() {
        if matches[i] == 0 { continue; }
        if let Some(path) = p.path.as_deref() {
            if !doc["paths"].as_array().is_some_and(|paths| paths.iter().any(|v| v.as_str().is_some_and(|s| path_match(path, s)))) { continue; }
        }
        let Some(mid) = doc["member"].as_str() else { continue };
        let score = scores.entry(mid.to_string()).or_default();
        let overlap = matches[i] as f64 / terms as f64;
        let weight = doc["weight"].as_f64().unwrap_or(0.0) * overlap;
        let bucket = doc["bucket"].as_str().unwrap_or_default().to_string();
        let source = doc["source"].as_str().unwrap_or("evidence");
        if bucket.starts_with("commit:") {
            let value = score.buckets.entry(bucket).or_default();
            *value = (*value + weight).min(cap);
        } else {
            let value = score.buckets.entry(bucket).or_default();
            *value = value.max(weight);
        }
        score.directory = score.directory.max(overlap);
        score.tag |= source == "tag";
        score.custodian |= source == "custodian";
        let verified = doc["verified"].as_bool().unwrap_or(true)
            && !(intent == "approve" && doc["ref"]["type"] == "item");
        score.verified_authority |= intent == "approve" && verified;
        let mut proof = doc["ref"].clone();
        if let Some(title) = proof["title"].as_str() { proof["title"] = json!(title.chars().take(80).collect::<String>()); }
        score.proofs.push((weight, proof, source.to_string(), verified));
    }
    let mut ranked = Vec::new();
    for mut row in rows {
        let mid = row["member"].as_str().unwrap_or_default();
        let score = scores.remove(mid).unwrap_or_default();
        if mode != "directory" && score.proofs.is_empty() { continue; }
        if mode == "directory" && topic.is_some() && score.proofs.is_empty() { continue; }
        let state = row["availability"]["state"].as_str().unwrap_or("unknown");
        if p.available && (row["main"].is_null() || !["idle", "working", "awaiting_input", "reported"].contains(&state)) { continue; }
        let base: f64 = score.buckets.values().sum();
        let availability = factor(state);
        let penalty = 1.0 / (1.0 + 0.25 * row["load"].as_f64().unwrap_or(0.0));
        let weighted = if mode == "directory" { score.directory } else { base * availability * penalty };
        row["availability"]["factor"] = json!(availability);
        row["score"] = json!((weighted * 10000.0).round() / 10000.0);
        row["match_score"] = json!(base);
        row["load_penalty"] = json!(penalty);
        if mode == "who" && intent == "explain" { row["expertise_score"] = json!(base); }
        if intent == "approve" {
            row["authority_unverified"] = json!(!score.verified_authority);
        }
        if mode == "owner_of" {
            row["contact_kind"] = json!(if score.custodian { "custodian" } else { "author" });
        }
        let mut proofs = score.proofs;
        proofs.sort_by(|a,b| {
            let priority = |p: &(f64, Value, String, bool)| if mode == "owner_of" { p.2 == "custodian" } else { p.3 };
            priority(b).cmp(&priority(a)).then_with(|| b.0.total_cmp(&a.0))
        });
        let mut seen = HashSet::new();
        let why: Vec<Value> = proofs.into_iter().filter_map(|(_, mut proof, source, verified)| {
            if !seen.insert(proof.to_string()) { return None; }
            if !verified { proof["unverified"] = json!(true); }
            if source == "author" { proof["contact_kind"] = json!("author"); }
            Some(proof)
        }).take(3).collect();
        row["why"] = json!(why);
        row.as_object_mut().map(|r| { r.remove("main"); r.remove("team_ids"); });
        let priority = if mode == "owner_of" { i32::from(score.custodian) } else if intent == "approve" { i32::from(score.verified_authority) } else { 0 };
        let tier = if base > 0.0 { 2 } else { i32::from(score.tag) };
        ranked.push((priority, tier, weighted, row));
    }
    ranked.sort_by(|a,b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| b.2.total_cmp(&a.2))
        .then_with(|| a.3["handle"].as_str().cmp(&b.3["handle"].as_str())));
    let member_scores: HashMap<&str, f64> = ranked.iter().filter_map(|(_,_,s,r)| r["member"].as_str().map(|id| (id,*s))).collect();
    let mut teams: Vec<Value> = input["teams"].as_array().into_iter().flatten().filter_map(|team| {
        let scores: Vec<f64> = team["members"].as_array()?.iter().filter_map(|id| member_scores.get(id.as_str()?).copied()).collect();
        if scores.is_empty() { return None; }
        let mut team = team.clone();
        team["score"] = json!(scores.iter().sum::<f64>());
        team.as_object_mut().map(|t| t.remove("members"));
        if let Some(epics) = team["epics"].as_array_mut() { epics.truncate(3); }
        Some(team)
    }).collect();
    teams.sort_by(|a,b| b["score"].as_f64().unwrap_or(0.0).total_cmp(&a["score"].as_f64().unwrap_or(0.0)));
    teams.truncate(limit);
    let mut result = json!({"members": ranked.into_iter().take(limit).map(|(_,_,_,r)|r).collect::<Vec<_>>(),
        "teams":teams, "coverage":input["coverage"], "intent":intent, "scope":scope});
    if let Some(hint) = input.get("hint") { result["hint"] = hint.clone(); }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(id: &str, state: &str, load: usize) -> Value {
        json!({"member":id,"handle":id,"title":"Title","availability":{"state":state},"load":load,
            "deputy":null,"main":if state == "vacant" { Value::Null } else { json!({"session_uid":id,"daemon_id":"remote"}) },"team_ids":[]})
    }
    fn doc(id: &str, body: &str, weight: f64, kind: &str, bucket: &str) -> Value {
        json!({"member":id,"text":body,"weight":weight,"ref":{"type":kind,"id":bucket,"title":"a".repeat(100)},
            "bucket":bucket,"source":"evidence","verified":true,"paths":[]})
    }
    fn data(rows: Vec<Value>, docs: Vec<Value>) -> Value {
        json!({"members":rows,"documents":docs,"teams":[],"coverage":{"private_reports":"excluded"},"commit_cap_per_repo_ref":10})
    }
    #[test]
    fn matching_reuses_messaging_whole_words_and_unicode_folding() {
        let (_, scores) = crate::messaging::evidence_overlap("ORG org", &["organization".into(), "org org".into(), "ORG".into()]).unwrap();
        assert_eq!(scores, [0,1,1]);
        assert_eq!(crate::messaging::evidence_overlap("STRASSE", &["Straße".into()]).unwrap().1, [1]);
    }
    #[test]
    fn explain_applies_availability_load_caps_and_checkable_why_limits() {
        let mut docs: Vec<Value> = (0..8).map(|i| doc("author", "parser", 2.0, "commit", &format!("commit:repo:main:{i}"))).collect();
        for d in &mut docs { d["bucket"] = json!("commit:repo:main"); }
        docs.push(doc("idle", "parser", 3.0, "item_event", "item:1:owner"));
        docs.push(doc("idle", "parser", 3.0, "item_event", "item:1:owner"));
        docs.push(doc("busy", "parser", 3.0, "item_event", "item:2:owner"));
        let p = Params { topic:Some("parser".into()), ..Default::default() };
        let out = rank(None,"who","explain","org",&p,5,data(vec![row("author","idle",0),row("idle","idle",0),row("busy","working",2)],docs)).unwrap();
        assert_eq!(out["members"][0]["member"], "author");
        assert_eq!(out["members"][0]["expertise_score"],10.0);
        assert_eq!(out["members"][1]["expertise_score"],3.0);
        assert_eq!(out["members"][2]["availability"]["factor"],0.8);
        for member in out["members"].as_array().unwrap() {
            assert!(member["why"].as_array().unwrap().len() <= 3);
            assert!(member["why"][0]["title"].as_str().unwrap().chars().count() <= 80);
        }
    }
    #[test]
    fn available_includes_working_and_excludes_unreachable_states() {
        let states = ["idle","working","needs_human","errored","vacant","unknown"];
        let rows = states.iter().map(|s| row(s,s,0)).collect();
        let docs = states.iter().map(|s| doc(s,"parser",3.0,"item_event",s)).collect();
        let p = Params { topic:Some("parser".into()), available:true, ..Default::default() };
        let out = rank(None,"who","explain","org",&p,20,data(rows,docs)).unwrap();
        let ids: Vec<&str> = out["members"].as_array().unwrap().iter().map(|m|m["member"].as_str().unwrap()).collect();
        assert_eq!(ids,["idle","working"]);
    }
    #[test]
    fn approval_filters_expertise_before_matching_and_marks_approver_contacts() {
        let expert = doc("expert","parser",100.0,"commit","commit:repo:main");
        let mut approver = doc("contact","parser",1.0,"item","hold:1");
        approver["ref"]["role"] = json!("approver");
        let grant = doc("grantor","parser",1.0,"gate_grant","grant:1");
        let p = Params { topic:Some("parser".into()), ..Default::default() };
        let out = rank(None,"who","approve","org",&p,5,data(vec![row("expert","idle",0),row("contact","idle",0),row("grantor","errored",0)],vec![expert,approver,grant])).unwrap();
        assert_eq!(out["members"].as_array().unwrap().len(),2);
        assert_eq!(out["members"][0]["member"],"grantor");
        assert_eq!(out["members"][0]["authority_unverified"],false);
        assert_eq!(out["members"][0]["deputy"],Value::Null);
        assert_eq!(out["members"][1]["authority_unverified"],true);
    }
    #[test]
    fn owner_of_keeps_custodians_before_authors_and_uses_literal_path_boundaries() {
        let mut author = doc("author","manifest",2.0,"commit","commit:repo:main");
        author["source"] = json!("author"); author["paths"] = json!(["artifacts/signed.json"]);
        let mut holder = doc("holder","manifest",1.0,"item","hold:1");
        holder["source"] = json!("custodian"); holder["ref"]["role"] = json!("owner");
        holder["paths"] = json!(["custody of artifacts/signed.json; ready"]);
        let mut wrong = holder.clone(); wrong["member"] = json!("wrong"); wrong["paths"] = json!(["artifacts/signed.json.old"]);
        let p = Params { path:Some("artifacts/signed.json".into()), ..Default::default() };
        let out = rank(None,"owner_of","explain","org",&p,5,data(vec![row("author","idle",0),row("holder","working",0),row("wrong","idle",0)],vec![author,holder,wrong])).unwrap();
        assert_eq!(out["members"].as_array().unwrap().len(),2);
        assert_eq!(out["members"][0]["contact_kind"],"custodian");
        assert_eq!(out["members"][1]["contact_kind"],"author");
    }
    #[test]
    fn private_report_documents_never_influence_matching_even_if_api_regresses() {
        let p = Params { topic:Some("secret".into()), ..Default::default() };
        let out = rank(None,"who","explain","org",&p,5,data(vec![row("person","idle",0)],vec![doc("person","secret",100.0,"report_done","private")])).unwrap();
        assert!(out["members"].as_array().unwrap().is_empty());
    }
}
