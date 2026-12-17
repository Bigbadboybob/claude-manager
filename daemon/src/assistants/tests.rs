//! Durable assistants (O5): stamping, backfill, teardown survival, the
//! deliberate close, every other death path and continuous workers.

use super::*;
use crate::control::protocol::{Caller, ErrorCode, Request};
use crate::lifecycle_guard;
use crate::manifest::ManifestWorkspace;
use std::sync::{Arc, Mutex};

/// Members on this daemon, as a heartbeat reply hands them over:
/// `(main session uid, member id, kind)`.
fn members(mains: &[(&str, &str, &str)]) {
    let map: serde_json::Map<String, Value> = mains
        .iter()
        .map(|(uid, member, kind)| {
            (uid.to_string(), json!({"id": member, "handle": member, "kind": kind, "acting_as": "main"}))
        })
        .collect();
    crate::items::org::absorb_reply(&json!({"org": {"members": map}}), 1_700_000_000.0);
}

fn session_of(uid: &str, task: Option<&str>, spawner: Option<&str>, ws: &str, kind: &str) -> DaemonSession {
    let mut sp = crate::session::SpawnParams::new(uid, "worker", "/bin/sleep");
    sp.args = vec!["60".into()];
    sp.session_type = kind.into();
    let mut ds = DaemonSession::spawn(sp).expect("spawn /bin/sleep");
    ds.task_id = task.map(str::to_string);
    ds.managed_by_uid = spawner.map(str::to_string);
    ds.workspace_id = ws.to_string();
    // The terminal sweep only closes idle sessions.
    *ds.last_activity_at.lock().unwrap() = None;
    ds
}

fn session(uid: &str, task: Option<&str>, spawner: Option<&str>, ws: &str) -> DaemonSession {
    session_of(uid, task, spawner, ws, "claude-code")
}

fn assistant(uid: &str, task: Option<&str>, spawner: &str, ws: &str, member: &str) -> DaemonSession {
    let mut s = session(uid, task, Some(spawner), ws);
    stamp(&mut s.org, member, ASSISTANT, &format!("spawn:{spawner}"));
    s
}

fn workspace(id: &str, kind: Option<&str>) -> ManifestWorkspace {
    let mut ws = ManifestWorkspace { id: id.into(), ..Default::default() };
    if let Some(kind) = kind {
        bridge::set(&mut ws.org, bridge::WORKSPACE_KIND, json!(kind));
    }
    ws
}

fn kill_all(state: &Arc<Mutex<DaemonState>>) {
    let mut guard = state.lock().unwrap();
    for s in guard.sessions.values_mut() {
        let _ = s.kill();
    }
    guard.sessions.clear();
}

fn kill_st(st: &mut DaemonState) {
    for s in st.sessions.values_mut() {
        let _ = s.kill();
    }
}

fn role_of(state: &DaemonState, uid: &str) -> Option<(String, &'static str)> {
    state.sessions.get(uid).and_then(of_session).map(|m| (m.member_id, m.acting_as))
}

fn kind(ws: &ManifestWorkspace) -> lifecycle_guard::WorkspaceKind {
    lifecycle_guard::workspace_kind(ws)
}

#[test]
fn owner_placement_marker_only_marks_fresh_top_level_agents() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    let mut state = DaemonState::default();
    for (uid, kind, managed, continuous, workflow) in [
        ("op-agent", "claude-code", None, None, None),
        ("op-shell", "bash", None, None, None),
        ("op-continuous", "codex", None, Some("ct"), None),
        ("op-workflow", "codex", None, None, Some("wf")),
        ("op-child", "codex", Some("parent"), None, None),
    ] {
        let mut s = session_of(uid, None, managed, uid, kind);
        s.continuous_task_id = continuous.map(str::to_string);
        s.workflow_run_id = workflow.map(str::to_string);
        state.sessions.insert(uid.into(), s);
    }
    assert!(mark_owner_placement(&mut state, "op-agent"));
    assert!(wants_owner_placement(state.sessions["op-agent"].org.as_ref()));
    assert_eq!(
        crate::items::org::session_facts(&state, &state.sessions["op-agent"], 1_700_000_000.0)
            [AUTO_PLACE_OWNER],
        true
    );
    assert!(!mark_owner_placement(&mut state, "op-agent"), "marker is idempotent");
    assert!(clear_owner_placement(&mut state, "op-agent"));
    assert!(!wants_owner_placement(state.sessions["op-agent"].org.as_ref()));
    assert!(!clear_owner_placement(&mut state, "op-agent"));
    assert!(mark_owner_placement(&mut state, "op-agent"));
    for uid in ["op-shell", "op-continuous", "op-workflow", "op-child"] {
        assert!(!mark_owner_placement(&mut state, uid), "{uid} is excluded");
        assert!(!wants_owner_placement(state.sessions[uid].org.as_ref()));
    }
    kill_st(&mut state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn a_spawn_by_a_members_session_is_its_assistant_and_inherits_through_assistants() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("as-ep-main", "mem_ep", "agent")]);
    let mut st = DaemonState::default();
    st.sessions.insert("as-ep-main".into(), session("as-ep-main", Some("t-ep"), None, "ws-home"));
    st.sessions.insert("as-loner".into(), session("as-loner", Some("t-x"), None, "ws-x"));

    let mut org = None;
    assert_eq!(stamp_spawn(&st, "as-rev1", Some("as-ep-main"), "claude-code", &mut org), Some(ASSISTANT));
    assert_eq!(stamped_member(org.as_ref()).as_deref(), Some("mem_ep"));
    assert_eq!(org.as_ref().unwrap()[MEMBER_VIA], "spawn:as-ep-main");
    let mut rev1 = session("as-rev1", Some("t-sub"), Some("as-ep-main"), "ws-rev1");
    rev1.org = org;
    st.sessions.insert("as-rev1".into(), rev1);

    // By the assistant: still ep's.
    let mut org = None;
    assert_eq!(stamp_spawn(&st, "as-rev2", Some("as-rev1"), "codex", &mut org), Some(ASSISTANT));
    assert_eq!(stamped_member(org.as_ref()).as_deref(), Some("mem_ep"));
    // A shell spawned by a member is never stamped (Owner's rule).
    let mut org = None;
    assert_eq!(stamp_spawn(&st, "as-sh", Some("as-ep-main"), "bash", &mut org), None);
    assert!(org.is_none());
    // No spawner (Owner/operator-started) and a member-less spawner: nobody's.
    let mut org = None;
    assert_eq!(stamp_spawn(&st, "as-owner-started", None, "claude-code", &mut org), None);
    assert_eq!(stamp_spawn(&st, "as-plain", Some("as-loner"), "claude-code", &mut org), None);
    assert!(org.is_none());
    // A respawn at a uid that already names a member keeps its stamp.
    let mut org = None;
    stamp(&mut org, "mem_other", ASSISTANT, "spawn:x");
    assert_eq!(stamp_spawn(&st, "as-rev3", Some("as-ep-main"), "claude-code", &mut org), None);
    assert_eq!(stamped_member(org.as_ref()).as_deref(), Some("mem_other"));
    // A member's main is never stamped as anyone's assistant.
    let mut org = None;
    assert_eq!(stamp_spawn(&st, "as-ep-main", Some("as-rev1"), "claude-code", &mut org), None);
    // A fork works for its SOURCE's member, whoever forks it.
    let fork = fork_org(&st, "as-rev1", "claude").unwrap();
    assert_eq!((fork[MEMBER_ID].as_str(), fork[ACTING_AS].as_str()), (Some("mem_ep"), Some(ASSISTANT)));
    assert_eq!(fork[MEMBER_VIA], "fork:as-rev1");
    bridge::set(&mut st.sessions.get_mut("as-rev1").unwrap().org, CLOSED_AT, json!("closed"));
    let revived = fork_org(&st, "as-rev1", "claude").unwrap();
    assert_eq!(revived[MEMBER_ID], "mem_ep");
    assert!(!revived.contains_key(CLOSED_AT));
    assert!(of_session(&st.sessions["as-rev1"]).is_none());
    assert!(fork_org(&st, "as-loner", "claude").is_none());

    kill_st(&mut st);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn a_continuous_members_spawns_are_workers_attributed_but_torn_down_as_today() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("cw-orch", "mem_bt", "continuous")]);
    let state = Arc::new(Mutex::new(DaemonState::new()));
    {
        let mut st = state.lock().unwrap();
        st.config.session_scope = crate::config::SessionScope::TaskTree;
        st.sessions.insert("cw-orch".into(), session("cw-orch", Some("t-bt"), None, "ws-bt"));
        st.sessions.get_mut("cw-orch").unwrap().continuous_task_id = Some("t-bt".into());
        let mut org = None;
        assert_eq!(stamp_spawn(&st, "cw-1", Some("cw-orch"), "claude-code", &mut org), Some(WORKER));
        let mut w1 = session("cw-1", Some("t-fix"), Some("cw-orch"), "ws-fix");
        w1.org = org;
        st.sessions.insert("cw-1".into(), w1);
        let mut legacy = session("cw-legacy", None, Some("cw-orch"), "ws-legacy");
        stamp(&mut legacy.org, "mem_bt", ASSISTANT, "legacy");
        st.sessions.insert("cw-legacy".into(), legacy);
        let mut child = None;
        assert_eq!(stamp_spawn(&st, "cw-legacy-child", Some("cw-legacy"), "codex", &mut child), Some(WORKER));
        // A worker's spawn stays a worker.
        let mut org = None;
        assert_eq!(stamp_spawn(&st, "cw-2", Some("cw-1"), "codex", &mut org), Some(WORKER));
        let mut w2 = session("cw-2", Some("t-fix"), Some("cw-1"), "ws-fix");
        w2.org = org;
        st.sessions.insert("cw-2".into(), w2);
        // The backfill agrees, for a worker spawned before the stamp existed.
        st.sessions.insert("cw-old".into(), session("cw-old", Some("t-fix"), Some("cw-orch"), "ws-fix"));
        st.workspaces.insert("ws-fix".into(), workspace("ws-fix", Some("ephemeral")));
        assert_eq!(backfill(&mut st), ["cw-old"]);
        assert_eq!(role_of(&st, "cw-old"), Some(("mem_bt".into(), WORKER)));
        assert_eq!(kind(&st.workspaces["ws-fix"]), lifecycle_guard::WorkspaceKind::Ephemeral,
                   "a worker's checkout is never promoted");
        assert_eq!(workspace_kept(&st, "ws-fix"), None, "triage close-out reclaims it");
        // Attributed: the heartbeat reports them, list_sessions shows them.
        let facts = crate::items::org::session_facts(&st, &st.sessions["cw-1"], 1_700_000_000.0);
        assert_eq!((facts["member_id"].as_str(), facts["acting_as"].as_str()), (Some("mem_bt"), Some(WORKER)));
        assert_eq!(wire("cw-1", st.sessions["cw-1"].org.as_ref()),
                   json!({"member_id": "mem_bt", "acting_as": "worker"}));
    }
    // mark_subtask_done's sweep closes workers exactly as today.
    crate::control::methods::sweep_task_sessions(&state, "t-fix", "cw-orch");
    {
        let st = state.lock().unwrap();
        for uid in ["cw-1", "cw-2", "cw-old"] {
            assert!(st.sessions[uid].last_exit.operator_kill_requested(), "{uid}");
        }
        assert!(!st.sessions["cw-orch"].last_exit.operator_kill_requested());
    }
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

