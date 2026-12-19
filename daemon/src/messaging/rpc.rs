use super::{ChatError, Person, Store};
use crate::{
    control::protocol::{Caller, ErrorCode, Request, Response},
    state::DaemonState,
};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

const OPERATOR_AGENT_SESSION_MESSAGE: &str =
    "operator-token chat writes are refused from agent sessions; use the MCP chat tools";

/// Messaging mutations that can change shared chat state or state attributed
/// to the authenticated actor. Read-only snapshots remain available to
/// operator callers; these writes could otherwise impersonate Owner.
fn operator_chat_write(req: &Request) -> bool {
    match req.method.as_str() {
        "messaging.send" | "messaging.react" | "session.set_name" => true,
        "messaging.people" => req.params["action"] == "successor",
        "messaging.pins" => matches!(req.params["action"].as_str(), Some("set" | "remove")),
        "messaging.channels" => matches!(
            req.params["action"].as_str(),
            Some("create" | "update" | "join" | "leave" | "add_member")
        ),
        "messaging.norms" => matches!(req.params["action"].as_str(), Some("publish" | "revert")),
        "messaging.mark_read" => true,
        "messaging.follow" => matches!(req.params["action"].as_str(), Some("set" | "remove")),
        "messaging.monitor" => true,
        "messaging.monitors" => matches!(
            req.params["action"].as_str(),
            Some("ack" | "cancel" | "cancel_all" | "dismiss")
        ),
        "messaging.availability" => matches!(req.params["action"].as_str(), Some("set")),
        _ => false,
    }
}

fn refuse_operator_chat_write(req: &Request, peer_pid: Option<u32>) -> bool {
    matches!(req.caller, Caller::Operator(_))
        && operator_chat_write(req)
        && operator_peer_is_agent(peer_pid)
}

#[cfg(test)]
fn refuse_operator_chat_write_at(
    req: &Request,
    peer_pid: Option<u32>,
    proc_root: &std::path::Path,
) -> bool {
    matches!(req.caller, Caller::Operator(_))
        && operator_chat_write(req)
        && match peer_pid {
            Some(pid) => match peer_has_agent_ancestor(pid, proc_root) {
                Ok(found) => found,
                Err(_) => false,
            },
            None => false,
        }
}

/// Return whether an operator-token request came from a process in an agent
/// session. Missing peer credentials and unreadable `/proc` state fail open;
/// a warning makes that degraded check visible without locking Owner out.
fn operator_peer_is_agent(peer_pid: Option<u32>) -> bool {
    let Some(pid) = peer_pid else {
        return false;
    };
    match peer_has_agent_ancestor(pid, std::path::Path::new("/proc")) {
        Ok(found) => found,
        Err(detail) => {
            eprintln!(
                "cm-daemon: warning: unable to inspect operator peer ancestry (pid {pid}): {detail}; allowing the chat write"
            );
            false
        }
    }
}

/// Walk a Linux process ancestry, looking for the agent-session marker in an
/// ancestor's initial environment. This takes a proc root parameter so the
/// security decision is unit-testable without mutating the test process's
/// environment.
fn peer_has_agent_ancestor(pid: u32, proc_root: &std::path::Path) -> Result<bool, String> {
    let mut current = pid;
    let mut seen = HashSet::new();
    for _ in 0..64 {
        if current == 0 || !seen.insert(current) {
            return Err(format!("invalid or cyclic process ancestry at pid {current}"));
        }
        let dir = proc_root.join(current.to_string());
        let environ = fs::read(dir.join("environ"))
            .map_err(|e| format!("read {}: {e}", dir.join("environ").display()))?;
        if environ
            .split(|byte| *byte == 0)
            .any(|entry| entry.starts_with(b"CM_TUI_SESSION_ID="))
        {
            return Ok(true);
        }
        let status = fs::read_to_string(dir.join("status"))
            .map_err(|e| format!("read {}: {e}", dir.join("status").display()))?;
        let ppid = status
            .lines()
            .find_map(|line| line.strip_prefix("PPid:").map(str::trim))
            .ok_or_else(|| format!("{} has no PPid", dir.join("status").display()))?
            .parse::<u32>()
            .map_err(|e| format!("parse PPid for {}: {e}", dir.display()))?;
        if ppid == 0 {
            return Ok(false);
        }
        current = ppid;
    }
    Err("process ancestry exceeded 64 hops".into())
}

pub fn default_root() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(".cm")
}
/// Project an already-open store. Startup owns opening/retrying in the
/// background; no RPC or maintenance caller may rebuild the store here.
pub fn initialize(state: &Arc<Mutex<DaemonState>>) -> Result<(), ChatError> {
    let handle = {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        s.messaging.clone()
    };
    let delivery_gate = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .messaging_delivery
        .clone();
    let _delivery_guard = delivery_gate.lock().unwrap_or_else(|p| p.into_inner());
    let slot = super::health::messaging_store_lock(&handle);
    let store = slot.as_ref().ok_or_else(super::startup::starting)?;
    project_names(state, store, false);
    Ok(())
}
/// Mirror this daemon's chat names onto its sessions, workspace rows and TUI
/// snapshots. Runs after every messaging RPC, under the DaemonState lock, so
/// it must stay linear: the names come from one sorted key range, and the
/// workspace rows are walked once against a uid -> name map. (It used to
/// rescan every workspace row for each name, names x rows string compares
/// per chat call. On cm-sessions, 2026-12-19, 2,793 names x 1,521 workspaces
/// cost ~10 ms per chat call under the lock, against ~1 ms for this version.)
pub fn project_names(state: &Arc<Mutex<DaemonState>>, store: &Store, persist: bool) {
    let prefix = format!("agent:{}:", store.daemon_id);
    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
    let s = &mut *guard;
    let mut any_changed = false;
    let mut labels: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    let ours = store
        .names
        .range::<str, _>((std::ops::Bound::Included(prefix.as_str()), std::ops::Bound::Unbounded))
        .take_while(|(actor, _)| actor.starts_with(&prefix));
    for (_, n) in ours {
        labels.insert(n.session_uid.as_str(), n.name.as_str());
        let name_changed = s
            .messaging_names
            .get(&n.session_uid)
            .is_none_or(|old| old.revision != n.revision || old.name != n.name);
        if s.messaging_names.get(&n.session_uid) != Some(n) {
            s.messaging_names.insert(n.session_uid.clone(), n.clone());
        }
        let mut changed = false;
        if let Some(session) = s.sessions.get_mut(&n.session_uid) {
            if session.title != n.name {
                session.title = n.name.clone();
                changed = true;
            }
        }
        if let Some(t) = s.tui_sessions.get_mut(&n.session_uid) {
            if t.label.as_deref() != Some(n.name.as_str()) {
                t.label = Some(n.name.clone());
            }
        }
        if changed || name_changed {
            any_changed = true;
            s.manifest_watcher.broadcast(crate::manifest::ManifestDiff::Updated{uid:n.session_uid.clone(),entry:json!({"uid":n.session_uid,"label":n.name,"name_revision":n.revision,"messaging_daemon_id":store.daemon_id})});
        }
    }
    if !labels.is_empty() {
        for ws in s.workspaces.values_mut() {
            for entry in &mut ws.sessions {
                if let Some(name) = labels.get(entry.uid.as_str()) {
                    if entry.label != *name {
                        entry.label = (*name).to_string();
                    }
                }
            }
        }
    }
    if any_changed && (persist || s.messaging_registry_restored) {
        s.persist_sessions_best_effort();
    }
}
pub fn dispatch(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    dispatch_with_peer_pid(state, req, None)
}

/// Dispatch a messaging request with the PID of the Unix-socket peer, when
/// the caller came through the daemon's local control socket. The PID is
/// deliberately out-of-band: it is transport metadata, never caller-
/// supplied wire data.
pub fn dispatch_with_peer_pid(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
    peer_pid: Option<u32>,
) -> Response {
    let started = std::time::Instant::now();
    let (health, config) = {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        (s.messaging_health.clone(), s.config.messaging_health.clone())
    };
    let result = super::health::measure(health, config, &req.method, started, || {
        if let Caller::Session(c) = &req.caller {
            crate::maintenance::stamp_chat(state, &c.session_uid);
        }
        let mut v = execute(state, req, peer_pid)?;
        // Agents see why sync looks broken during a deploy or hub outage.
        if matches!(req.caller, Caller::Session(_)) && v.is_object() {
            if let Some(m) = crate::maintenance::field_for(state) {
                v["maintenance"] = json!(m);
            }
        }
        if matches!(
            req.method.as_str(),
            "messaging.send" | "messaging.read" | "messaging.follow"
                | "messaging.monitor" | "messaging.monitors"
        ) {
            super::delivery::signal(state);
        }
        Ok(v)
    });
    match result {
        Ok(v) => Response::ok(req.id.clone(), v),
        Err(e) if matches!(req.caller, Caller::Session(_)) => {
            let root = state.lock().unwrap_or_else(|p| p.into_inner()).messaging_root.clone();
            if let Some(v) = crate::maintenance::retry_result(&root, &req.method, &e.code, &req.params, chrono::Utc::now()) {
                return Response::ok(req.id.clone(), v);
            }
            chat_error_response(req, e)
        }
        Err(e) => chat_error_response(req, e),
    }
}

fn chat_error_response(req: &Request, e: ChatError) -> Response {
    Response::err(
        req.id.clone(),
        match e.code.as_str() {
            "not_found" => ErrorCode::NotFound,
            "unauthorized" => ErrorCode::Unauthorized,
            "invalid_params" | "invalid_target" => ErrorCode::InvalidParams,
            _ => ErrorCode::Conflict,
        },
        format!("{}: {}", e.code, e.message),
    )
}

/// A session's current chat name and its revision, if it has claimed one
/// (#28's spawn-time setup renames at that revision).
pub fn current_name(state: &Arc<Mutex<DaemonState>>, uid: &str) -> Option<(String, u64)> {
    let handle = state.lock().unwrap_or_else(|p| p.into_inner()).messaging.clone();
    let slot = super::health::messaging_store_lock(&handle);
    let store = slot.as_ref()?;
    store.names.get(&store.participant_id(uid)).filter(|n| !n.released).map(|n| (n.name.clone(), n.revision))
}

/// Label migration is permitted only after legacy workflow bindings have a
/// unique run/role association. Labels are never an identity fallback.
fn repair_legacy_binding(state: &Arc<Mutex<DaemonState>>, uid: &str) -> Result<(), ChatError> {
    let (run_id, role, candidates) = {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        let view = s.lookup_session_any(uid).ok_or_else(|| ChatError {
            code: "not_found".into(),
            message: "Session not found".into(),
        })?;
        let (Some(run_id), Some(role)) = (view.workflow_run_id.clone(), view.workflow_role.clone())
        else {
            return Ok(());
        };
        let ids: std::collections::BTreeSet<_> = s
            .sessions
            .values()
            .filter(|v| {
                v.workflow_run_id.as_deref() == Some(&run_id)
                    && v.workflow_role.as_deref() == Some(&role)
            })
            .map(|v| v.uid.clone())
            .chain(
                s.tui_sessions
                    .values()
                    .filter(|v| {
                        v.workflow_run_id.as_deref() == Some(&run_id)
                            && v.workflow_role.as_deref() == Some(&role)
                    })
                    .map(|v| v.uid.clone()),
            )
            .collect();
        (run_id, role, ids)
    };
    let error = || ChatError {
        code: "workflow_binding_unresolved".into(),
        message: "Repair the session's missing or ambiguous workflow role binding before renaming"
            .into(),
    };
    let run = crate::workflow::run::load_one(&run_id).ok_or_else(error)?;
    let binding = run.role_sessions.get(&role).ok_or_else(error)?;
    if binding.daemon_session_uid.is_some() {
        return Ok(());
    }
    if candidates.len() != 1 || !candidates.contains(uid) {
        return Err(error());
    }
    let updated = crate::workflow::run::modify(&run_id, |r| {
        if let Some(b) = r.role_sessions.get_mut(&role) {
            if b.daemon_session_uid.is_none() {
                b.daemon_session_uid = Some(uid.into());
            }
        }
    })
    .map_err(|e| ChatError {
        code: "workflow_binding_unresolved".into(),
        message: e.to_string(),
    })?;
    let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(run) = s.workflow_runs.get_mut(&run_id) {
        if let Some(b) = run.role_sessions.get_mut(&role) {
            if b.daemon_session_uid.is_none() {
                b.daemon_session_uid = updated
                    .role_sessions
                    .get(&role)
                    .and_then(|b| b.daemon_session_uid.clone());
            }
        }
    }
    Ok(())
}

fn execute(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
    peer_pid: Option<u32>,
) -> Result<Value, ChatError> {
    // A readiness check must not take the delivery gate: plain sends are
    // deliberately allowed while another thread is publishing a wake.
    let handle = state.lock().unwrap_or_else(|p| p.into_inner()).messaging.clone();
    if super::health::messaging_store_lock(&handle).is_none() {
        return Err(super::startup::starting());
    }
    if req.method == "messaging.people" && req.params["action"] == "successor" {
        if refuse_operator_chat_write(req, peer_pid) {
            return Err(ChatError {code:"unauthorized".into(),message:OPERATOR_AGENT_SESSION_MESSAGE.into()});
        }
        return super::successors::set(state, req);
    }
    if req.method == "messaging.sync" {
        return execute_sync_admin(state, req);
    }
    // Opportunistic maintenance only. Deferred refresh is not an authority
    // fence; task monitor effects below use a locked authoritative view.
    super::tasks::refresh(state)?;
    let mut result = execute_with_freshness(state, req, false, peer_pid)?;
    if matches!(req.caller, Caller::Operator(_)) && req.params["claim_bell"] == true {
        let (handle, sync) = {
            let s = state.lock().unwrap_or_else(|p| p.into_inner());
            (s.messaging.clone(), s.messaging_sync.clone())
        };
        let remote_bell = {
            let slot = super::health::messaging_store_lock(&handle);
            slot.as_ref().is_some_and(|s| {
                !s.is_coordinator()
                    && s.cached_owner_snapshot()
                        .is_some_and(|v| v["preferences"]["bell"] == true)
            })
        };
        if remote_bell {
            if let Some(sync) = sync {
                match sync.request("owner", "sync.owner_attention", &json!({})) {
                    Ok(attention) => result["attention"] = attention,
                    Err(_) => result["attention"] = json!({"bell":false,"pending":true}),
                }
            }
        }
    }
    Ok(result)
}
fn execute_sync_admin(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Result<Value, ChatError> {
    if !matches!(req.caller, Caller::Operator(_)) {
        return Err(ChatError {
            code: "unauthorized".into(),
            message: "Messaging host administration is operator-only".into(),
        });
    }
    crate::control::operator::validate_operator(&req.caller).map_err(|e| ChatError {
        code: "unauthorized".into(),
        message: e.into(),
    })?;
    // Status is an observation only. `initialize` projects chat names into
    // the session registry and can broadcast/persist, so use the already-open
    // store directly without projecting names or taking the delivery gate.
    if req.params["action"].as_str().unwrap_or("status") == "status" {
        let handle = state.lock().unwrap_or_else(|p| p.into_inner()).messaging.clone();
        let mut slot = super::health::messaging_store_lock(&handle);
        let store = slot.as_mut().ok_or_else(super::startup::starting)?;
        return store.sync_admin(&req.params, &[]);
    }
    initialize(state)?;
    let restart = matches!(
        req.params["action"].as_str(),
        Some("enable_hub" | "join_space" | "install_seed" | "activate_replica")
    );
    if restart {
        let runtime = state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .messaging_sync
            .take();
        if let Some(runtime) = runtime {
            runtime.stop();
        }
    }
    let (handle, people) = {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        (
            s.messaging.clone(),
            super::live_sessions(&s),
        )
    };
    let result = {
        let mut slot = super::health::messaging_store_lock(&handle);
        let store = slot.as_mut().unwrap();
        let people = people
            .into_iter()
            .map(|live| Person::present_agent(store.participant_id(&live.uid), live))
            .collect::<Vec<_>>();
        store.sync_admin(&req.params, &people)
    };
    if restart {
        super::sync::start(state);
    }
    if matches!(
        req.params["action"].as_str(),
        Some("revoke" | "rotate_peer")
    ) {
        let sync = state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .messaging_sync
            .clone();
        if let (Some(sync), Some(host)) = (sync, req.params["host_id"].as_str()) {
            sync.disconnect_peer(host);
        }
    }
    result
}
/// Reads that waited this long for the store are dropped unexecuted. The MCP
/// daemon-socket timeout (30 s) is longer, so a caller still waiting gets a clear
/// retryable error instead of a timeout.
const STALE_READ_AFTER: std::time::Duration = std::time::Duration::from_secs(25);

fn shed_stale_read(method: &str, waited: std::time::Duration) -> bool {
    waited >= STALE_READ_AFTER
        && matches!(method, "messaging.read" | "messaging.dms" | "messaging.open" | "messaging.people" | "messaging.counts")
}

#[cfg(test)]
mod shed_tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn sheds_only_stale_reads() {
        assert!(shed_stale_read("messaging.read", Duration::from_secs(26)));
        assert!(!shed_stale_read("messaging.read", Duration::from_secs(5)));
        assert!(!shed_stale_read("messaging.send", Duration::from_secs(300)));
        assert!(!shed_stale_read("messaging.mark_read", Duration::from_secs(300)));
    }
}