/// A fixture shaped like the 2026-10-25 roster: Swarm-Coord leads, lanes are
/// members under it, and lanes spawn workers.
#[test]
fn the_backfill_stamps_only_spawned_sessions_by_spawner_then_task_and_mains_win() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    let mut st = DaemonState::default();
    for (task, parent) in [
        ("t-root", None),
        ("t-items", Some("t-root")),
        ("t-items-sub", Some("t-items")),
        ("t-items-subsub", Some("t-items-sub")),
        ("t-org", Some("t-root")),
        ("t-elsewhere", None),
    ] {
        st.task_tree.insert(task.into(), parent.map(str::to_string));
    }
    let add = |st: &mut DaemonState, uid: &str, task: Option<&str>, spawner: Option<&str>, engine: &str| {
        st.sessions.insert(uid.into(), session_of(uid, task, spawner, &format!("ws-{uid}"), engine));
        st.workspaces.insert(format!("ws-{uid}"), workspace(&format!("ws-{uid}"), Some("ephemeral")));
    };
    add(&mut st, "bf-bridge", Some("t-elsewhere"), None, "claude-code"); // initiative-bridge: Owner-started
    add(&mut st, "bf-coord", Some("t-root"), None, "claude-code"); // Owner-started member main
    add(&mut st, "bf-items", Some("t-items"), Some("bf-coord"), "claude-code"); // a member spawned by the lead
    add(&mut st, "bf-org", Some("t-org"), Some("bf-coord"), "codex");
    add(&mut st, "bf-w1", Some("t-items-sub"), Some("bf-items"), "claude-code"); // by the lane
    add(&mut st, "bf-w2", Some("t-items-subsub"), Some("bf-w1"), "codex"); // by its worker
    add(&mut st, "bf-gone", Some("t-items-sub"), Some("bf-exited"), "claude-code"); // spawner gone: task chain
    add(&mut st, "bf-solo", Some("t-items-subsub"), None, "claude-code"); // Owner-started under a lane: nobody's
    add(&mut st, "bf-shell", Some("t-items-sub"), Some("bf-items"), "bash"); // a shell: never
    add(&mut st, "bf-out", Some("t-elsewhere"), Some("bf-bridge"), "claude-code");
    // Spawned by a live session that is no member (cm-sessions 2026-10-25:
    // Swarm-Coord's lanes under the hub task): not the hub main's assistant.
    add(&mut st, "bf-nonmember", Some("t-elsewhere"), None, "claude-code");
    add(&mut st, "bf-lane", Some("t-items-sub"), Some("bf-nonmember"), "claude-code");

    assert!(backfill(&mut st).is_empty(), "no beat yet: nothing is stamped");

    members(&[("bf-coord", "mem_coord", "agent"), ("bf-items", "mem_items", "agent"),
              ("bf-org", "mem_org", "agent"), ("bf-bridge", "mem_bridge", "agent")]);
    let mut stamped = backfill(&mut st);
    stamped.sort();
    assert_eq!(stamped, ["bf-out", "bf-w1", "bf-w2"]);
    for uid in ["bf-w1", "bf-w2"] {
        assert_eq!(role_of(&st, uid), Some(("mem_items".into(), ASSISTANT)), "{uid}: the nearest member");
    }
    assert_eq!(st.sessions["bf-w1"].org.as_ref().unwrap()[MEMBER_VIA], "spawner:bf-items");
    assert!(st.sessions["bf-gone"].org.is_none(), "steady state does not use the task tree");
    assert_eq!(role_of(&st, "bf-out"), Some(("mem_bridge".into(), ASSISTANT)), "spawned by the bridge's main");
    // Mains win, and Owner-started sessions are nobody's: Swarm-Coord is
    // never the bridge's assistant.
    for (uid, member) in [("bf-items", "mem_items"), ("bf-org", "mem_org"), ("bf-coord", "mem_coord")] {
        assert_eq!(role_of(&st, uid), Some((member.into(), MAIN)));
        assert!(st.sessions[uid].org.is_none(), "{uid}: a main is never stamped");
    }
    assert!(st.sessions["bf-solo"].org.is_none(), "no spawner: not stamped, even under a lane's task");
    assert!(st.sessions["bf-shell"].org.is_none(), "a shell is never stamped");
    assert!(st.sessions["bf-lane"].org.is_none(),
            "a live non-member spawner: nobody's, never the task chain's member");
    let ws = &st.workspaces["ws-bf-w1"];
    assert_eq!(kind(ws), lifecycle_guard::WorkspaceKind::Stream);
    assert_eq!(ws.org.as_ref().unwrap()[crate::items::org::OFFICE_OF], "mem_items");
    assert_eq!(kind(&st.workspaces["ws-bf-solo"]), lifecycle_guard::WorkspaceKind::Ephemeral);
    assert!(backfill(&mut st).is_empty(), "idempotent");
    assert_eq!(wire("bf-items", None), json!({"member_id": "mem_items", "acting_as": "main"}));
    assert_eq!(wire("bf-solo", None), Value::Null);

    kill_st(&mut st);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn legacy_migration_uses_task_workspace_then_owner_and_is_idempotent() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("m-main", "mem_m", "agent")]);
    let mut st = DaemonState::default();
    for (uid, task, spawner, ws) in [
        ("m-main", Some("main-task"), None, "home"),
        ("m-task", Some("child"), Some("gone"), "other"),
        ("m-ws", None, None, "home"),
        ("m-spawn", Some("team-task"), Some("m-main"), "other"),
        ("m-remote", Some("remote-child"), None, "other"),
        ("m-team", Some("team-task"), None, "other"),
        ("m-unknown", Some("not-loaded"), None, "other"),
        ("m-shell", Some("child"), None, "other"),
    ] {
        let engine = if uid == "m-shell" { "bash" } else { "codex" };
        st.sessions.insert(uid.into(), session_of(uid, task, spawner, ws, engine));
    }
    st.task_tree.insert("child".into(), Some("main-task".into()));
    st.task_tree.insert("remote-child".into(), Some("remote-task".into()));
    st.workspaces.insert("home".into(), workspace("home", None));
    st.workspaces.insert("other".into(), workspace("other", None));
    let snap = json!({"members":[{"id":"mem_owner","kind":"owner"},
        {"id":"mem_m","kind":"agent","handle":"m","status":"active",
         "manager_member_id":"mem_owner","main":{"daemon_id":"d1","session_uid":"m-main"}},
        {"id":"mem_remote","kind":"agent","handle":"remote","status":"active",
         "manager_member_id":"mem_owner","main":{"daemon_id":"d2","session_uid":"remote-main"}}],
        "teams":[{"id":"t1","name":"Leadless","coordinator_task_id":"team-task"}],
        "legacy_main_tasks":{"mem_m":"main-task", "mem_remote":"remote-task"}});
    let mut changed = migrate(&mut st, &snap, "d1");
    changed.sort();
    assert_eq!(changed, ["m-main", "m-remote", "m-spawn", "m-task", "m-team", "m-ws"]);
    assert_eq!(role_of(&st, "m-remote"), Some(("mem_remote".into(), ASSISTANT)));
    assert_eq!(role_of(&st, "m-spawn"), Some(("mem_m".into(), ASSISTANT)), "spawner wins over task");
    assert_eq!(role_of(&st, "m-task"), Some(("mem_m".into(), ASSISTANT)));
    assert_eq!(role_of(&st, "m-ws"), Some(("mem_m".into(), ASSISTANT)));
    assert_eq!(role_of(&st, "m-main"), Some(("mem_m".into(), MAIN)));
    assert!(wants_owner_placement(st.sessions["m-team"].org.as_ref()));
    assert!(st.sessions["m-shell"].org.is_none());
    assert!(st.sessions["m-unknown"].org.is_none(), "unknown parent defers migration");
    assert!(migrate(&mut st, &snap, "d1").is_empty());
    st.task_tree.insert("not-loaded".into(), None);
    assert_eq!(migrate(&mut st, &snap, "d1"), ["m-unknown"]);
    assert!(wants_owner_placement(st.sessions["m-unknown"].org.as_ref()));
    kill_st(&mut st);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn child_waits_for_spawners_pending_owner_seat() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[]);
    let mut st = DaemonState::default();
    let mut parent = session("pending-parent", None, None, "p");
    bridge::set(&mut parent.org, PLACEMENT_V1, json!(true));
    bridge::set(&mut parent.org, AUTO_PLACE_OWNER, json!(true));
    bridge::set(&mut parent.org, AUTO_PLACE_UNRESOLVED, json!(true));
    st.sessions.insert(parent.uid.clone(), parent);
    let mut child = session("pending-child", None, Some("pending-parent"), "c");
    bridge::set(&mut child.org, PLACEMENT_V1, json!(true));
    st.sessions.insert(child.uid.clone(), child);
    assert!(backfill(&mut st).is_empty());
    assert!(!wants_owner_placement(st.sessions["pending-child"].org.as_ref()));
    members(&[("pending-parent", "mem_parent", "agent")]);
    assert_eq!(backfill(&mut st), ["pending-child"]);
    assert_eq!(role_of(&st, "pending-child"), Some(("mem_parent".into(), ASSISTANT)));
    kill_st(&mut st);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn an_assistant_survives_its_subtasks_done_and_the_terminal_sweep_and_a_plain_worker_does_not() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("sw-main", "mem_ep", "agent")]);
    let state = Arc::new(Mutex::new(DaemonState::new()));
    {
        let mut st = state.lock().unwrap();
        st.config.session_scope = crate::config::SessionScope::TaskTree;
        st.sessions.insert("sw-main".into(), session("sw-main", Some("t-ep"), None, "ws-home"));
        st.sessions.insert("sw-asst".into(), assistant("sw-asst", Some("t-done"), "sw-main", "ws-asst", "mem_ep"));
        st.sessions.insert("sw-plain".into(), session("sw-plain", Some("t-done"), Some("scheduler"), "ws-plain"));
        st.workspaces.insert("ws-asst".into(), workspace("ws-asst", Some("stream")));
        st.workspaces.insert("ws-plain".into(), workspace("ws-plain", Some("ephemeral")));
    }
    let swept = crate::control::methods::sweep_terminal_task_sessions(&state, "t-done", "sweep", None, true);
    assert_eq!(swept, ["sw-plain"]);
    let swept = crate::control::methods::sweep_terminal_task_sessions(&state, "t-done", "sweep", None, false);
    assert!(!swept.contains(&"sw-asst".to_string()), "{swept:?}");
    assert!(!state.lock().unwrap().sessions["sw-asst"].last_exit.operator_kill_requested());

    {
        let mut st = state.lock().unwrap();
        st.sessions.insert("sw-plain2".into(), session("sw-plain2", Some("t-done"), Some("scheduler"), "ws-plain"));
    }
    crate::control::methods::sweep_task_sessions(&state, "t-done", "sw-main");
    {
        let mut st = state.lock().unwrap();
        assert!(!st.sessions["sw-asst"].last_exit.operator_kill_requested(), "the assistant is only unassigned");
        assert!(st.sessions["sw-plain2"].last_exit.operator_kill_requested());
        assert_eq!(workspace_kept(&st, "ws-asst"), Some("stream"));
        st.workspaces.insert("ws-asst".into(), workspace("ws-asst", None));
        assert_eq!(workspace_kept(&st, "ws-asst"), Some("assistant"));
        assert_eq!(workspace_kept(&st, "ws-home"), Some("member"));
        assert_eq!(workspace_kept(&st, "ws-plain"), None, "a member-less checkout keeps today's teardown");
    }
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn claims_and_releases_respect_central_marks() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    let mut st = DaemonState::default();
    st.sessions.insert("rw-a".into(), assistant("rw-a", None, "x", "ws-a", "mem_ep"));
    st.workspaces.insert("ws-a".into(), workspace("ws-a", Some("ephemeral")));
    st.workspaces.insert("ws-home".into(), workspace("ws-home", Some("home")));
    st.workspaces.insert("ws-plain".into(), workspace("ws-plain", None));
    assert!(claim_workspace(&mut st, "ws-a", "mem_ep"));
    assert!(!claim_workspace(&mut st, "ws-home", "mem_ep"), "home stays home");
    assert!(!claim_workspace(&mut st, "ws-plain", "mem_ep"), "unclassified is never classified by inference");
    st.sessions.insert("rw-b".into(), assistant("rw-b", None, "y", "ws-b", "mem_other"));
    st.workspaces.insert("ws-b".into(), workspace("ws-b", Some("ephemeral")));
    assert!(!claim_workspace(&mut st, "ws-b", "mem_ep"), "another member's assistant is in it");
    assert!(release_workspace(&mut st, "ws-a", "rw-a"));
    assert_eq!(kind(&st.workspaces["ws-a"]), lifecycle_guard::WorkspaceKind::Ephemeral);
    assert!(!release_workspace(&mut st, "ws-home", "rw-a"));
    kill_st(&mut st);
}