fn execute_with_freshness(
    state: &Arc<Mutex<DaemonState>>,
    req: &Request,
    caught_up: bool,
    peer_pid: Option<u32>,
) -> Result<Value, ChatError> {
    let arrived = std::time::Instant::now();
    let s4_snapshot = match &req.caller {
        Caller::Session(c) if req.method == "messaging.send" =>
            crate::items::s4_attribution::current().0.get(&c.session_uid).cloned(),
        _ => None,
    };
    if matches!(req.caller, Caller::Operator(_)) {
        crate::control::operator::validate_operator(&req.caller).map_err(|e| ChatError {
            code: "unauthorized".into(),
            message: e.into(),
        })?;
        if refuse_operator_chat_write(req, peer_pid) {
            return Err(ChatError {
                code: "unauthorized".into(),
                message: OPERATOR_AGENT_SESSION_MESSAGE.into(),
            });
        }
    }
    let (handle, root, uid, kind, live, draining, graph, search_budget, s4_subject, org_people) = {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        let (uid, kind) = match &req.caller {
            Caller::Operator(_) => (String::new(), "owner"),
            Caller::Session(c) => {
                if !s.sessions.contains_key(&c.session_uid)
                    && !s.tui_sessions.contains_key(&c.session_uid)
                {
                    return Err(ChatError {
                        code: "unauthorized".into(),
                        message: "Messaging caller is not a registered session".into(),
                    });
                }
                let engine = s.sessions.get(&c.session_uid).map(|v| v.session_type.as_str())
                    .or_else(|| s.tui_sessions.get(&c.session_uid).and_then(|v| v.session_type.as_deref()));
                if engine == Some("bash") {
                    return Err(ChatError { code: "invalid_params".into(),
                        message: "agent_only: chat identity requires an agent; bash is a shell".into() });
                }
                (c.session_uid.clone(), "agent")
            }
        };
        let live = super::live_sessions(&s);
        let s4_subject = s.sessions.get(&uid).map(crate::items::s4_attribution::Subject::from_session);
        (
            s.messaging.clone(),
            s.messaging_root.clone(),
            uid,
            kind,
            live,
            s.draining,
            super::tasks::SessionGraph::capture(&s),
            s.config.chat_search_budget_bytes,
            s4_subject,
            if req.method == "messaging.people" {
                s.sessions.iter().filter_map(|(uid, session)| crate::assistants::of_session(session)
                    .map(|m| (uid.clone(), m.member_id))).collect::<std::collections::HashMap<_,_>>()
            } else { std::collections::HashMap::new() },
        )
    };
    let s4 = match (s4_snapshot, s4_subject) {
        (Some(evidence), Some(subject)) => {
            let claims = std::collections::HashMap::from([(uid.clone(), evidence)]);
            let subjects = std::collections::HashMap::from([(uid.clone(), subject)]);
            crate::items::s4_attribution::matching(claims, &subjects).remove(&uid)
        }
        _ => None,
    };
    if draining {
        return Err(ChatError {
            code: "draining".into(),
            message: "Daemon is restarting; retry the same request".into(),
        });
    }
    // Full-message reads advance the wake batch boundary. Serialize their
    // snapshot with publication; native adapter I/O runs outside this gate.
    let coordinates_delivery = kind != "owner"
        && (matches!(req.method.as_str(), "messaging.read" | "messaging.mark_read" | "messaging.react")
            || req.method == "messaging.follow"
                && matches!(req.params["action"].as_str(), Some("set" | "remove"))
            || req.method == "messaging.monitors"
                && matches!(
                    req.params["action"].as_str(),
                    Some("ack" | "cancel" | "cancel_all" | "dismiss")
                )
            || matches!(
                req.method.as_str(),
                "messaging.read" | "messaging.dms" | "messaging.send"
            ) && req.params["ack_receipt"].is_object());
    let delivery_gate = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .messaging_delivery
        .clone();
    let _delivery_guard =
        coordinates_delivery.then(|| delivery_gate.lock().unwrap_or_else(|p| p.into_inner()));
    let mut slot = super::health::messaging_store_lock(&handle);
    // Load shedding: a read that queued longer than the MCP client's own
    // timeout has no one waiting for it. Running it anyway (a full candidate
    // scan under the store lock) is what turned a post-restart burst into a
    // standing queue on cm-sessions on 2026-11-25. Writes are never shed.
    if shed_stale_read(req.method.as_str(), arrived.elapsed()) {
        return Err(ChatError {
            code: "busy".into(),
            message: "CM messaging on this host is overloaded; nothing changed. Retry in a few seconds.".into(),
        });
    }
    let store = slot.as_mut().ok_or_else(super::startup::starting)?;
    store.configure_search(&handle, search_budget);
    let actor = if kind == "owner" {
        "owner".into()
    } else {
        store.participant_id(&uid)
    };
    let mut people = live
        .into_iter()
        .map(|live| Person::present_agent(store.participant_id(&live.uid), live))
        .collect::<Vec<_>>();
    people.push(Person {
        id: "owner".into(),
        name: "Owner".into(),
        session_uid: String::new(),
        task: None,
        present: true,
        kind: "owner".into(),
        engine: None,
    });
    people.extend(store.remote_people());
    let p = &req.params;
    if !p.is_object() {
        return Err(ChatError {
            code: "invalid_params".into(),
            message: "Expected object parameters".into(),
        });
    }
    if p.get("from").is_some() || p.get("_authenticated_actor").is_some() {
        return Err(ChatError {
            code: "invalid_params".into(),
            message: "Sender is authenticated; do not supply from".into(),
        });
    }
    if kind == "owner"
        && !store.is_coordinator()
        && store
            .host_info(&store.daemon_id)
            .is_none_or(|h| h["owner_access"] != true || h["active"] != true)
    {
        return Err(ChatError {
            code: "unauthorized".into(),
            message: "This messaging host is not enrolled to serve Owner".into(),
        });
    }
    if req.method == "messaging.counts" { return super::task_authority::View::new(store).counts(&actor); }
    if req.method == "messaging.attention" {
        return super::task_authority::View::new(store).attention(&actor,false).map(|attention|json!({"attention":attention}));
    }
    if req.method == "messaging.mark_read" {
        let mut authority = super::task_authority::View::new(store);
        let store = &mut *authority;
        let result = store.mark_read(&actor,p,&people);
        if result.is_ok() && kind != "owner" {
            super::delivery::reconcile_session(&root,store,&uid).map_err(|e|ChatError {code:"outcome_unknown".into(),message:format!("Cursor saved; wake reconciliation needs retry: {e}")})?;
        }
        return result;
    }
    store.enroll_participants(&people)?;
    if store.sync_enabled() && store.is_coordinator() {
        let local = people
            .iter()
            .filter(|p| p.kind != "shell" && p.engine.as_deref() != Some("bash")
                && p.id.starts_with(&format!("agent:{}:", store.daemon_id)))
            .cloned()
            .collect::<Vec<_>>();
        store.register_host(&store.daemon_id.clone(), true, true, &local)?;
    }
    if req.method == "messaging.send"
        && p["origin_daemon_id"]
            .as_str()
            .is_some_and(|o| o != store.daemon_id)
    {
        match store.resolve_pinned_retry(&actor, p, &people) {
            Ok(mut value) => {
                store.decorate_sync_response(p, &mut value);
                return Ok(value);
            }
            Err(e) if e.code == "retry_origin_unavailable" && !store.is_coordinator() => {}
            Err(e) => return Err(e),
        }
    }
    let sync = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .messaging_sync
        .clone();
    if !store.is_coordinator() {
        let forward = store.needs_coordinator(&actor, &req.method, p, &people)?;
        let fresh = !caught_up && p["freshness"] == "hub" && p["cursor"].is_null();
        if let Some(sync) = &sync {
            if matches!(req.method.as_str(), "messaging.open" | "messaging.read") {
                if let Some(interest) = store.query_interest(p) {
                    sync.view(&interest);
                }
            }
        }
        if forward || fresh {
            let sync = sync.ok_or_else(|| ChatError {
                code: "coordinator_unavailable".into(),
                message: "Messaging coordinator is not connected; keep the draft and request ID"
                    .into(),
            })?;
            if kind != "owner"
                && (req.method == "session.set_name" || !store.names.contains_key(&actor))
            {
                repair_legacy_binding(state, &uid)?;
            }
            store.acknowledge(&actor, &p["ack_receipt"])?;
            let interest = store.query_interest(p);
            let mut forwarded = p.clone();
            // Local receipts are acknowledged here, never submitted as a hub cursor.
            if let Some(obj) = forwarded.as_object_mut() {
                obj.remove("ack_receipt");
            }
            if actor == "owner" && req.method == "messaging.monitor" && p["after"].is_object() {
                forwarded["after"] = store.owner_execution_position(&p["after"])?;
            }
            // A coordinated first send still gives this host a usable monitor
            // fence. Capture it before the round trip so even a fast response
            // delivered ahead of bulk history cannot be skipped.
            let submission_position = store.position_token(store.publication_position());
            // A barrier on a scoped hub backfills just this conversation; it
            // waits briefly for that history, then replies with progress.
            let history = sync.scoped().then(|| {
                let scopes = interest
                    .as_deref()
                    .filter(|i| !i.starts_with("thread:"))
                    .map(|i| store.channel_id_at_path(i).unwrap_or(i).to_owned());
                (
                    scopes.into_iter().collect(),
                    super::sync::BARRIER_HISTORY_WAIT,
                )
            });
            drop(slot);
            drop(_delivery_guard);
            if forward {
                let submitted_at = chrono::Utc::now();
                let mut result = sync.request(&actor, &req.method, &forwarded)?;
                let mut slot = super::health::messaging_store_lock(&handle);
                let store = slot.as_mut().unwrap();
                if req.method == "messaging.send" {
                    result["coordinator_position"] = result["position"].clone();
                    result["position"] = submission_position;
                    annotate_forward_delay(&mut result, submitted_at);
                }
                if let Some(o) = result.as_object_mut() {
                    o.remove("_marked_ids");
                }
                if let Some(snapshot) = result.get("owner_snapshot").cloned() {
                    store.apply_owner_snapshot(&snapshot)?;
                }
                project_names(state, store, true);
                result = store.context_response(&actor, p, result, false);
                store.decorate_sync_response(p, &mut result);
                annotate_outbox(store, &actor, &mut result);
                annotate_backfill(Some(&sync), store, p, &mut result);
                return Ok(result);
            }
            sync.request_scoped(
                &actor,
                "sync.barrier",
                &json!({"interests":interest.into_iter().collect::<Vec<_>>()}),
                history,
            )?;
            return execute_with_freshness(state, req, true, peer_pid);
        }
    }
    // These registry repairs may acquire DaemonState. Do them before taking
    // task-file authority guards; no blocking state lock is allowed inside.
    if req.method == "messaging.send" && kind != "owner" && !store.names.contains_key(&actor) {
        repair_legacy_binding(state, &uid)?;
    }
    if req.method == "session.set_name" {
        let target = p["uid"].as_str().unwrap_or(&uid);
        if kind != "owner" && target != uid {
            return Err(ChatError { code: "unauthorized".into(), message: "An agent can rename only itself".into() });
        }
        repair_legacy_binding(state, target)?;
    }
    // Display orientation loads task records. Do not reacquire task-file
    // locks while the effect guards below are held (another task may be busy).
    let continuous_orientation = (req.method == "messaging.open")
        .then(|| super::tasks::orientation(store, &graph, &uid));
    let result = {
    let mut authority = super::task_authority::View::new(store);
    let store = &mut *authority;
    match req.method.as_str() {
        "messaging.react" => store.react(&actor,p),
        "messaging.send" => {
            store.acknowledge(&actor, &p["ack_receipt"])?;
            store.send_with_attribution(&actor, &uid, kind, p, &people, s4.as_ref())
        }
        "messaging.read" => {
            // A proactive read may beat the maintenance scan. Include watch
            // hits in this snapshot so they cannot create a later duplicate wake.
            store.advance_monitors_at(chrono::Utc::now())?;
            store.read(&actor, p, &people)
        }
        "messaging.dms" => store.dms_page(&actor, p),
        "messaging.norms" => {
            if matches!(p["action"].as_str(), Some("publish" | "revert")) {
                let name = store
                    .names
                    .get(&actor)
                    .map(|n| n.name.as_str())
                    .or_else(|| {
                        people
                            .iter()
                            .find(|person| person.id == actor)
                            .map(|person| person.name.as_str())
                    })
                    .unwrap_or("Participant")
                    .to_owned();
                store.change_norms(&actor, kind, &name, p)
            } else {
                store.norms_document(&actor, p)
            }
        }
        "messaging.monitor" => store.register_monitor(&actor, p, &people),
        "messaging.monitors" => store.monitors(&actor, p),
        "messaging.follow" => store.follow(&actor, p, &people),
        "messaging.availability" => store.availability(&actor, p),
        "messaging.people" => {
            let mut value = store.people(&people);
            if let Some(items) = value.as_array_mut() {
                for item in items.iter_mut() {
                    let uid = item["session_uid"].as_str().unwrap_or_default();
                    // Remote participant IDs must never borrow a same-named
                    // local session's cached profile. The graph is host-keyed.
                    let local = item["id"] == store.participant_id(uid);
                    let member_id = local.then(|| org_people.get(uid)).flatten().cloned();
                    let member = member_id.as_deref().map(crate::items::org::cached_member_id)
                        .unwrap_or_else(|| if local { crate::items::org::cached_member(uid) } else { Value::Null });
                    item["member"] = member_id.map(Value::String).unwrap_or_else(|| member["id"].clone());
                    item["title"] = if member["title"].is_string() { json!({"untrusted_text":member["title"]}) } else { Value::Null };
                    item["team"] = member["primary_team_id"].clone();
                    if let Some(doing) = member.get("doing_now").filter(|v| !v.is_null()) {
                        item["doing_now"] = doing.clone();
                    } else if let Some(focus) = member.get("focus").filter(|v| !v.is_null()) {
                        item["doing_now"] = focus.clone();
                    }
                    item["org_source"] = json!("local_cache");
                }
                items.retain(|v| {
                    v["kind"] != "shell" && v["engine"] != "bash"
                        && (p["include_exited"] == true || v["present"] == true || v["replaced_by"].is_object())
                        && p["query"].as_str().is_none_or(|q| {
                            v.to_string().to_lowercase().contains(&q.to_lowercase())
                        })
                });
            }
            store.directory_page(&actor, p, value.as_array().cloned().unwrap_or_default())
        }
        "messaging.channels" => store.channel_action(&actor, p, &people),
        "messaging.pins" => store.pins(&actor, p, &people),
        "messaging.open" => {
            let mut query = p.clone();
            if ["channel", "dm", "conversation"]
                .iter()
                .all(|k| query.get(*k).is_none_or(Value::is_null))
            {
                query["channel"] = json!("general");
            }
            query["mark_read"] = json!(false);
            query["limit"] = json!(10);
            query["newest_first"] = json!(true);
            let recent = store.read(&actor, &query, &people)?;
            Ok(
                json!({"actor_id":actor,"daemon_id":store.daemon_id,"space_id":store.space_id,"name":store.names.get(&actor),"self":people.iter().find(|p|p.id==actor),"target":recent["target"],"norms":store.norms,"recent":recent,"dms":store.dms(&actor,true)?,"task_subscriptions":store.task_orientation(&actor),"continuous":continuous_orientation,"owner_availability":crate::owner_availability::exposure_at(&store.owner_availability, chrono::Utc::now()),"capabilities":["open","read","send","dms","people","channels","norms","monitor","monitors","follow","pins","react","mark_read","counts"],"features":["group_dms","channel_admins","pins","channel_membership","channel_mentions","channel_norms","channel_member_add","read_cursors","reactions"],"dm_max_members":32,"message_max_chars":3000}),
            )
        }
        "session.set_name" => {
            let target = p["uid"].as_str().unwrap_or(&uid);
            let target_actor = store.participant_id(target);
            let mut params = p.clone();
            params["_authenticated_actor"] = json!(actor);
            store.rename(&target_actor, target, &params)
        }
        _ => Err(ChatError {
            code: "unsupported_feature".into(),
            message: "Messaging method not implemented".into(),
        }),
    }
    };
    if req.method == "messaging.read"
        && ["sender", "query"].iter().any(|key| p.get(key).is_some_and(|v| !v.is_null()))
    {
        if let Err(error) = store.start_search_worker(&handle) {
            eprintln!("cm messaging: could not start search worker: {error}");
        }
    }
    let result = match result {
        Err(e) if e.code == "search_indexing" => Ok(json!({"items":[], "indexing":true,
            "retry_after":1,"partial_scope":p["channel"] == "*" || p["inbox"] == true || p["dms"] == true,
            "next_cursor":p["cursor"], "search_truncated":false})),
        result => result,
    };
    project_names(state, store, true);
    // Reacquire after the registry projection. Keep read/cancel boundaries and
    // response monitor visibility under current authority too, without holding
    // file guards over the state lock above or any remote forwarding earlier.
    let mut authority = super::task_authority::View::new(store);
    let store = &mut *authority;
    let mut retraction_note = None;
    // A bulk mark settles pending wakes for every message it marked, exactly
    // like supplying those messages in a page would.
    let mut result = result.map(|mut value| {
        if let Some(ids) = value.as_object_mut().and_then(|o| o.remove("_marked_ids")) {
            value["items"] = json!(ids
                .as_array()
                .into_iter()
                .flatten()
                .map(|id| json!({"id":id}))
                .collect::<Vec<_>>());
        }
        value
    });
    if kind != "owner" && req.method == "messaging.read" {
        if let Ok(value) = &result {
            if let Err(error) = super::delivery::read_boundary(store, &uid, value) {
                eprintln!("cm messaging: wake read boundary: {error}");
                retraction_note = Some("Messages supplied, but the notification boundary could not be saved; retry the read.".into());
            }
        }
    }
    if p.get("mark_read_before").is_some_and(|v| !v.is_null()) {
        result = result.map(|mut value| {
            if let Some(o) = value.as_object_mut() {
                o.remove("items");
            }
            value
        });
    }
    if coordinates_delivery {
        if let Err(error) = super::delivery::reconcile_session(&root, store, &uid) {
            eprintln!("cm messaging: pending wake reconciliation: {error}");
            retraction_note = Some(format!(
                "Change saved, but a queued hook could not yet be retracted: {error}"
            ));
        }
    }
    result.map(|value| {
        if !req.method.starts_with("messaging.") {
            return value;
        }
        let mut value = store.context_response(&actor, p, value, req.method == "messaging.open");
        value["monitor_status"] = if kind == "owner" && !store.is_coordinator() {
            store
                .cached_owner_snapshot()
                .map(|s| s["monitor_status"].clone())
                .unwrap_or(json!({"state":"uncached","execution_host":store.coordinator_id()}))
        } else {
            // Read receipts lower the outstanding count; make sure they are
            // loaded even for methods that never touched them.
            if let Err(error) = store.load_reads(&actor) {
                eprintln!("cm messaging: load read receipts: {error}");
            }
            store.monitor_status(&actor)
        };
        store.decorate_sync_response(p, &mut value);
        annotate_outbox(store, &actor, &mut value);
        annotate_backfill(sync.as_ref(), store, p, &mut value);
        if req.method == "messaging.read" {
            super::delivery::annotate_conversations(store, &mut value);
        }
        if let Some(note) = retraction_note {
            value["delivery_note"] = json!(note);
        }
        if kind == "owner" {
            match store.attention(
                &actor,
                p["claim_bell"] == true && (store.is_coordinator() || !store.sync_enabled()),
            ) {
                Ok(attention) => value["attention"] = attention,
                Err(error) => value["attention"] = json!({"error":error.to_string()}),
            }
        }
        value
    })
}