// ---- death paths ------------------------------------------------------------

fn kill_rpc(state: &Arc<Mutex<DaemonState>>, caller: Option<&str>, uid: &str) -> Value {
    crate::control::methods::kill_session(state, &json!({"session_uid": uid}), caller).unwrap()
}

#[test]
fn an_agents_kill_session_ends_an_assistant_like_a_close_and_operator_kills_stay_plain() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("dk-main", "mem_ep", "agent")]);
    let state = Arc::new(Mutex::new(DaemonState::new()));
    {
        let mut st = state.lock().unwrap();
        use cm_holder_proto::session_scope::{Member, Role, Session, session_key};
        st.session_scope_cache.daemon_id = "fixture".into();
        st.session_scope_cache.graph.members.insert("mem_ep".into(), Member {
            org_id: "org".into(), manager: None, active: true,
        });
        for (uid, role) in [("dk-main", Role::Main), ("dk-a", Role::Assistant), ("dk-b", Role::Assistant)] {
            st.session_scope_cache.graph.sessions.insert(session_key("fixture", uid), Session {
                member: "mem_ep".into(), role, spawned_by: None,
            });
        }
        st.sessions.insert("dk-main".into(), session("dk-main", Some("t-ep"), Some("scheduler"), "ws-home"));
        for (uid, ws) in [("dk-a", "ws-a"), ("dk-b", "ws-b")] {
            st.sessions.insert(uid.into(), assistant(uid, Some("t-ep"), "dk-main", ws, "mem_ep"));
            st.workspaces.insert(ws.into(), workspace(ws, Some("ephemeral")));
            assert!(claim_workspace(&mut st, ws, "mem_ep"));
        }
    }
    // The member's main kills its assistant: released at once.
    let out = kill_rpc(&state, Some("dk-main"), "dk-a");
    assert_eq!(out["assistant_ended"], json!({"member_id": "mem_ep", "workspace_released": true}));
    {
        let st = state.lock().unwrap();
        assert!(st.sessions["dk-a"].org.as_ref().unwrap().contains_key(CLOSED_AT));
        assert_eq!(kind(&st.workspaces["ws-a"]), lifecycle_guard::WorkspaceKind::Ephemeral);
    }
    // An operator kill (A-R restart, workflow respawn, A-w fallback): plain.
    let out = kill_rpc(&state, None, "dk-b");
    assert!(out.get("assistant_ended").is_none());
    {
        let st = state.lock().unwrap();
        assert!(!st.sessions["dk-b"].org.as_ref().unwrap().contains_key(CLOSED_AT));
        assert_eq!(kind(&st.workspaces["ws-b"]), lifecycle_guard::WorkspaceKind::Stream,
                   "kept until the 7-day release");
    }
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn a_stream_whose_assistant_died_any_other_way_is_released_after_seven_days_and_a_revive_keeps_it() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    let mut st = DaemonState::default();
    for ws in ["ws-crash", "ws-revived", "ws-live"] {
        st.workspaces.insert(ws.into(), workspace(ws, Some("ephemeral")));
        st.sessions.insert(format!("{ws}-s"), assistant(&format!("{ws}-s"), None, "m", ws, "mem_ep"));
        assert!(claim_workspace(&mut st, ws, "mem_ep"));
    }
    st.workspaces.insert("ws-central".into(), workspace("ws-central", Some("stream")));
    let t0 = 1_800_000_000.0;
    // The assistants of ws-crash and ws-revived die (crash, memory cap,
    // natural exit or a plain kill all look the same here: no live session).
    for uid in ["ws-crash-s", "ws-revived-s"] {
        let mut s = st.sessions.remove(uid).unwrap();
        let _ = s.kill();
    }
    let (released, changed) = release_idle_streams(&mut st, t0);
    assert!(released.is_empty() && changed);
    assert_eq!(st.workspaces["ws-crash"].org.as_ref().unwrap()[IDLE_SINCE], json!(t0));
    assert!(!st.workspaces["ws-live"].org.as_ref().unwrap().contains_key(IDLE_SINCE));
    // Day 3: ws-revived's assistant is revived; its clock clears.
    st.sessions.insert("ws-revived-s".into(), assistant("ws-revived-s", None, "m", "ws-revived", "mem_ep"));
    release_idle_streams(&mut st, t0 + 3.0 * 86400.0);
    assert!(!st.workspaces["ws-revived"].org.as_ref().unwrap().contains_key(IDLE_SINCE));
    assert!(release_idle_streams(&mut st, t0 + STREAM_RELEASE_SECS - 1.0).0.is_empty());
    let (released, _) = release_idle_streams(&mut st, t0 + STREAM_RELEASE_SECS);
    assert_eq!(released, ["ws-crash"]);
    assert_eq!(kind(&st.workspaces["ws-crash"]), lifecycle_guard::WorkspaceKind::Ephemeral);
    for ws in ["ws-revived", "ws-live"] {
        assert_eq!(kind(&st.workspaces[ws]), lifecycle_guard::WorkspaceKind::Stream, "{ws}");
    }
    assert_eq!(kind(&st.workspaces["ws-central"]), lifecycle_guard::WorkspaceKind::Stream,
               "a central stream mark is never released here");
    kill_st(&mut st);
}

#[test]
fn the_worktree_cap_error_names_the_callers_idle_assistants() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("cap-main", "mem_ep", "agent")]);
    let mut st = DaemonState::default();
    st.sessions.insert("cap-main".into(), session("cap-main", None, None, "ws"));
    let mut idle = assistant("cap-idle", None, "cap-main", "ws-i", "mem_ep");
    idle.title = "rev1".into();
    st.sessions.insert("cap-idle".into(), idle);
    let busy = assistant("cap-busy", None, "cap-main", "ws-b", "mem_ep");
    *busy.last_activity_at.lock().unwrap() = Some(std::time::Instant::now());
    st.sessions.insert("cap-busy".into(), busy);
    st.sessions.insert("cap-other".into(), assistant("cap-other", None, "x", "ws-o", "mem_other"));
    let hint = cap_hint(&st, "cap-main").unwrap();
    assert!(hint.contains("1 idle assistant(s): rev1 (cap-idle)"), "{hint}");
    assert!(hint.contains("send_input(session_uid=\"cap-idle\""), "{hint}");
    assert!(hint.contains("org(action=\"close_assistant\", session_uid=\"cap-idle\""), "{hint}");
    assert!(cap_hint(&st, "cap-busy").unwrap().contains("cap-idle"), "an assistant of the member too");
    assert!(cap_hint(&st, "cap-nobody").is_none());
    kill_st(&mut st);
    crate::items::org::reset_cache_for_test();
}