/// A send executed on the hub is stamped with the hub's `created_at`. Tell the
/// sender when it submitted and, when the hub stamped it more than a minute
/// later (a stalled link), by how much: `created_at` stays authoritative.
fn annotate_forward_delay(result: &mut Value, submitted_at: chrono::DateTime<chrono::Utc>) {
    if !result.is_object() {
        return;
    }
    result["submitted_at"] = json!(submitted_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    let created = result["created_at"]
        .as_str()
        .or_else(|| result["event"]["created_at"].as_str())
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok());
    if let Some(created) = created {
        let delay = (created.with_timezone(&chrono::Utc) - submitted_at).num_seconds();
        if delay > 60 {
            result["delay_s"] = json!(delay);
            result["delay_note"] = json!(format!("The hub stamped this message {delay}s after you submitted it; its created_at is the authoritative send time"));
        }
    }
}

/// Own messages still waiting for the hub (`pending_sync`), on every messaging
/// response, so a stalled link is visible to the sender rather than silent.
/// Only scanned when the replica reports anything pending at all.
fn annotate_outbox(store: &Store, actor: &str, value: &mut Value) {
    if !value.is_object() || value["sync"]["pending"].as_u64().unwrap_or(0) == 0 {
        return;
    }
    if let Some(outbox) = store.outbox_status(actor) {
        value["outbox"] = outbox;
    }
}