// ---- org.close_assistant ---------------------------------------------------

fn rpc_state(url: &str, root: &std::path::Path) -> Arc<Mutex<DaemonState>> {
    let mut st = DaemonState::default();
    st.messaging_root = root.into();
    st.config.api_url = url.into();
    st.config.api_token = "tok".into();
    st.daemon_sessions_path = Some(root.join("daemon-sessions.json"));
    for (uid, task) in [("ca-main", "t-ep"), ("ca-stranger", "t-x")] {
        st.sessions.insert(uid.into(), session(uid, Some(task), Some("scheduler"), &format!("ws-{uid}")));
    }
    st.sessions.insert("ca-asst".into(), assistant("ca-asst", Some("t-sub"), "ca-main", "ws-asst", "mem_ep"));
    let mut ws = workspace("ws-asst", Some("ephemeral"));
    ws.worktree_path = Some(root.join("wt"));
    st.workspaces.insert("ws-asst".into(), ws);
    st.sessions.insert("ca-plain".into(), session("ca-plain", Some("t-x"), None, "ws-plain"));
    let mut worker = session("ca-worker", Some("t-x"), Some("o"), "ws-w");
    stamp(&mut worker.org, "mem_bt", WORKER, "spawn:o");
    st.sessions.insert("ca-worker".into(), worker);
    assert!(claim_workspace(&mut st, "ws-asst", "mem_ep"));
    let state = Arc::new(Mutex::new(st));
    crate::messaging::startup::open_for_test(&state).unwrap();
    state
}

fn close(state: &Arc<Mutex<DaemonState>>, caller: Caller, uid: &str) -> crate::control::protocol::Response {
    crate::items::org::dispatch(state, &Request {
        id: "t".into(),
        caller,
        method: "org.close_assistant".into(),
        params: json!({"session_uid": uid, "reason": "done with it", "request_id": "r1"}),
    })
}

#[test]
fn protected_assistant_refusal_precedes_central_hold_transfer_and_local_release() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("ca-main", "mem_ep", "agent")]);
    let root = tempfile::tempdir().unwrap();
    let (url, seen) = crate::items::org::test_stub(|_, _, _| (500, "{}".into()));
    let state = rpc_state(&url, root.path());
    state.lock().unwrap().sessions.get_mut("ca-main").unwrap().managed_by_uid = None;
    let err = close(&state, Caller::session("ca-main"), "ca-asst").error.unwrap();
    assert_eq!(err.message, lifecycle_guard::OWNER_CLOSE_REASON);
    {
        let mut s = state.lock().unwrap();
        s.sessions.get_mut("ca-main").unwrap().managed_by_uid = Some("ca-plain".into());
        s.sessions["ca-asst"].stamp_reported_done(None);
    }
    let err = close(&state, Caller::session("ca-main"), "ca-asst").error.unwrap();
    assert_eq!(err.message, lifecycle_guard::WORKER_CLOSE_REASON);
    assert!(seen.lock().unwrap().is_empty());
    let s = state.lock().unwrap();
    assert!(is_assistant(&s.sessions["ca-asst"]));
    assert!(!s.sessions["ca-asst"].last_exit.operator_kill_requested());
    assert_eq!(kind(&s.workspaces["ws-asst"]), lifecycle_guard::WorkspaceKind::Stream);
    drop(s);
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn closing_an_assistant_asks_the_api_who_may_hands_holds_back_and_releases_its_stream() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("ca-main", "mem_ep", "agent")]);
    let root = tempfile::tempdir().unwrap();
    let (url, seen) = crate::items::org::test_stub(|method, path, body| match (method, path) {
        ("POST", "/org/assistants/close") if body["actor"]["pid"].as_str().unwrap_or("").ends_with(":ca-stranger") => (
            403,
            r#"{"detail":{"code":"not_manager","message":"only Owner or a member up this member's manager chain may close an assistant of it"}}"#.into(),
        ),
        ("POST", "/org/assistants/close") => (
            200,
            json!({"pid": body["pid"], "member_id": body["member_id"], "main_pid": "agent:d:ca-main",
                   "holds": {"handed_back": [{"board": "b", "n": 3, "role": "owner", "to": "agent:d:ca-main"}],
                             "kept": []}}).to_string(),
        ),
        _ => (500, "{}".into()),
    });
    let state = rpc_state(&url, root.path());

    let err = close(&state, Caller::session("ca-stranger"), "ca-asst").error.unwrap();
    assert!(matches!(err.code, ErrorCode::Unauthorized), "{err:?}");
    {
        let st = state.lock().unwrap();
        assert!(!st.sessions["ca-asst"].last_exit.operator_kill_requested());
        assert_eq!(kind(&st.workspaces["ws-asst"]), lifecycle_guard::WorkspaceKind::Stream);
    }
    for (uid, what) in [("ca-main", "main session"), ("ca-plain", "belongs to no member"),
                        ("ca-worker", "continuous member's worker")] {
        let err = close(&state, Caller::operator("op"), uid).error.unwrap();
        assert!(matches!(err.code, ErrorCode::Conflict) && err.message.contains(what), "{uid}: {err:?}");
    }
    let resp = close(&state, Caller::session("ca-main"), "ca-asst");
    assert!(resp.ok, "{:?}", resp.error);
    let out = resp.result.unwrap();
    assert_eq!(out["holds"]["handed_back"][0]["n"], 3);
    assert_eq!(out["workspace_released"], true);
    assert_eq!(out["killed_by"], "ca-main (close_assistant)");
    {
        let st = state.lock().unwrap();
        let asst = &st.sessions["ca-asst"];
        assert!(asst.last_exit.operator_kill_requested());
        assert!(asst.org.as_ref().unwrap().contains_key(CLOSED_AT), "the tombstone says it was closed");
        assert_eq!(kind(&st.workspaces["ws-asst"]), lifecycle_guard::WorkspaceKind::Ephemeral);
    }
    let seen = seen.lock().unwrap();
    let (_, _, body) = seen.iter().rev().find(|(m, _, _)| m == "POST").unwrap();
    assert_eq!((body["member_id"].as_str(), body["reason"].as_str()), (Some("mem_ep"), Some("done with it")));
    assert!(body["pid"].as_str().unwrap().ends_with(":ca-asst"));
    assert!(body["actor"]["pid"].as_str().unwrap().ends_with(":ca-main"));
    drop(seen);
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn a_close_re_checks_membership_after_the_api_and_kills_nothing_that_changed() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("ca-main", "mem_ep", "agent")]);
    let root = tempfile::tempdir().unwrap();
    // While the API call runs, the assistant is re-stamped as someone else's.
    let slot: Arc<Mutex<Option<Arc<Mutex<DaemonState>>>>> = Arc::default();
    let hook = slot.clone();
    let (url, _seen) = crate::items::org::test_stub(move |_, _, _| {
        if let Some(state) = hook.lock().unwrap().as_ref() {
            let mut st = state.lock().unwrap();
            let s = st.sessions.get_mut("ca-asst").unwrap();
            stamp(&mut s.org, "mem_other", ASSISTANT, "spawn:z");
        }
        (200, r#"{"holds":{"handed_back":[],"kept":[]}}"#.into())
    });
    let state = rpc_state(&url, root.path());
    *slot.lock().unwrap() = Some(state.clone());
    let err = close(&state, Caller::operator("op"), "ca-asst").error.unwrap();
    assert!(matches!(err.code, ErrorCode::Conflict) && err.message.starts_with("changed"), "{err:?}");
    assert!(!state.lock().unwrap().sessions["ca-asst"].last_exit.operator_kill_requested());
    *slot.lock().unwrap() = None;
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn against_an_old_api_only_owner_or_the_members_main_may_close() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("ca-main", "mem_ep", "agent")]);
    let root = tempfile::tempdir().unwrap();
    let (url, _seen) = crate::items::org::test_stub(|_, _, _| (404, r#"{"detail":"Not Found"}"#.into()));
    let state = rpc_state(&url, root.path());
    let err = close(&state, Caller::session("ca-stranger"), "ca-asst").error.unwrap();
    assert!(matches!(err.code, ErrorCode::Unauthorized) && err.message.starts_with("not_manager"), "{err:?}");
    let resp = close(&state, Caller::operator("op"), "ca-asst");
    assert!(resp.ok, "{:?}", resp.error);
    assert_eq!(resp.result.unwrap()["killed_by"], "operator (close_assistant)");
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn org_member_resolves_assistant_stamp_before_fetching_member_detail() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("ca-main", "mem_ep", "agent")]);
    let root = tempfile::tempdir().unwrap();
    let (url, seen) = crate::items::org::test_stub(|_, _, _| (200, r#"{"member":{"id":"mem_ep","handle":"ep"}}"#.into()));
    let state = rpc_state(&url, root.path());
    let resp = crate::items::org::dispatch(&state, &Request {
        id: "t".into(),
        caller: Caller::operator("op"),
        method: "org.member".into(),
        params: json!({"session_uid": "ca-asst"}),
    });
    let out = resp.result.unwrap();
    assert_eq!((out["acting_as"].as_str(), out["member"]["id"].as_str()), (Some("assistant"), Some("mem_ep")));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].1.split('?').next(), Some("/org/members/mem_ep"));
    assert_eq!(out["member"]["handle"], "ep");
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn the_heartbeat_reports_an_assistants_member_and_never_a_mains() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("hb-main", "mem_ep", "agent")]);
    let st = DaemonState::default();
    let mut asst = assistant("hb-asst", None, "hb-main", "ws", "mem_ep");
    let facts = crate::items::org::session_facts(&st, &asst, 1_700_000_000.0);
    assert_eq!((facts["member_id"].as_str(), facts["acting_as"].as_str()), (Some("mem_ep"), Some("assistant")));
    let mut main = session("hb-main", None, None, "ws");
    stamp(&mut main.org, "mem_old", ASSISTANT, "spawn:x");
    let facts = crate::items::org::session_facts(&st, &main, 1_700_000_000.0);
    assert!(facts.get("member_id").is_none());
    assert_eq!(of_session(&main).unwrap().acting_as, MAIN, "mains win over a stamp");
    let _ = asst.kill();
    let _ = main.kill();
    crate::items::org::reset_cache_for_test();
}

/// Owner's rule: only Owner closes, kills or restarts a shell. Neither the
/// terminal sweep nor mark_subtask_done's sweep touches one, and its checkout
/// is kept while it lives.
#[test]
fn shells_survive_the_sweeps_and_keep_their_checkout() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    let state = Arc::new(Mutex::new(DaemonState::new()));
    {
        let mut st = state.lock().unwrap();
        st.config.session_scope = crate::config::SessionScope::TaskTree;
        st.sessions.insert("sh-1".into(), session_of("sh-1", Some("t-done"), None, "ws-t", "bash"));
        st.sessions.insert("sh-w".into(), session("sh-w", Some("t-done"), Some("scheduler"), "ws-t"));
        st.workspaces.insert("ws-t".into(), workspace("ws-t", Some("ephemeral")));
    }
    for via_item in [true, false] {
        let swept = crate::control::methods::sweep_terminal_task_sessions(&state, "t-done", "sweep", None, via_item);
        assert!(!swept.contains(&"sh-1".to_string()), "{swept:?}");
    }
    crate::control::methods::sweep_task_sessions(&state, "t-done", "op");
    let st = state.lock().unwrap();
    assert!(!st.sessions["sh-1"].last_exit.operator_kill_requested());
    assert!(st.sessions["sh-w"].last_exit.operator_kill_requested());
    assert_eq!(workspace_kept(&st, "ws-t"), Some("shell"));
    drop(st);
    kill_all(&state);
}

// ---- org.promote ---------------------------------------------------------

#[test]
fn antigravity_assistant_registration_and_owner_placement() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("ag-main", "mem_ep", "agent")]);
    let mut st = DaemonState::default();
    st.sessions.insert("ag-main".into(), session("ag-main", None, None, "ws-main"));
    let mut org = None;
    assert_eq!(stamp_spawn(&st, "ag-child", Some("ag-main"), "antigravity", &mut org), Some(ASSISTANT));
    assert_eq!(stamped_member(org.as_ref()).as_deref(), Some("mem_ep"));
    st.sessions.insert("ag-owner".into(), session_of("ag-owner", None, None, "ws-owner", "antigravity"));
    assert!(mark_owner_placement(&mut st, "ag-owner"));
    assert!(wants_owner_placement(st.sessions["ag-owner"].org.as_ref()));
    kill_st(&mut st);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn antigravity_legacy_placement_uses_reported_assistant_fact() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    let mut st = DaemonState::default();
    st.sessions.insert("ag-old".into(), session_of("ag-old", None, None, "ws-old", "antigravity"));
    assert!(migration::needed(&st));
    let snapshot = json!({"members":[{"id":"mem_ep", "assistants":[{
        "daemon_id":"d", "session_uid":"ag-old", "acting_as":"assistant"
    }]}], "teams":[], "legacy_main_tasks":{}});
    assert_eq!(migration::run(&mut st, &snapshot, "d"), vec!["ag-old"]);
    assert_eq!(role_of(&st, "ag-old"), Some(("mem_ep".into(), ASSISTANT)));
    assert!(!migration::needed(&st));
    kill_st(&mut st);
    crate::items::org::reset_cache_for_test();
}

fn antigravity_promotion(with_subtree: bool) {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("ca-main", "mem_ep", "agent")]);
    let root = tempfile::tempdir().unwrap();
    let (url, seen) = crate::items::org::test_stub(|method, path, body| match (method, path) {
        ("POST", "/org/assistants/promote") => {
            let mut reply: Value = serde_json::from_str(&promoted_reply(body)).unwrap();
            reply["current_assignments"] = if body["with_subtree"] == true {
                json!({"ag-child": "mem_new"})
            } else { json!({"ag-child": "mem_ep"}) };
            (200, reply.to_string())
        },
        _ => (500, "{}".into()),
    });
    let state = rpc_state(&url, root.path());
    {
        let mut st = state.lock().unwrap();
        st.sessions.get_mut("ca-asst").unwrap().session_type = "antigravity".into();
        let mut child = session_of("ag-child", None, Some("ca-asst"), "ws-child", "antigravity");
        stamp(&mut child.org, "mem_ep", ASSISTANT, "spawn:ca-asst");
        st.sessions.insert("ag-child".into(), child);
    }
    let resp = crate::control::dispatch::dispatch_org(&state, &Request {
        id: "t".into(), caller: Caller::session("ca-main"), method: "org".into(),
        params: json!({"action":"promote", "session":"ca-asst", "handle":"asst",
                       "reason":"lead", "with_subtree":with_subtree}),
    });
    assert!(resp.ok, "{:?}", resp.error);
    let requests = seen.lock().unwrap();
    let body = &requests.iter().find(|(_, path, _)| path == "/org/assistants/promote").unwrap().2;
    assert_eq!(body["with_subtree"], with_subtree);
    assert_eq!(body["expected_sessions"], json!(["ag-child"]));
    drop(requests);
    let st = state.lock().unwrap();
    assert_eq!(role_of(&st, "ca-asst"), Some(("mem_new".into(), MAIN)));
    assert_eq!(role_of(&st, "ag-child"), Some(((if with_subtree { "mem_new" } else { "mem_ep" }).into(), ASSISTANT)));
    drop(st);
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn antigravity_promote_with_subtree() { antigravity_promotion(true); }