/// Report a conversation whose history is still arriving from the hub, so a
/// client can say "fetching history N/M" instead of "not cached". Applies to
/// scoped-backfill hub connections only; older hubs report coverage as before.
fn annotate_backfill(
    sync: Option<&Arc<super::sync::Runtime>>,
    store: &Store,
    p: &Value,
    value: &mut Value,
) {
    let Some(sync) = sync.filter(|s| s.scoped()) else {
        return;
    };
    if !value.is_object() || store.is_coordinator() {
        return;
    }
    let Some(interest) = store.query_interest(p).filter(|i| !i.starts_with("thread:")) else {
        return;
    };
    let scope = store.channel_id_at_path(&interest).unwrap_or(&interest);
    let backfill = match sync.backfill_status(scope) {
        Some(b) => json!({"state":"fetching","done":b.done,"total":b.total}),
        // Reading an uncovered channel registers interest; the hub starts its
        // backfill within a round trip.
        None if value["cache"]["status"] == "partial"
            && store.channel_path_of(scope).is_some()
            && sync.connected.load(std::sync::atomic::Ordering::Acquire) =>
        {
            json!({"state":"requested"})
        }
        None => return,
    };
    value["cache"]["status"] = json!("backfilling");
    value["cache"]["backfill"] = backfill;
    if value.get("coverage").is_some() {
        value["coverage"] = json!("backfilling");
    }
    if let Some(recent) = value.get_mut("recent") {
        annotate_backfill(Some(sync), store, p, recent);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proc_fixture(root: &std::path::Path, pid: u32, environ: &[u8], ppid: u32) {
        let dir = root.join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("environ"), environ).unwrap();
        std::fs::write(dir.join("status"), format!("Name:\ttest\nPPid:\t{ppid}\n")).unwrap();
    }

    #[test]
    fn operator_chat_write_is_refused_for_agent_ancestry() {
        let proc_root = tempfile::tempdir().unwrap();
        proc_fixture(
            proc_root.path(),
            42,
            b"PATH=/bin\0CM_TUI_SESSION_ID=session-42\0",
            7,
        );
        proc_fixture(proc_root.path(), 7, b"PATH=/bin\0", 0);
        let req = Request {
            id: "guard".into(),
            caller: Caller::operator("operator-token"),
            method: "messaging.send".into(),
            params: json!({"channel":"general","body":"spoof"}),
        };
        assert!(refuse_operator_chat_write_at(&req, Some(42), proc_root.path()));
    }

    #[test]
    fn operator_chat_write_without_agent_ancestry_is_allowed() {
        let proc_root = tempfile::tempdir().unwrap();
        proc_fixture(proc_root.path(), 42, b"PATH=/bin\0", 7);
        proc_fixture(proc_root.path(), 7, b"PATH=/bin\0", 0);
        let req = Request {
            id: "guard".into(),
            caller: Caller::operator("operator-token"),
            method: "messaging.send".into(),
            params: json!({"channel":"general","body":"owner"}),
        };
        assert!(!refuse_operator_chat_write_at(&req, Some(42), proc_root.path()));
    }

    #[test]
    fn unreadable_operator_peer_ancestry_is_allowed() {
        let proc_root = tempfile::tempdir().unwrap();
        let req = Request {
            id: "guard".into(),
            caller: Caller::operator("operator-token"),
            method: "messaging.send".into(),
            params: json!({"channel":"general","body":"owner"}),
        };
        assert!(!refuse_operator_chat_write_at(&req, Some(42), proc_root.path()));
    }

    #[test]
    fn operator_chat_write_guard_covers_mutations_but_not_reads() {
        let writes = [
            ("messaging.people", json!({"action":"successor"})),
            ("messaging.send", json!({})),
            ("messaging.react", json!({})),
            ("messaging.pins", json!({"action":"set"})),
            ("messaging.channels", json!({"action":"update"})),
            ("messaging.norms", json!({"action":"publish"})),
            ("messaging.follow", json!({"action":"set"})),
            ("messaging.monitor", json!({})),
            ("messaging.monitors", json!({"action":"cancel"})),
            ("messaging.availability", json!({"action":"set"})),
            ("messaging.mark_read", json!({})),
            ("session.set_name", json!({})),
        ];
        for (method, params) in writes {
            let req = Request {
                id: "guard".into(),
                caller: Caller::operator("operator-token"),
                method: method.into(),
                params,
            };
            assert!(operator_chat_write(&req), "{method}");
        }
        let req = Request {
            id: "guard".into(),
            caller: Caller::operator("operator-token"),
            method: "messaging.read".into(),
            params: json!({"channel":"general"}),
        };
        assert!(!operator_chat_write(&req));
    }

    #[test]
    fn forwarded_send_reports_submission_time_and_hub_delay() {
        let submitted = chrono::DateTime::parse_from_rfc3339("2026-10-06T15:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let mut prompt = json!({"created_at":"2026-10-06T15:00:02.000Z"});
        annotate_forward_delay(&mut prompt, submitted);
        assert_eq!(prompt["submitted_at"], "2026-10-06T15:00:00.000Z");
        assert!(prompt.get("delay_s").is_none());
        // Older hubs only carry created_at inside the event.
        let mut stalled = json!({"event":{"created_at":"2026-10-06T15:40:00.000Z"}});
        annotate_forward_delay(&mut stalled, submitted);
        assert_eq!(stalled["delay_s"], 2400);
        assert!(stalled["delay_note"].as_str().unwrap().contains("authoritative"));
    }
    fn setup(root: &std::path::Path) -> Arc<Mutex<DaemonState>> {
        let state = uninitialized(root);
        super::super::startup::open_for_test(&state).unwrap();
        state
    }
    fn uninitialized(root: &std::path::Path) -> Arc<Mutex<DaemonState>> {
        let mut state = DaemonState::default();
        state.messaging_root = root.into();
        for uid in ["a", "b", "outsider"] {
            state.tui_sessions.insert(
                uid.into(),
                serde_json::from_value(
                    json!({"uid":uid,"label":"default","task_id":format!("task-{uid}")}),
                )
                .unwrap(),
            );
        }
        Arc::new(Mutex::new(state))
    }
    fn call(
        state: &Arc<Mutex<DaemonState>>,
        uid: &str,
        method: &str,
        p: Value,
    ) -> Result<Value, ChatError> {
        execute(
            state,
            &Request {
                id: "rpc-test".into(),
                caller: Caller::session(uid),
                method: format!("messaging.{method}"),
                params: p,
            },
            None,
        )
    }
    #[test]
    fn successor_writes_require_authenticated_global_and_keep_closed_people_visible() {
        let root = tempfile::tempdir().unwrap();
        let state = setup(root.path());
        {
            let mut s = state.lock().unwrap();
            s.config.api_url = "http://127.0.0.1:1".into();
            s.config.api_token = "test-only".into();
        }
        for who in ["a","b"] {
            call(&state,who,"send",json!({"channel":"general","body":"ready","name":format!("Agent-{who}"),"request_id":format!("name-{who}")})).unwrap();
        }
        let request = json!({"action":"successor","participant":"Agent-b","successor":"Agent-a","note":"replacement","request_id":"replace-b","global_perms":true});
        assert_eq!(call(&state,"a","people",request.clone()).unwrap_err().code,"unauthorized");
        state.lock().unwrap().tui_sessions.get_mut("a").unwrap().global_perms = true;
        call(&state,"a","people",request.clone()).unwrap();
        state.lock().unwrap().tui_sessions.remove("b");
        let page = call(&state,"a","people",json!({"query":"Agent-b"})).unwrap();
        let old = &page["items"][0];
        assert_eq!(old["present"],false);
        assert_eq!(old["replaced_by"]["name"],"Agent-a");
        assert_eq!(old["final_note"]["untrusted_text"],"replacement");
        let mut profile=json!({"member":{"id":"mem-old","main":{"pid":old["id"],"id":42}},
            "participants":[{"pid":old["id"]}],"evidence":{"pid":old["id"],"id":"evidence"}});
        super::super::successors::decorate_member(&state,&mut profile);
        assert_eq!(profile["member"]["id"],"mem-old");
        assert_eq!(profile["member"]["main"]["id"],42);
        assert_eq!(profile["member"]["replaced_by"]["name"],"Agent-a");
        assert_eq!(profile["participants"][0]["replaced_by"]["name"],"Agent-a");
        assert!(profile["evidence"]["replaced_by"].is_null());
        state.lock().unwrap().tui_sessions.get_mut("a").unwrap().global_perms = false;
        call(&state,"a","people",request).unwrap(); // accepted retry survives authority changes
    }
    fn dispatched(state: &Arc<Mutex<DaemonState>>, caller: Caller, method: &str, p: Value) -> Value {
        let r = dispatch(state, &Request { id: "rpc-test".into(), caller, method: format!("messaging.{method}"), params: p });
        assert!(r.ok, "{method}: {:?}", r.error);
        r.result.unwrap()
    }

    /// Names reach every workspace row of their session in one pass, rows of
    /// other sessions keep their labels, and a repeat projection with nothing
    /// new neither rebroadcasts nor rewrites the stored record.
    #[test]
    fn project_names_labels_workspace_rows_once_and_is_quiet_when_unchanged() {
        let root = tempfile::tempdir().unwrap();
        let state = setup(root.path());
        {
            let mut st = state.lock().unwrap();
            for (ws, uids) in [("w1", ["a", "b"]), ("w2", ["a", "outsider"])] {
                let sessions = uids.iter().map(|uid| serde_json::from_value(json!({"uid":uid,"label":"old","session_type":"claude-code","transcript_id":null})).unwrap()).collect();
                st.workspaces.insert(ws.into(), crate::manifest::ManifestWorkspace { id: ws.into(), sessions, ..Default::default() });
            }
        }
        call(&state, "a", "send", json!({"channel":"general","name":"Scout","body":"Hi","request_id":"pn-a"})).unwrap();
        call(&state, "b", "send", json!({"channel":"general","name":"Ranger","body":"Hi","request_id":"pn-b"})).unwrap();
        let (rx, _guard) = {
            let st = state.lock().unwrap();
            let label = |ws: &str, i: usize| st.workspaces[ws].sessions[i].label.clone();
            assert_eq!(label("w1", 0), "Scout");
            assert_eq!(label("w2", 0), "Scout");
            assert_eq!(label("w1", 1), "Ranger");
            assert_eq!(label("w2", 1), "old");
            assert_eq!(st.tui_sessions["a"].label.as_deref(), Some("Scout"));
            st.manifest_watcher.subscribe()
        };
        let handle = state.lock().unwrap().messaging.clone();
        let slot = super::super::health::messaging_store_lock(&handle);
        let store = slot.as_ref().unwrap();
        project_names(&state, store, true);
        assert!(rx.try_recv().is_err(), "unchanged names must not rebroadcast");
        state.lock().unwrap().workspaces.get_mut("w2").unwrap().sessions[0].label = "revived".into();
        project_names(&state, store, true);
        assert_eq!(state.lock().unwrap().workspaces["w2"].sessions[0].label, "Scout");
    }

    #[test]
    fn sync_status_is_read_only_and_never_projects_names() {
        let root = tempfile::tempdir().unwrap();
        let state = setup(root.path());
        call(&state, "a", "send", json!({"channel":"general", "name":"Named Scout", "body":"Ready", "request_id":"status-name"})).unwrap();
        let manifest = root.path().join("daemon-sessions.json");
        std::fs::write(&manifest, b"unchanged manifest sentinel").unwrap();
        let (rx, _guard, delivery) = {
            let mut st = state.lock().unwrap();
            st.messaging_names.remove("a");
            st.tui_sessions.get_mut("a").unwrap().label = Some("old label".into());
            st.daemon_sessions_path = Some(manifest.clone());
            st.messaging_registry_restored = true;
            let (rx, guard) = st.manifest_watcher.subscribe();
            (rx, guard, st.messaging_delivery.clone())
        };
        let delivery_guard = delivery.lock().unwrap();
        let req = |params| Request { id:"status".into(), caller:Caller::operator("t"), method:"messaging.sync".into(), params };
        for params in [json!({}), json!({"action":"status"})] {
            let result = execute_sync_admin(&state, &req(params)).unwrap();
            assert!(result["sync"]["role"].is_string());
            assert!(result["descriptor"].is_object());
        }
        drop(delivery_guard);
        let st = state.lock().unwrap();
        assert!(!st.messaging_names.contains_key("a"));
        assert_eq!(st.tui_sessions["a"].label.as_deref(), Some("old label"));
        assert!(rx.try_recv().is_err());
        assert_eq!(std::fs::read(&manifest).unwrap(), b"unchanged manifest sentinel");
        drop(st);
        let denied = execute_sync_admin(&state, &Request { id:"denied".into(), caller:Caller::session("a"), method:"messaging.sync".into(), params:json!({}) });
        assert_eq!(denied.unwrap_err().code, "unauthorized");
    }

    /// A maintenance notice is silent on healthy chat, and each call stamps
    /// the caller's last chat use.
    #[test]
    fn chat_responses_are_quiet_while_a_notice_is_in_force_and_chat_is_healthy() {
        let root = tempfile::tempdir().unwrap();
        let state = setup(root.path());
        let a = || Caller::session("a");
        let send = |key: &str| json!({"channel":"general","body":"hi","name":"Maint Scout","request_id":key});
        for (method, p) in [("open", json!({})), ("read", json!({"channel":"general"})), ("send", send("s1"))] {
            assert!(dispatched(&state, a(), method, p).get("maintenance").is_none(), "{method}: no notice, no field");
        }
        assert!(state.lock().unwrap().last_chat_at.contains_key("a"));
        crate::maintenance::apply_local(root.path(), &json!({"action":"set","reason":"CM redeploy"}), chrono::Utc::now()).unwrap();
        for (method, p) in [("open", json!({})), ("read", json!({"channel":"general"})), ("send", send("s2"))] {
            let v = dispatched(&state, a(), method, p);
            assert!(v.get("maintenance").is_none(), "{method}: {v}");
        }
        // Operator (TUI) reads are unchanged.
        assert!(dispatched(&state, Caller::operator("t"), "read", json!({"channel":"general"})).get("maintenance").is_none());
        crate::maintenance::apply_local(root.path(), &json!({"action":"clear"}), chrono::Utc::now()).unwrap();
        assert!(dispatched(&state, a(), "open", json!({})).get("maintenance").is_none());
    }

    /// While local messaging is still opening, the refusal and the
    /// maintenance line both say nothing was sent; a store stuck for 10
    /// minutes reads as a local failure.
    #[test]
    fn messaging_starting_reads_as_a_plain_explanation() {
        let root = tempfile::tempdir().unwrap();
        let state = uninitialized(root.path());
        assert_eq!(crate::maintenance::field_for(&state), None, "no opener yet: nothing to say");
        state.lock().unwrap().messaging_opening_since = Some(std::time::Instant::now());
        let r = dispatch(&state, &Request { id: "x".into(), caller: Caller::session("a"), method: "messaging.open".into(), params: json!({}) });
        let e = r.error.unwrap();
        assert!(e.message.starts_with("messaging_starting: CM messaging on this host is still starting"), "{}", e.message);
        assert!(e.message.contains("retry the same request"), "{}", e.message);
        // Sends are refused, not queued: the line says so and blames no hub.
        let line = crate::maintenance::field_for(&state).unwrap();
        assert!(line.starts_with("CM messaging on this host is still starting") && !line.contains("saved"), "{line}");
        state.lock().unwrap().messaging_opening_since = Some(std::time::Instant::now() - std::time::Duration::from_secs(11 * 60));
        assert!(crate::maintenance::field_for(&state).unwrap().contains("failed to start"));
    }

    #[test]
    fn deploy_startup_and_drain_refusals_return_retry_notice_then_same_id_sends_once() {
        let root = tempfile::tempdir().unwrap();
        let state = uninitialized(root.path());
        let guard = crate::maintenance::begin_deploy(&state).unwrap();
        let params = json!({"channel":"general","name":"Continuity Scout","body":"once","request_id":"deploy-same-id"});
        let refused = dispatched(&state, Caller::session("a"), "send", params.clone());
        assert_eq!(refused["status"], "temporarily_unavailable");
        assert_eq!(refused["delivery_status"], "not_sent");
        assert_eq!(refused["request_id"], "deploy-same-id");
        assert!(refused.get("event").is_none());
        super::super::startup::open_for_test(&state).unwrap();
        state.lock().unwrap().draining = true;
        let refused = dispatched(&state, Caller::session("a"), "send", params.clone());
        assert_eq!(refused["delivery_status"], "not_sent");
        state.lock().unwrap().draining = false;
        drop(guard);
        let sent = dispatched(&state, Caller::session("a"), "send", params.clone());
        let again = dispatched(&state, Caller::session("a"), "send", params);
        assert_eq!(sent["event"]["id"], again["event"]["id"]);
        assert!(sent["event"]["id"].is_string());
        assert!(sent.get("notice").is_none());
        let read = call(&state, "a", "read", json!({"channel":"general"})).unwrap();
        assert_eq!(read["items"].as_array().unwrap().iter().filter(|m| m["body"] == "once").count(), 1);
    }

    /// The board's New DM picker leaves out bash sessions, which have no
    /// agent to read a DM, so the directory reports each session's engine.
    #[test]
    fn people_report_each_live_sessions_engine() {
        let _env = crate::test_support::env_lock();
        let root = tempfile::tempdir().unwrap();
        let state = setup(root.path());
        crate::items::org::reset_cache_for_test();
        crate::items::org::absorb_reply(&json!({"org":{"members":{"a":{
            "id":"mem_a","title":"Lead title","primary_team_id":"team_a","acting_as":"main",
            "doing_now":[{"title":{"untrusted_text":"Current parser work"}}]
        }}}}), 1_700_000_000.0);
        {
            let mut s = state.lock().unwrap();
            for (uid, engine) in [("a", "claude"), ("b", "codex"), ("sh", "bash")] {
                s.tui_sessions.insert(
                    uid.into(),
                    serde_json::from_value(json!({"uid":uid,"label":uid,"type":engine})).unwrap(),
                );
            }
        }
        let page = call(&state, "a", "people", json!({})).unwrap();
        let engine = |uid: &str| {
            page["items"].as_array().unwrap().iter()
                .find(|p| p["session_uid"] == uid)
                .map(|p| p["engine"].clone())
                .unwrap()
        };
        assert_eq!(engine("a"), "claude-code", "the TUI's `claude` is the daemon's `claude-code`");
        assert_eq!(engine("b"), "codex");
        assert!(!page["items"].as_array().unwrap().iter().any(|p| p["session_uid"] == "sh"));
        let a = page["items"].as_array().unwrap().iter().find(|p|p["session_uid"] == "a").unwrap();
        assert_eq!(a["member"], "mem_a");
        assert_eq!(a["title"], json!({"untrusted_text":"Lead title"}));
        assert_eq!(a["team"], "team_a");
        assert_eq!(a["doing_now"][0]["title"], json!({"untrusted_text":"Current parser work"}));
        crate::items::org::reset_cache_for_test();
        let refusal = call(&state, "sh", "open", json!({})).unwrap_err();
        assert!(refusal.message.contains("bash is a shell"));
        let target = { let slot = state.lock().unwrap().messaging.clone(); let s = slot.lock().unwrap(); s.as_ref().unwrap().participant_id("sh") };
        let refusal = call(&state, "a", "send", json!({"dm":target,"body":"work","request_id":"shell-dm"})).unwrap_err();
        assert!(refusal.message.contains("bash is a shell"));
        assert_eq!(engine("outsider"), Value::Null, "an unknown engine is omitted, not guessed");
    }
    #[test]
    fn cursor_and_reaction_rpcs_use_the_authenticated_reader_and_return_counts() {
        let root = tempfile::tempdir().unwrap();
        let state = setup(root.path());
        call(&state,"b","send",json!({"channel":"general","body":"Here","name":"Bravo","request_id":"claim"})).unwrap();
        let actor=call(&state,"b","open",json!({"channel":"general"})).unwrap()["actor_id"].clone();
        let sent=call(&state,"a","send",json!({"channel":"general","body":"Review","name":"Alpha","request_id":"review","mentions":[actor]})).unwrap();
        assert_eq!(call(&state,"b","counts",json!({})).unwrap()["mentions"],1);
        let preview=call(&state,"b","read",json!({"channel":"general","mark_read":false})).unwrap();
        assert!(preview["items"].as_array().unwrap().iter().any(|v|v["id"]==sent["event_id"] && v["read"]==false));
        let reaction=call(&state,"b","react",json!({"message_id":sent["event_id"],"emoji":"✅","request_id":"ack"})).unwrap();
        assert_eq!(reaction["reactions"]["✅"]["mine"],true);
        assert_eq!(reaction["counts"]["mentions"],0);
        let marked=call(&state,"b","mark_read",json!({"channel":"general"})).unwrap();
        assert_eq!(marked["changed"],false);
        assert_eq!(marked["read_cursor"]["event_id"],sent["event_id"]);
        assert!(call(&state,"b","counts",json!({"from":"owner"})).is_err());
    }

    #[test]
    fn messaging_full_read_covers_unscanned_watch_but_preview_and_invalid_read_do_not() {
        let root = tempfile::tempdir().unwrap();
        let state = setup(root.path());
        call(
            &state,
            "b",
            "monitor",
            json!({"scope":{"channel":"general"},"mode":"continuous","confirm":true,"reason":"test coverage","request_id":"watch"}),
        )
        .unwrap();
        call(
            &state,
            "a",
            "send",
            json!({"channel":"general","name":"Publisher","body":"Ready","request_id":"one"}),
        )
        .unwrap();
        call(&state, "b", "open", json!({"channel":"general"})).unwrap();
        assert!(call(
            &state,
            "b",
            "read",
            json!({"channel":"general","cursor":{"invalid":true}})
        )
        .is_err());
        use sha2::Digest;
        let uid_hash = format!("{:x}", sha2::Sha256::digest(b"b"));
        let ledger = root
            .path()
            .join("messages/main/_delivery")
            .join(format!("{uid_hash}.json"));
        // Neither a preview nor a failed read releases a wake.
        if ledger.exists() {
            let q: Value = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
            assert!(q["batches"]
                .as_array()
                .unwrap()
                .iter()
                .all(|b| b["checked"].as_array().unwrap().is_empty()));
        }
        let page = call(
            &state,
            "b",
            "read",
            json!({"inbox":true,"unread_only":true}),
        )
        .unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        assert_eq!(page["items"][0]["read"], false);
        let q: Value = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
        assert_eq!(q["batches"][0]["released"], true);
        assert_eq!(q["batches"][0]["checked"].as_array().unwrap().len(), 1);
        // The watch result and unread message survive the notification boundary.
        assert_eq!(page["monitor_status"]["unacknowledged"], 1);
        assert_eq!(
            call(
                &state,
                "b",
                "read",
                json!({"inbox":true,"unread_only":true})
            )
            .unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    #[test]
    fn mark_read_before_clears_backlog_monitor_count_and_pending_wakes() {
        let root = tempfile::tempdir().unwrap();
        let state = setup(root.path());
        let b_id = call(&state, "b", "open", json!({})).unwrap()["actor_id"].clone();
        call(&state, "b", "send", json!({"channel":"general","name":"Reader","body":"here","request_id":"hello"})).unwrap();
        call(&state, "b", "monitor", json!({"scope":{"dms":true},"mode":"continuous","request_id":"dm-watch"})).unwrap();
        let mut times = vec![];
        for (i, name) in [(1, Some("Publisher")), (2, None), (3, None)] {
            let mut q = json!({"dm":b_id,"body":format!("update {i}"),"request_id":format!("dm-{i}")});
            if let Some(n) = name {
                q["name"] = json!(n);
            }
            times.push(call(&state, "a", "send", q).unwrap()["created_at"].as_str().unwrap().to_owned());
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let before = call(&state, "b", "monitors", json!({})).unwrap();
        assert_eq!(before["monitor_status"]["unacknowledged"], 3);
        // Everything created before the third message is marked in one call.
        let marked = call(&state, "b", "read", json!({"inbox":true,"mark_read_before":times[2]})).unwrap();
        assert_eq!(marked["marked"], 2);
        assert_eq!(marked["monitors_advanced"], 1);
        assert!(marked["items"].is_null() && marked.get("_marked_ids").is_none());
        assert_eq!(marked["monitor_status"]["unacknowledged"], 1);
        let rest = call(&state, "b", "read", json!({"inbox":true,"unread_only":true})).unwrap();
        assert_eq!(rest["items"].as_array().unwrap().len(), 1);
        assert_eq!(rest["items"][0]["body"], "update 3");
        // Pending wakes for the marked messages were settled like a read.
        use sha2::Digest;
        let uid_hash = format!("{:x}", sha2::Sha256::digest(b"b"));
        let ledger = root.path().join("messages/main/_delivery").join(format!("{uid_hash}.json"));
        let q: Value = serde_json::from_slice(&std::fs::read(&ledger).unwrap()).unwrap();
        let checked: usize = q["batches"].as_array().unwrap().iter()
            .map(|b| b["checked"].as_array().unwrap().len()).sum();
        assert!(checked >= 2, "{q}");
        // Acknowledging the last page lowers the watch count too: reading is
        // enough, no separate monitor receipt needed.
        let after = call(&state, "b", "read", json!({"inbox":true,"unread_only":true,"ack_receipt":rest["receipt"]})).unwrap();
        assert!(after["items"].as_array().unwrap().is_empty());
        assert_eq!(after["monitor_status"]["unacknowledged"], 0);
        // Only inbox/dms reads accept the bulk mark.
        assert_eq!(call(&state, "b", "read", json!({"channel":"general","mark_read_before":times[2]})).unwrap_err().code, "invalid_target");
    }
    #[test]
    fn messaging_channel_norms_authentication_and_scoped_context_through_rpc() {
        let root = tempfile::tempdir().unwrap();
        let state = setup(root.path());
        call(&state,"a","channels",json!({"action":"create","path":"norms-rpc","request_id":"new"})).unwrap();
        let global = call(&state,"a","norms",json!({})).unwrap()["revision"].clone();
        let initial = call(&state,"b","norms",json!({"channel":"norms-rpc"})).unwrap();
        let scope = initial["scope"].as_str().unwrap();
        let p = json!({"action":"publish","channel":"norms-rpc","expected_revision":initial["revision"],"text":"Local agreement.","summary":"Agreement","request_id":"rules","role":"admin","created_by":"owner"});
        assert_eq!(call(&state,"b","norms",p.clone()).unwrap_err().code,"unauthorized");
        let changed = call(&state,"a","norms",p).unwrap();
        let opened = call(&state,"b","open",json!({"channel":"norms-rpc"})).unwrap();
        assert_eq!(opened["channel_norms"]["text"],"Local agreement.");
        assert_eq!(opened["context_status"]["current"][scope],changed["revision"]);
        assert_eq!(opened["context_status"]["current"]["global"],global);
        assert_eq!(opened["target"]["joined"],false); // Public context does not join.
        call(&state,"b","channels",json!({"action":"join","path":"norms-rpc","request_id":"join"})).unwrap();
        let sent = call(&state,"b","send",json!({"channel":"norms-rpc","body":"Acknowledged","name":"Reader","request_id":"send","norms_seen":{"global":global,(scope):changed["revision"]}})).unwrap();
        assert_eq!(sent["context_status"]["changed"],false);
        assert!(sent["event_id"].is_string());
    }
    #[test]
    fn messaging_channel_admin_uses_authenticated_caller_not_supplied_roles() {
        let root = tempfile::tempdir().unwrap();
        let state = setup(root.path());
        let channel = call(
            &state,
            "a",
            "channels",
            json!({"action":"create","path":"roles","request_id":"create"}),
        )
        .unwrap()["channel"]
            .clone();
        let p = json!({"action":"update","path":"roles","description":"Hijack","admins":[],"created_by":"owner","role":"admin","expected_revision":channel["revision"],"request_id":"bad"});
        assert_eq!(
            call(&state, "b", "channels", p).unwrap_err().code,
            "unauthorized"
        );
        let opened = call(&state, "b", "open", json!({"channel":"roles"})).unwrap();
        assert_eq!(opened["target"]["can_edit"], false);
        assert_eq!(opened["target"]["created_by"], channel["created_by"]);
    }
    #[test]
    fn messaging_search_spawn_failure_never_fails_or_restarts_on_ordinary_rpc() {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        let handle = state.lock().unwrap().messaging.clone();
        handle.lock().unwrap().as_mut().unwrap().fail_search_spawn_for_test(true);
        call(&state, "a", "send", json!({"channel":"general","name":"Search Builder","body":"first verdict","request_id":"first"})).unwrap();
        let q = json!({"channel":"general","query":"verdict"});
        assert_eq!(call(&state, "b", "read", q.clone()).unwrap()["indexing"], true);
        assert_eq!(handle.lock().unwrap().as_mut().unwrap().fail_search_spawn_for_test(true), 1);
        let sent = call(&state, "a", "send", json!({"channel":"general","body":"second verdict","request_id":"second"})).unwrap();
        let page = call(&state, "b", "read", json!({"channel":"general"})).unwrap();
        assert!(page["items"].as_array().unwrap().iter().any(|e| e["id"] == sent["event_id"]));
        assert_eq!(handle.lock().unwrap().as_mut().unwrap().fail_search_spawn_for_test(false), 1,
            "non-search RPCs must not even attempt to start the queued worker");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let page = call(&state, "b", "read", q.clone()).unwrap();
            if page["indexing"] != true {
                assert_eq!(page["items"].as_array().unwrap().len(), 2);
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    #[test]
    fn messaging_search_build_keeps_sends_and_retry_responsive() {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        call(&state, "a", "send", json!({"channel":"general","name":"Search Builder","body":"first verdict","request_id":"first"})).unwrap();
        let handle = state.lock().unwrap().messaging.clone();
        let (entered, release) = handle.lock().unwrap().as_mut().unwrap().pause_search_for_test();
        let q = json!({"channel":"general","query":"verdict"});
        let pending = call(&state, "b", "read", q.clone()).unwrap();
        assert_eq!(pending["indexing"], true);
        assert_eq!(pending["retry_after"], 1);
        entered.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        // The worker is suspended mid-build until release, making this a
        // deterministic concurrency check rather than a race with a tiny index.
        let (tx, rx) = std::sync::mpsc::channel();
        let clone = state.clone();
        let sender = std::thread::spawn(move || {
            tx.send(call(&clone, "a", "send", json!({"channel":"general","body":"delta verdict","request_id":"delta"}))).unwrap();
        });
        let sent = rx.recv_timeout(std::time::Duration::from_secs(2)).expect("send blocked on cold search").unwrap();
        sender.join().unwrap();
        assert_eq!(call(&state, "b", "read", q.clone()).unwrap()["indexing"], true);
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let page = loop {
            match call(&state, "b", "read", q.clone()) {
                Ok(page) if page["indexing"] == true => {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(page) => break page,
                Err(e) => panic!("{e}"),
            }
        };
        assert_eq!(page["items"].as_array().unwrap().len(), 2);
        assert!(page["items"].as_array().unwrap().iter().any(|e| e["id"] == sent["event_id"]));
    }
    #[test]
    fn messaging_reads_and_cancellation_serialize_with_wake_publication_but_sends_do_not() {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        let monitor = call(
            &state,
            "b",
            "monitor",
            json!({"scope":{"channel":"general"},"request_id":"watch"}),
        )
        .unwrap();
        let gate = state.lock().unwrap().messaging_delivery.clone();
        let guard = gate.lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let clone = state.clone();
        let reader = std::thread::spawn(move || {
            tx.send(call(&clone, "a", "read", json!({"channel":"general"})))
                .unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "Read crossed an in-progress wake publication boundary"
        );
        let read_rx = rx;
        let (tx, rx) = std::sync::mpsc::channel();
        let clone = state.clone();
        let sender = std::thread::spawn(move || {
            tx.send(call(&clone,"a","send",json!({"channel":"general","name":"Boundary Builder","body":"Ready","request_id":"send"}))).unwrap();
        });
        assert!(rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("A send waited for PTY delivery")
            .is_ok());
        sender.join().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let clone = state.clone();
        let canceller = std::thread::spawn(move || {
            tx.send(call(
                &clone,
                "b",
                "monitors",
                json!({"action":"cancel","monitor_id":monitor["id"],"request_id":"cancel"}),
            ))
            .unwrap();
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "Cancellation crossed an in-progress delivery boundary"
        );
        drop(guard);
        assert!(read_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .is_ok());
        reader.join().unwrap();
        assert!(rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap()
            .is_ok());
        canceller.join().unwrap();
    }
    #[test]
    fn messaging_b_registration_race_catches_every_arrival_after_read_position() {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        let after =
            call(&state, "b", "read", json!({"channel":"general"})).unwrap()["position"].clone();
        let barrier = Arc::new(std::sync::Barrier::new(9));
        let mut threads = vec![];
        for n in 0..8 {
            let state = state.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move ||{barrier.wait();call(&state,"a","send",json!({"channel":"general","name":"Race Builder","body":format!("message {n}"),"request_id":format!("message-{n}")})).unwrap();}));
        }
        barrier.wait();
        let monitor=call(&state,"b","monitor",json!({"scope":{"channel":"general"},"mode":"continuous","confirm":true,"reason":"test coverage","after":after,"request_id":"watch"})).unwrap();
        for thread in threads {
            thread.join().unwrap();
        }
        let result = call(
            &state,
            "b",
            "monitors",
            json!({"action":"get","monitor_id":monitor["id"]}),
        )
        .unwrap();
        assert_eq!(result["monitor"]["hits"], 8);
        assert_eq!(result["items"].as_array().unwrap().len(), 8);
        assert!(call(
            &state,
            "outsider",
            "monitors",
            json!({"action":"get","monitor_id":monitor["id"]})
        )
        .is_err());
        assert!(call(&state,"b","send",json!({"channel":"general","name":"Race Reader","body":"Stale context still sends","request_id":"stale","norms_seen":{"global":"missing"}})).unwrap()["event_id"].is_string());
    }
    #[test]
    fn messaging_two_sessions_and_owner_vertical_slice_auth_and_name_convergence() {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        let people = call(&state, "a", "people", json!({})).unwrap();
        let id = |uid: &str| {
            people["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["session_uid"] == uid)
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            call(&state, "a", "open", json!({})).unwrap()["name"],
            Value::Null
        );
        call(
            &state,
            "a",
            "channels",
            json!({"action":"create","path":"work/parser","request_id":"channel"}),
        )
        .unwrap();
        let a=call(&state,"a","send",json!({"channel":"work/parser","name":"Parser Scout","body":"Ready.","tags":["needs-owner"],"request_id":"one"})).unwrap();
        call(
            &state,
            "b",
            "channels",
            json!({"action":"join","path":"work/parser","request_id":"join"}),
        )
        .unwrap();
        call(&state,"b","send",json!({"channel":"work/parser","name":"parser scout","body":"Checking.","request_id":"two"})).unwrap();
        let dm = call(
            &state,
            "a",
            "send",
            json!({"dm":id("b"),"body":"Quick check?","request_id":"dm"}),
        )
        .unwrap();
        assert_eq!(
            call(&state, "b", "dms", json!({"unread_only":true})).unwrap()["items"][0]["unread"],
            1
        );
        assert!(call(
            &state,
            "outsider",
            "read",
            json!({"conversation":dm["event"]["conversation_id"]})
        )
        .is_err());
        assert!(call(&state, "outsider", "dms", json!({})).unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty());
        assert_eq!(
            call(
                &state,
                "b",
                "read",
                json!({"channel":"*","tags":["needs-owner"],"time":{"since":"10m"}})
            )
            .unwrap()["items"][0]["id"],
            a["event_id"]
        );
        let handle = state.lock().unwrap().messaging.clone();
        {
            let mut slot = handle.lock().unwrap();
            let store = slot.as_mut().unwrap();
            store
                .channel_action(
                    "owner",
                    &json!({"action":"join","path":"work/parser","request_id":"owner-join"}),
                    &[],
                )
                .unwrap();
            store
                .send(
                    "owner",
                    "",
                    "owner",
                    &json!({"channel":"work/parser","body":"Thanks.","request_id":"owner"}),
                    &[],
                )
                .unwrap();
            assert_eq!(
                store.read("owner", &json!({"inbox":true}), &[]).unwrap()["items"],
                json!([])
            );
            assert!(store
                .notifications()
                .iter()
                .all(|(uid, _, _)| uid != "owner"));
        }
        let s = state.lock().unwrap();
        assert_eq!(s.tui_sessions["a"].label.as_deref(), Some("Parser-Scout"));
        assert_ne!(s.messaging_names["a"].name, s.messaging_names["b"].name);
        assert_eq!(s.tui_sessions["a"].task_id.as_deref(), Some("task-a"));
        drop(s);
        assert_eq!(
            call(&state, "fake", "people", json!({})).unwrap_err().code,
            "unauthorized"
        );
        assert_eq!(
            call(&state, "a", "send", json!({"from":"owner"}))
                .unwrap_err()
                .code,
            "invalid_params"
        );
        assert_eq!(
            call(&state, "a", "read", Value::Null).unwrap_err().code,
            "invalid_params"
        );
    }
    #[test]
    fn messaging_concurrent_first_sends_renames_and_retries_are_serialized() {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut threads = vec![];
        for n in 0..8 {
            let s = state.clone();
            let b = barrier.clone();
            threads.push(std::thread::spawn(move || {
                b.wait();
                call(
                    &s,
                    if n % 2 == 0 { "a" } else { "b" },
                    "send",
                    json!({"channel":"general","name":"Scout","body":"Hi","request_id":"same"}),
                )
                .unwrap()
            }));
        }
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        for n in 2..8 {
            assert_eq!(results[n]["event_id"], results[n % 2]["event_id"]);
        }
        let req = |uid: &str, rev: u64, name: &str| Request {
            id: "rename".into(),
            caller: Caller::session("a"),
            method: "session.set_name".into(),
            params: json!({"uid":uid,"name":name,"expected_name_revision":rev,"request_id":format!("rename-{rev}")}),
        };
        assert_eq!(
            execute(&state, &req("b", 1, "Other"), None).unwrap_err().code,
            "unauthorized"
        );
        execute(&state, &req("a", 1, "New Scout"), None).unwrap();
        assert_eq!(
            execute(&state, &req("a", 1, "Stale form"), None)
                .unwrap_err()
                .code,
            "idempotency_conflict"
        );
        assert_eq!(state.lock().unwrap().messaging_names["a"].name, "New-Scout");
    }
    #[test]
    fn messaging_boot_name_recovery_does_not_clobber_headless_restore_records() {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        call(
            &state,
            "a",
            "send",
            json!({"channel":"general","name":"Scout","body":"Hi","request_id":"hello"}),
        )
        .unwrap();
        drop(state);
        let state = uninitialized(tmp.path());
        let manifest = tmp.path().join("daemon-sessions.json");
        let original = b"headless registry must survive initialization";
        std::fs::write(&manifest, original).unwrap();
        state.lock().unwrap().daemon_sessions_path = Some(manifest.clone());
        super::super::startup::open_for_test(&state).unwrap();
        assert_eq!(std::fs::read(&manifest).unwrap(), original);
        assert_eq!(state.lock().unwrap().messaging_names["a"].name, "Scout");
        let stale = tmp.path().join("stale-tui.json");
        std::fs::write(&stale,serde_json::to_vec(&json!({"workspaces":{"w":{"id":"w","sessions":[{"uid":"a","label":"old","session_type":"claude-code","transcript_id":null,"workflow_run_id":"run","workflow_role":"worker","task_id":"task-a"}]}},"bindings":{}})).unwrap()).unwrap();
        state
            .lock()
            .unwrap()
            .load_manifest_from_disk(&stale)
            .unwrap();
        let s = state.lock().unwrap();
        let entry = &s.workspaces["w"].sessions[0];
        assert_eq!(entry.label, "Scout");
        assert_eq!(entry.workflow_role.as_deref(), Some("worker"));
        assert_eq!(entry.task_id.as_deref(), Some("task-a"));
    }

    #[test]
    fn messaging_late_name_recovery_persists_after_registry_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let state = setup(tmp.path());
        call(&state, "a", "send", json!({
            "channel":"general", "name":"Restored-Scout", "body":"Ready", "request_id":"name",
        })).unwrap();
        drop(state);
        let state = uninitialized(tmp.path());
        let manifest = tmp.path().join("daemon-sessions.json");
        {
            let mut s = state.lock().unwrap();
            s.daemon_sessions_path = Some(manifest.clone());
            s.messaging_registry_restored = true;
        }
        super::super::startup::open_for_test(&state).unwrap();
        assert!(manifest.exists(), "late name recovery must persist the restored registry");
        assert_eq!(state.lock().unwrap().messaging_names["a"].name, "Restored-Scout");
        let saved: Value = serde_json::from_slice(&std::fs::read(manifest).unwrap()).unwrap();
        assert_eq!(saved["messaging_names"]["a"]["name"], "Restored-Scout");
    }
}