#[test]
fn antigravity_promote_without_subtree() { antigravity_promotion(false); }

fn promote(state: &Arc<Mutex<DaemonState>>, caller: Caller, uid: &str) -> crate::control::protocol::Response {
    // Through the `org` MCP tool's route, as an agent calls it.
    crate::control::dispatch::dispatch_org(state, &Request {
        id: "t".into(),
        caller,
        method: "org".into(),
        params: json!({"action": "promote", "session": uid, "handle": "asst", "title": "Asst",
                       "team": "swarm", "reason": "owns the parser", "request_id": "p1"}),
    })
}

/// What the API answers a promote: a home unless the daemon refused one.
fn promoted_reply(body: &Value) -> String {
    let (home, why) = match body["home_refused"].as_str() {
        Some(why) => (Value::Null, json!(why)),
        None => (json!({"daemon_id": "d", "workspace_id": "ws-asst"}), Value::Null),
    };
    json!({
        "member": {"id": "mem_new", "handle": body["handle"], "manager_member_id": "mem_ep",
                   "manager_handle": "ep"},
        "promoted_from": "mem_ep", "notes": [], "home": home, "home_reason": why,
        "home_mark": if home.is_null() { Value::Null } else { json!({"state": "central"}) }, "version": 9,
    }).to_string()
}

#[test]
fn promoting_an_assistant_makes_it_a_main_with_a_home_and_a_notice() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("ca-main", "mem_ep", "agent")]);
    let root = tempfile::tempdir().unwrap();
    let (url, seen) = crate::items::org::test_stub(|method, path, body| match (method, path) {
        ("POST", "/org/assistants/promote") => (200, promoted_reply(body)),
        _ => (500, "{}".into()),
    });
    let state = rpc_state(&url, root.path());
    {
        let mut st = state.lock().unwrap();
        let mut shell = session("ca-shell", Some("t-sub"), Some("ca-main"), "ws-asst");
        shell.session_type = "bash".into();
        stamp(&mut shell.org, "mem_ep", ASSISTANT, "spawn:ca-main");
        st.sessions.insert("ca-shell".into(), shell);
        let mut cont = session("ca-cont", None, Some("ca-main"), "ws-cont");
        cont.continuous_task_id = Some("x".into());
        stamp(&mut cont.org, "mem_ep", ASSISTANT, "spawn:ca-main");
        st.sessions.insert("ca-cont".into(), cont);
    }
    // Refused here before the API is asked.
    for (uid, code) in [("ca-shell", "not_an_agent"), ("ca-main", "already_member"),
                        ("ca-plain", "not_an_assistant"), ("ca-cont", "continuous"),
                        ("ca-worker", "not_an_assistant")] {
        let err = promote(&state, Caller::session("ca-main"), uid).error.unwrap();
        assert!(matches!(err.code, ErrorCode::Conflict) && err.message.starts_with(code), "{uid}: {err:?}");
    }
    assert!(seen.lock().unwrap().is_empty(), "local refusals never reach the API");

    let resp = promote(&state, Caller::session("ca-main"), "ca-asst");
    assert!(resp.ok, "{:?}", resp.error);
    let out = resp.result.unwrap();
    assert_eq!((out["was_assistant_of"].as_str(), out["noticed"].as_bool()), (Some("mem_ep"), Some(true)));
    {
        let mut st = state.lock().unwrap();
        assert_eq!(main_member("ca-asst").as_deref(), Some("mem_new"), "the cache knows before the next beat");
        assert_eq!(stamped_member(st.sessions["ca-asst"].org.as_ref()), None);
        assert_eq!(of_session(&st.sessions["ca-asst"]).map(|m| m.acting_as), Some(MAIN));
        let ws = st.workspaces["ws-asst"].org.clone().unwrap();
        assert_eq!((ws.get("workspace_kind"), ws.get(crate::items::org::OFFICE_OF)),
                   (Some(&json!("home")), Some(&json!("mem_new"))));
        assert!(!ws.contains_key("stream_of"));
        // The backfill does not turn it back into an assistant.
        assert!(!backfill(&mut st).contains(&"ca-asst".to_string()));
        assert_eq!(stamped_member(st.sessions["ca-asst"].org.as_ref()), None);
        // Its own record says the same, so a restart before the next beat
        // (an empty cache) does not make it an assistant again either.
        let org = st.sessions["ca-asst"].org.clone().unwrap();
        assert_eq!((org.get(MEMBER_ID), org.get(ACTING_AS)), (Some(&json!("mem_new")), Some(&json!(MAIN))));
        crate::items::org::reset_cache_for_test();
        assert_eq!(of_session(&st.sessions["ca-asst"]).map(|m| (m.member_id, m.acting_as)),
                   Some(("mem_new".into(), MAIN)));
        assert!(!backfill(&mut st).contains(&"ca-asst".to_string()));
        assert!(!st.workspaces["ws-asst"].org.as_ref().unwrap().contains_key(IDLE_SINCE));
    }
    let notice = crate::notifications::get(root.path(), "ca-asst", "org-promoted:mem_new").unwrap().unwrap();
    let text = notice.to_string();
    assert!(text.contains("member asst") && text.contains("reporting to ep"), "{text}");
    let seen = seen.lock().unwrap();
    let (_, _, body) = seen.iter().find(|(m, _, _)| m == "POST").unwrap();
    assert!(body["pid"].as_str().unwrap().ends_with(":ca-asst"));
    assert!(body["actor"]["pid"].as_str().unwrap().ends_with(":ca-main"));
    assert_eq!((&body["handle"], &body["title"], &body["team"], &body["request_id"]),
               (&json!("asst"), &json!("Asst"), &json!("swarm"), &json!("p1")));
    assert!(body.get("session").is_none() && body.get("action").is_none());
    drop(seen);
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn an_assistant_in_its_members_home_is_promoted_without_taking_that_home() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("ca-main", "mem_ep", "agent")]);
    let root = tempfile::tempdir().unwrap();
    let (url, seen) = crate::items::org::test_stub(|method, path, body| match (method, path) {
        ("POST", "/org/assistants/promote") => (200, promoted_reply(body)),
        _ => (500, "{}".into()),
    });
    let state = rpc_state(&url, root.path());
    {
        let mut st = state.lock().unwrap();
        // ep's home, and a plain (not isolated) spawn working in it.
        let mut home = workspace("ws-ca-main", Some("home"));
        bridge::set(&mut home.org, crate::items::org::OFFICE_OF, json!("mem_ep"));
        st.workspaces.insert("ws-ca-main".into(), home);
        st.sessions.insert("ca-twin".into(), assistant("ca-twin", Some("t-ep"), "ca-main", "ws-ca-main", "mem_ep"));
        assert_eq!(home_refusal(&st, "ca-twin", "mem_ep"), Some("shared_checkout"));
        // An unclassified checkout (user-made) is not given away either, nor
        // an ephemeral one another member's main works in.
        st.workspaces.insert("ws-plain".into(), workspace("ws-plain", None));
        assert_eq!(home_refusal(&st, "ca-plain", "mem_ep"), Some("unclassified_checkout"));
        st.workspaces.insert("ws-ca-main".into(), workspace("ws-ca-main", Some("ephemeral")));
        assert_eq!(home_refusal(&st, "ca-twin", "mem_ep"), Some("shared_checkout"), "ep's main is in it");
        let mut home = workspace("ws-ca-main", Some("home"));
        bridge::set(&mut home.org, crate::items::org::OFFICE_OF, json!("mem_ep"));
        st.workspaces.insert("ws-ca-main".into(), home);
        // Its own stream is fine.
        assert_eq!(home_refusal(&st, "ca-asst", "mem_ep"), None);
    }
    let resp = promote(&state, Caller::session("ca-main"), "ca-twin");
    assert!(resp.ok, "{:?}", resp.error);
    let out = resp.result.unwrap();
    assert_eq!((&out["home"], &out["home_reason"], &out["home_marked_here"]),
               (&Value::Null, &json!("shared_checkout"), &json!(false)));
    let st = state.lock().unwrap();
    let ws = st.workspaces["ws-ca-main"].org.clone().unwrap();
    assert_eq!((ws.get("workspace_kind"), ws.get(crate::items::org::OFFICE_OF)),
               (Some(&json!("home")), Some(&json!("mem_ep"))), "ep keeps its home");
    assert_eq!(main_member("ca-twin").as_deref(), Some("mem_new"));
    drop(st);
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].2["home_refused"], "shared_checkout");
    drop(seen);
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn a_retried_promote_reaches_the_apis_replay_and_a_bare_one_does_not() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("ca-main", "mem_ep", "agent")]);
    let root = tempfile::tempdir().unwrap();
    let (url, seen) = crate::items::org::test_stub(|method, path, body| match (method, path) {
        // The API replays the stored result for the same request id.
        ("POST", "/org/assistants/promote") if body["request_id"] == "p1" => (200, promoted_reply(&json!({"handle": "asst"}))),
        ("POST", "/org/assistants/promote") => (409, r#"{"detail":{"code":"already_member","message":"already asst's main session"}}"#.into()),
        _ => (500, "{}".into()),
    });
    let state = rpc_state(&url, root.path());
    assert!(promote(&state, Caller::session("ca-main"), "ca-asst").ok);
    // The reply was lost; the caller retries with the same request id.
    let again = promote(&state, Caller::session("ca-main"), "ca-asst");
    assert!(again.ok, "{:?}", again.error);
    let again = again.result.unwrap();
    assert_eq!((again["member"]["id"].as_str(), again["was_assistant_of"].as_str()), (Some("mem_new"), Some("mem_ep")));
    assert_eq!(seen.lock().unwrap().iter().filter(|(method, path, _)| method == "POST" && path == "/org/assistants/promote").count(), 2);
    {
        let st = state.lock().unwrap();
        let ws = st.workspaces["ws-asst"].org.clone().unwrap();
        assert_eq!(ws.get(crate::items::org::OFFICE_OF), Some(&json!("mem_new")), "the retry keeps the home");
    }
    // Without a request id it is refused here, before the API.
    let bare = crate::control::dispatch::dispatch_org(&state, &Request {
        id: "t".into(), caller: Caller::session("ca-main"), method: "org".into(),
        params: json!({"action": "promote", "session": "ca-asst", "handle": "x", "reason": "r"}),
    });
    assert!(bare.error.unwrap().message.starts_with("already_member"));
    assert_eq!(seen.lock().unwrap().iter().filter(|(method, path, _)| method == "POST" && path == "/org/assistants/promote").count(), 2);
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn a_promote_whose_local_half_was_lost_is_finished_from_the_member_cache() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    let root = tempfile::tempdir().unwrap();
    let state = rpc_state("http://127.0.0.1:9", root.path());
    let mut st = state.lock().unwrap();
    let before = st.workspaces["ws-asst"].org.clone().unwrap();
    assert!(before.contains_key(STREAM_OF));
    // The API committed it, the brain died before stamping; the next beat's
    // cache names ca-asst as mem_new's main.
    crate::items::org::absorb_reply(&json!({"org": {"members": {
        "ca-main": {"id": "mem_ep", "handle": "ep", "kind": "agent", "acting_as": "main"},
        "ca-asst": {"id": "mem_new", "handle": "asst", "kind": "agent", "manager_handle": "ep", "acting_as": "main"},
    }}}), 1_700_000_000.0);
    assert_eq!(reconcile_promoted(&mut st), vec!["ca-asst".to_string()]);
    let org = st.sessions["ca-asst"].org.clone().unwrap();
    assert_eq!((org.get(MEMBER_ID), org.get(ACTING_AS)), (Some(&json!("mem_new")), Some(&json!(MAIN))));
    let ws = st.workspaces["ws-asst"].org.clone().unwrap();
    assert!(!ws.contains_key(STREAM_OF) && !ws.contains_key(IDLE_SINCE));
    assert!(reconcile_promoted(&mut st).is_empty(), "once");
    drop(st);
    let member = crate::items::org::cached_member("ca-asst");
    assert!(crate::items::org::notify_promoted(root.path(), "ca-asst", &member));
    let notice = crate::notifications::get(root.path(), "ca-asst", "org-promoted:mem_new").unwrap().unwrap();
    assert!(notice.to_string().contains("member asst (main session), reporting to ep"));
    // The promote's own notice and the recovery's are one notice.
    assert!(crate::items::org::notify_promoted(root.path(), "ca-asst", &member));
    kill_all(&state);
    crate::items::org::reset_cache_for_test();
}

#[test]
fn authoritative_assignment_recovers_a_stale_restored_stamp() {
    let _env = crate::test_support::env_lock();
    let mut state = DaemonState::default();
    state.sessions.insert("child".into(), assistant("child", None, "parent", "ws", "old"));
    // Simulate a restart from the old persisted record after the API committed.
    let restored = state.sessions["child"].org.clone();
    let assignments = json!({"child": "new"});
    assert_eq!(reconcile_assignments(&mut state, &assignments), vec!["child"]);
    assert_eq!(stamped_member(state.sessions["child"].org.as_ref()).as_deref(), Some("new"));
    assert!(reconcile_assignments(&mut state, &assignments).is_empty());
    state.sessions.get_mut("child").unwrap().org = restored;
    assert_eq!(reconcile_assignments(&mut state, &assignments), vec!["child"]);
    assert_eq!(role_of(&state, "child"), Some(("new".into(), ASSISTANT)));
    kill_st(&mut state);
}

#[test]
fn expected_subtree_stops_at_a_nested_member_main() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    members(&[("nested", "mem_nested", "agent")]);
    let mut state = DaemonState::default();
    state.sessions.insert("root".into(), assistant("root", None, "boss", "w", "old"));
    state.sessions.insert("child".into(), assistant("child", None, "root", "w", "old"));
    state.sessions.insert("sibling".into(), assistant("sibling", None, "boss", "w", "old"));
    state.sessions.insert("nested".into(), session("nested", None, Some("child"), "w"));
    state.sessions.insert("beyond".into(), assistant("beyond", None, "nested", "w", "mem_nested"));
    assert_eq!(crate::items::org::expected_subtree(&state, "root", true), vec!["child", "root"]);
    assert_eq!(crate::items::org::expected_subtree(&state, "root", false), vec!["child"]);
    kill_st(&mut state);
    crate::items::org::reset_cache_for_test();
}
#[test]
fn author_env_uses_the_spawn_stamp_and_clears_foreign_identity() {
    let _env = crate::test_support::env_lock();
    crate::items::org::reset_cache_for_test();
    let mut org = None;
    super::stamp(&mut org, "mem_right", super::ASSISTANT, "spawn:parent");
    let mut env = std::collections::HashMap::from([("CM_MEMBER_ID".into(), "mem_wrong".into())]);
    super::author_env("new-child", "codex", org.as_ref(), &mut env);
    assert_eq!(env.get("CM_MEMBER_ID").map(String::as_str), Some("mem_right"));
    super::author_env("shell", "bash", org.as_ref(), &mut env);
    assert!(!env.contains_key("CM_MEMBER_ID"));
    env.insert("CM_MEMBER_ID".into(), "mem_wrong".into());
    super::author_env("unknown", "codex", None, &mut env);
    assert!(!env.contains_key("CM_MEMBER_ID"));
}
