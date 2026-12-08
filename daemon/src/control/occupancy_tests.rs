// Real C1b admission boundaries. Included in methods::tests so these share
// the real API stub, spawn funnel and isolated HOME fixture.

#[derive(Default)]
struct C1bCentral {
    generation: u64,
    live: Option<Value>,
    claims: Vec<Value>,
    releases: Vec<Value>,
    observation_down: bool,
    processes: std::collections::HashMap<(String,u64),libc::pid_t>,
}

struct C1bFixture {
    state: Arc<Mutex<DaemonState>>,
    stub: StubApi,
    central: Arc<Mutex<C1bCentral>>,
    _host: OccupancyTestHost,
}

impl Drop for C1bFixture {
    fn drop(&mut self) {
        OCCUPANCY_REGISTER_OBSERVER.with(|observer|*observer.borrow_mut()=None);
        OCCUPANCY_EXIT_DELAY.with(|delay|*delay.borrow_mut()=None);
        OCCUPANCY_SPAWN_HOOKS.with(|hooks|hooks.borrow_mut().clear());
        set_spawn_program_override_for_test(None);
        kill_all_sessions(&self.state);
    }
}

fn c1b_fixture() -> C1bFixture {
    let state = make_state_arc();
    let wt = seed_mcp_spawn_fixture(&state, "ts-caller", None);
    let host = seed_occupancy_test_host(&state);
    let handle = state.lock().unwrap().messaging.clone();
    let daemon = handle.lock().unwrap().as_ref().unwrap().daemon_id.clone();
    let central = Arc::new(Mutex::new(C1bCentral { generation: 1, ..Default::default() }));
    let process_log=Arc::clone(&central);
    OCCUPANCY_REGISTER_OBSERVER.with(|observer|*observer.borrow_mut()=Some(Box::new(move |uid,pid| {
        let mut c=process_log.lock().unwrap();
        let incarnation=c.live.as_ref().and_then(|r|r["occupancy_id"].as_u64()).unwrap_or(0);
        c.processes.insert((uid.into(),incarnation),pid);
    })));
    let api_central = Arc::clone(&central);
    let api_state = Arc::clone(&state);
    let stub = spawn_routed_stub(move |method, path, body| {
        assert!(api_state.try_lock().is_ok(), "no daemon-state lock during admission API I/O");
        let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        let mut c = api_central.lock().unwrap();
        match (method, path) {
            ("GET", "/org/members/subject") => (200, json!({"member":{
                "id":"mem-existing", "handle":"subject", "status":"vacant", "occupancy_generation":c.generation,
                "home_workspace":{"daemon_id":daemon,"workspace_id":"ws-1","path":wt}
            }}).to_string()),
            ("POST", "/org/occupancy/claim") => {
                assert!(body["request_id"].is_string());
                assert!(body["reason"].is_string());
                if body["continuous_id"].is_null() { assert_eq!(body["member"], "subject"); }
                c.claims.push(body.clone());
                if let Some(live) = &c.live { return (200, live.to_string()); }
                c.generation += 1;
                let row = json!({"member_id":"mem-existing", "acting_as":"main",
                    "occupancy_id":c.generation + 10, "occupancy_generation":c.generation,
                    "session_uid":body["session_uid"],"workspace_id":body["workspace_id"]});
                c.live = Some(row.clone());
                (200, row.to_string())
            }
            ("POST", "/org/occupancy/release") => {
                if let Some(pid)=body["session_uid"].as_str().and_then(|uid|
                    body["occupancy_id"].as_u64().and_then(|id|c.processes.get(&(uid.into(),id)))) {
                    assert_ne!(unsafe {libc::kill(*pid,0)},0,"claim released while process {pid} was alive");
                }
                c.releases.push(body.clone());
                let released = c.live.as_ref().is_some_and(|row|
                    row["occupancy_id"] == body["occupancy_id"]
                    && row["occupancy_generation"] == body["occupancy_generation"]);
                if released { c.live = None; }
                (200, json!({"released":released}).to_string())
            }
            ("POST", "/org/occupancy/observe") => {
                if c.observation_down { return (500, r#"{"detail":"observation unavailable"}"#.into()); }
                let uid = body["sessions"][0]["session_uid"].as_str().unwrap();
                (200, json!({"occupancies":{uid:{"member_id":"mem-existing","acting_as":"main",
                    "occupancy_id":12,"occupancy_generation":2}}}).to_string())
            }
            _ => (404, r#"{"detail":"unused"}"#.into()),
        }
    });
    {
        let mut s = state.lock().unwrap();
        s.config.api_url = format!("http://127.0.0.1:{}", stub.port);
        s.config.api_token = "test-token".into();
        s.config.occupancy_admission = crate::config::OccupancyAdmission::On;
    }
    C1bFixture { state, stub, central, _host: host }
}

fn c1b_params(key: &str) -> Value {
    json!({"type":"codex","model":"gpt-6.1-sol","effort":"xhigh",
        "label":"C1b main","member":"subject","request_id":key})
}

fn c1b_plan(fixture: &C1bFixture, key: &str) -> crate::occupancy::MemberPlan {
    match crate::occupancy::member_plan(&fixture.state, &c1b_params(key), "ts-caller").unwrap() {
        crate::occupancy::MemberAdmission::Ready(plan) => plan,
        _ => panic!("a real CAS must admit this member"),
    }
}

fn c1b_hook(stage: &'static str, hook: impl FnOnce() + 'static) {
    OCCUPANCY_SPAWN_HOOKS.with(|hooks| { hooks.borrow_mut().insert(stage, Box::new(hook)); });
}

fn c1b_wait_stopped(pid: libc::pid_t) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(std::time::Instant::now() < until, "failed admission left process {pid} alive");
        std::thread::yield_now();
    }
}

#[test]
fn c1b_admission_off_kill_without_occupancy_record_ignores_held_store_slot() {
    with_temp_home(|| {
        let fixture=c1b_fixture();
        fixture.state.lock().unwrap().config.occupancy_admission=crate::config::OccupancyAdmission::Off;
        let handle=fixture.state.lock().unwrap().messaging.clone();
        let _slot=handle.lock().unwrap();
        let state=Arc::clone(&fixture.state);
        let (done_tx,done_rx)=std::sync::mpsc::channel();
        let worker=std::thread::spawn(move || {
            done_tx.send(kill_session(&state,&json!({"session_uid":"ts-caller"}),None)).unwrap();
        });
        assert!(done_rx.recv_timeout(std::time::Duration::from_millis(500)).expect("legacy off-mode kill blocked on store slot").is_ok());
        worker.join().unwrap();
        assert!(fixture.central.lock().unwrap().claims.is_empty());
    });
}

#[test]
fn c1b_member_replay_after_two_compensations_preserves_request_and_uid() {
    with_temp_home(|| {
        let fixture = c1b_fixture();
        let first = c1b_plan(&fixture, "stable-member");
        let uid = first.claim_guard.uid().to_owned();
        assert_eq!(first.org["occupancy_generation"], 2);
        drop(first); // real ClaimGuard compensation, not a synthetic state edit
        assert!(fixture.central.lock().unwrap().live.is_none());
        let second = c1b_plan(&fixture, "stable-member");
        assert_eq!(second.claim_guard.uid(), uid);
        assert_eq!(second.org["occupancy_generation"], 3);
        drop(second);
        let third = c1b_plan(&fixture, "stable-member");
        assert_eq!(third.claim_guard.uid(), uid);
        assert_eq!(third.org["occupancy_generation"], 4);
        drop(third);
        let c = fixture.central.lock().unwrap();
        assert_eq!(c.claims.len(), 3);
        assert_eq!(c.releases.len(), 3);
        assert!(c.claims.iter().all(|body| body == &c.claims[0]));
        assert_ne!(c.releases[0]["request_id"], c.releases[1]["request_id"]);
        assert_ne!(c.releases[1]["request_id"], c.releases[2]["request_id"]);
        assert!(c.live.is_none());
    });
}

#[test]
fn c1b_successful_member_replay_keeps_one_process_and_launch_metadata() {
    with_temp_home(|| {
        let fixture = c1b_fixture();
        set_spawn_program_override_for_test(Some(("/bin/sleep".into(), vec!["60".into()])));
        let params = c1b_params("completed-replay");
        let first = mcp_start_session(&fixture.state, &params, Some("ts-caller")).unwrap();
        let replay = mcp_start_session(&fixture.state, &params, Some("ts-caller")).unwrap();
        assert_eq!(replay["session_uid"], first["session_uid"]);
        assert_eq!(replay["launched"], true);
        assert_eq!(replay["request_id"], "completed-replay");
        assert_eq!(replay["member"]["occupancy_generation"], 2);
        assert_eq!(replay["worktree_path"], first["worktree_path"]);
        assert_eq!(fixture.central.lock().unwrap().claims.len(), 1);
        assert_eq!(fixture.state.lock().unwrap().sessions.len(), 2);
    });
}

#[test]
fn c1b_cancel_between_preparation_and_spawn_never_starts_a_process() {
    with_temp_home(|| {
        let fixture = c1b_fixture();
        let state = Arc::clone(&fixture.state);
        c1b_hook("before_lock", move || {
            let uid = state.lock().unwrap().occupancy_launches.values()
                .find(|r| r.kind == "member").unwrap().uid.clone();
            assert_eq!(crate::occupancy::cancel(&state, &uid, Some("ts-caller")).unwrap().unwrap()["cancelled"], true);
        });
        set_spawn_program_override_for_test(Some(("/bin/sleep".into(), vec!["60".into()])));
        let response = mcp_start_session(&fixture.state, &c1b_params("cancel-before-spawn"), Some("ts-caller")).unwrap();
        assert_eq!(response["launched"], false);
        assert_eq!(fixture.state.lock().unwrap().sessions.len(), 1, "only the caller remains");
        let c = fixture.central.lock().unwrap();
        assert_eq!(c.claims.len(), 1);
        assert!(!c.releases.is_empty());
        assert!(c.live.is_none());
    });
}

#[test]
fn c1b_cancel_after_final_check_waits_for_process_commit() {
    with_temp_home(|| {
        let fixture = c1b_fixture();
        let state = Arc::clone(&fixture.state);
        let cancel = Arc::new(Mutex::new(None));
        let cancel_result = Arc::clone(&cancel);
        c1b_hook("after_check", move || {
            let uid = state.lock().unwrap().occupancy_launches.values().find(|r| r.kind == "member").unwrap().uid.clone();
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                let result = crate::occupancy::cancel(&state, &uid, Some("ts-caller"));
                done_tx.send(result).unwrap();
            });
            started_rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
            assert!(done_rx.recv_timeout(std::time::Duration::from_millis(50)).is_err(), "cancel must wait behind the launch lock");
            *cancel_result.lock().unwrap() = Some((worker, done_rx));
        });
        set_spawn_program_override_for_test(Some(("/bin/sleep".into(), vec!["60".into()])));
        let response = mcp_start_session(&fixture.state, &c1b_params("cancel-after-check"), Some("ts-caller")).unwrap();
        let (worker, done_rx) = cancel.lock().unwrap().take().unwrap();
        assert!(done_rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap().unwrap().is_none(), "a committed process is no longer a queued cancellation");
        worker.join().unwrap();
        let uid = response["session_uid"].as_str().unwrap();
        assert!(fixture.state.lock().unwrap().sessions.contains_key(uid));
        assert_eq!(fixture.central.lock().unwrap().releases.len(), 0);
        assert!(fixture.central.lock().unwrap().live.is_some());
    });
}

#[test]
fn c1b_deadline_tick_releases_a_real_claim_and_prevents_spawn() {
    with_temp_home(|| {
        let fixture = c1b_fixture();
        let plan = c1b_plan(&fixture, "deadline-tick");
        let uid = plan.claim_guard.uid().to_owned();
        fixture.state.lock().unwrap().occupancy_launches.get_mut(&uid).unwrap().deadline = crate::agent_state::unix_now() - 1.0;
        crate::occupancy::tick(&fixture.state);
        assert!(fixture.central.lock().unwrap().live.is_none());
        assert!(!plan.claim_guard.before_spawn().unwrap());
        assert!(!fixture.state.lock().unwrap().sessions.contains_key(&uid));
        drop(plan);
    });
}

#[test]
fn c1b_commit_persist_failure_stops_the_real_process_before_compensation() {
    with_temp_home(|| {
        let fixture = c1b_fixture();
        let state = Arc::clone(&fixture.state);
        let spawned = Arc::new(Mutex::new(None));
        let pid_result = Arc::clone(&spawned);
        c1b_hook("after_spawn", move || {
            let s = state.lock().unwrap();
            let session = s.sessions.values().find(|s| s.uid != "ts-caller").unwrap();
            *pid_result.lock().unwrap() = Some(session.pid);
            std::fs::create_dir(s.messaging_root.join("occupancy-launches.json.tmp")).unwrap();
        });
        set_spawn_program_override_for_test(Some(("/bin/sleep".into(), vec!["60".into()])));
        let error = mcp_start_session(&fixture.state, &c1b_params("commit-failure"), Some("ts-caller")).unwrap_err();
        assert!(error.1.contains("persist occupancy"), "{error:?}");
        c1b_wait_stopped(spawned.lock().unwrap().unwrap());
        assert_eq!(fixture.state.lock().unwrap().sessions.len(), 1);
        let c = fixture.central.lock().unwrap();
        assert_eq!(c.claims.len(), 1);
        assert!(!c.releases.is_empty());
        assert!(c.live.is_none());
        drop(c);
        std::fs::remove_dir(fixture.state.lock().unwrap().messaging_root.join("occupancy-launches.json.tmp")).unwrap();
        let old_uid = fixture.central.lock().unwrap().claims[0]["session_uid"].clone();
        let retry = mcp_start_session(&fixture.state, &c1b_params("commit-failure"), Some("ts-caller")).unwrap();
        assert_eq!(retry["session_uid"], old_uid);
        assert_eq!(retry["member"]["occupancy_generation"], 3);
        assert_eq!(fixture.central.lock().unwrap().claims.len(), 2);
        assert_eq!(fixture.state.lock().unwrap().sessions.len(), 2);
    });
}

#[test]
fn c1b_failed_holder_stop_retains_the_claim_even_after_deadline() {
    with_temp_home(|| {
        let fixture = c1b_fixture();
        let state = Arc::clone(&fixture.state);
        c1b_hook("after_spawn", move || {
            let mut s = state.lock().unwrap();
            let session = s.sessions.values_mut().find(|s| s.uid != "ts-caller").unwrap();
            let uid = session.uid.clone();
            // Exercise the real holder-unavailable error path without a CM
            // holder on the lease. The underlying test child is a real sleep.
            session.holder_incarnation = Some(77);
            s.occupancy_launches.get_mut(&uid).unwrap().deadline = crate::agent_state::unix_now() - 1.0;
        });
        set_spawn_program_override_for_test(Some(("/bin/sleep".into(), vec!["60".into()])));
        let error = mcp_start_session(&fixture.state, &c1b_params("failed-holder-stop"), Some("ts-caller")).unwrap_err();
        assert!(error.1.contains("holder unavailable"), "{error:?}");
        crate::occupancy::tick(&fixture.state);
        assert!(fixture.central.lock().unwrap().live.is_some());
        assert!(fixture.central.lock().unwrap().releases.is_empty());
        let s = fixture.state.lock().unwrap();
        assert_eq!(s.sessions.len(), 2);
        let record = s.occupancy_launches.values().find(|r| r.kind == "member").unwrap();
        assert_eq!(record.state, "running");
        assert!(!record.release_pending);
        assert!(record.cleanup_pending);
        let uid=record.uid.clone();
        let pid=s.sessions[&uid].pid;
        drop(s);
        fixture.state.lock().unwrap().sessions.get_mut(&uid).unwrap().kill().unwrap();
        c1b_wait_stopped(pid);
        let until=std::time::Instant::now()+std::time::Duration::from_secs(3);
        while fixture.state.lock().unwrap().sessions.contains_key(&uid) {
            assert!(std::time::Instant::now()<until);
            std::thread::yield_now();
        }
        crate::occupancy::tick(&fixture.state);
        assert!(fixture.central.lock().unwrap().live.is_none());
        assert!(!fixture.state.lock().unwrap().occupancy_launches[&uid].cleanup_pending);
    });
}

#[test]
fn c1b_commit_compensation_does_not_reacquire_store_slot_under_launch_lock() {
    with_temp_home(|| {
        let fixture = c1b_fixture();
        let state = Arc::clone(&fixture.state);
        let holder = Arc::new(Mutex::new(None));
        let holder_result = Arc::clone(&holder);
        c1b_hook("after_spawn", move || {
            let handle = state.lock().unwrap().messaging.clone();
            let (held_tx, held_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                let _slot = handle.lock().unwrap();
                held_tx.send(()).unwrap();
                release_rx.recv_timeout(std::time::Duration::from_secs(3)).is_ok()
            });
            held_rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
            *holder_result.lock().unwrap() = Some((worker, release_tx));
            let root = state.lock().unwrap().messaging_root.clone();
            std::fs::create_dir(root.join("occupancy-launches.json.tmp")).unwrap();
        });
        set_spawn_program_override_for_test(Some(("/bin/sleep".into(), vec!["60".into()])));
        assert!(mcp_start_session(&fixture.state, &c1b_params("store-slot-order"), Some("ts-caller")).is_err());
        let (worker, release_tx) = holder.lock().unwrap().take().unwrap();
        release_tx.send(()).unwrap();
        assert!(worker.join().unwrap(), "completion/release waited for an earlier store slot while holding launch_lock");
        assert!(fixture.central.lock().unwrap().live.is_none());
        assert_eq!(fixture.state.lock().unwrap().sessions.len(), 1);
    });
}

#[test]
fn c1b_continuous_deferred_raw_spawn_cancels_standby_and_compensates_cas() {
    with_temp_home(|| {
        let fixture = c1b_fixture();
        fixture.central.lock().unwrap().observation_down = true;
        let wt = fixture.state.lock().unwrap().workspaces["ws-1"].worktree_path.clone().unwrap();
        let task = continuous_task("ct-c1b-deferred", crate::continuous::task::Engine::Claude,
            crate::continuous::task::RunMode::Fresh, &wt);
        crate::continuous::task::save(&task).unwrap();
        let error = trigger(&fixture.state, &Caller::operator("op-token"), &json!({"task_id":"ct-c1b-deferred"})).unwrap_err();
        assert!(error.1.contains("deferred before spawn"), "{error:?}");
        let c = fixture.central.lock().unwrap();
        assert_eq!(c.claims.len(), 1);
        assert!(!c.releases.is_empty());
        assert!(c.live.is_none());
        let uid = c.claims[0]["session_uid"].as_str().unwrap();
        let s = fixture.state.lock().unwrap();
        assert!(!s.sessions.contains_key(uid));
        assert_eq!(s.occupancy_launches[uid].state, "cancelled");
        assert!(!s.occupancy_launches[uid].release_pending);
        let task = crate::continuous::task::load_one("ct-c1b-deferred").unwrap();
        assert!(task.in_flight.is_none());
        assert_eq!(task.run_count, 0);
    });
}

#[test]
fn c1b_continuous_heartbeat_commit_wins_deferred_cancel_and_keeps_seat() {
    with_temp_home(|| {
        let fixture=c1b_fixture();
        fixture.central.lock().unwrap().observation_down=true;
        let wt=fixture.state.lock().unwrap().workspaces["ws-1"].worktree_path.clone().unwrap();
        let task=continuous_task("ct-c1b-race",crate::continuous::task::Engine::Claude,
            crate::continuous::task::RunMode::Fresh,&wt);
        crate::continuous::task::save(&task).unwrap();
        let state=Arc::clone(&fixture.state);
        let central=Arc::clone(&fixture.central);
        c1b_hook("continuous_deferred",move || {
            central.lock().unwrap().observation_down=false;
            {
                let mut s=state.lock().unwrap();
                let r=s.occupancy_launches.values_mut().find(|r|r.kind=="raw").unwrap();
                let model = r.params["model"].as_str().unwrap().to_owned();
                let effort = r.params["effort"].as_str().unwrap().to_owned();
                r.params["argv"] = json!(test_agent_argv("claude-code", &model, &effort, vec!["/bin/sleep".into(), "60".into()]));
            }
            crate::occupancy::tick(&state); // the actual heartbeat retry commits
            let (launch_state, reason, has_claim, has_session) = {
                let s=state.lock().unwrap();
                let r=s.occupancy_launches.values().find(|r|r.kind=="raw").unwrap();
                (r.state.clone(), r.reason.clone(), r.claim.as_ref().is_some_and(|c|c["occupancy_id"].is_number()), s.sessions.contains_key(&r.uid))
            };
            assert_eq!(launch_state, "running", "{reason}");
            assert!(has_claim,"handoff must retain its claim identity");
            assert!(has_session);
        });
        let response=trigger(&fixture.state,&Caller::operator("op-token"),&json!({"task_id":"ct-c1b-race"})).unwrap();
        assert_eq!(response["fired"],true);
        let uid=response["session_uid"].as_str().unwrap();
        assert!(fixture.state.lock().unwrap().sessions.contains_key(uid));
        let c=fixture.central.lock().unwrap();
        assert_eq!(c.claims.len(),1);
        assert!(c.releases.is_empty());
        assert!(c.live.is_some());
        let task=crate::continuous::task::load_one("ct-c1b-race").unwrap();
        assert_eq!(task.run_count,1);
        assert_eq!(task.current_session_uid.as_deref(),Some(uid));
    });
}

#[test]
fn c1b_detector_failure_compensates_and_same_key_retry_readmits() {
    with_temp_home(|| {
        let fixture=c1b_fixture();
        set_spawn_program_override_for_test(Some(("/bin/sleep".into(),vec!["60".into()])));
        let failure=crate::transcript_detect::set_force_spawn_failure_for_test(true);
        let params=c1b_params("detector-failure-retry");
        let error=mcp_start_session(&fixture.state,&params,Some("ts-caller")).unwrap_err();
        drop(failure);
        assert!(error.1.contains("failed to spawn transcript detector"),"{error:?}");
        let uid=fixture.central.lock().unwrap().claims[0]["session_uid"].as_str().unwrap().to_owned();
        assert!(!fixture.state.lock().unwrap().sessions.contains_key(&uid));
        assert!(fixture.state.lock().unwrap().exited_tombstone(&uid).is_some());
        assert!(fixture.central.lock().unwrap().live.is_none());
        let retry=mcp_start_session(&fixture.state,&params,Some("ts-caller")).unwrap();
        assert_eq!(retry["session_uid"],uid);
        assert_eq!(retry["member"]["occupancy_generation"],3);
        assert!(fixture.state.lock().unwrap().sessions.contains_key(&uid));
        assert_eq!(fixture.central.lock().unwrap().claims.len(),2);
    });
}

#[test]
fn c1b_unwind_after_registry_insertion_stops_process_before_claim_release() {
    with_temp_home(|| {
        let fixture=c1b_fixture();
        let state=Arc::clone(&fixture.state);
        let spawned=Arc::new(Mutex::new(None));
        let pid_result=Arc::clone(&spawned);
        c1b_hook("after_spawn",move || {
            let pid=state.lock().unwrap().sessions.values().find(|s|s.uid!="ts-caller").unwrap().pid;
            *pid_result.lock().unwrap()=Some(pid);
            panic!("injected unwind after registry insertion");
        });
        set_spawn_program_override_for_test(Some(("/bin/sleep".into(),vec!["60".into()])));
        let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
            mcp_start_session(&fixture.state,&c1b_params("unwind-after-spawn"),Some("ts-caller"))));
        assert!(result.is_err());
        c1b_wait_stopped(spawned.lock().unwrap().unwrap());
        assert_eq!(fixture.state.lock().unwrap().sessions.len(),1);
        let c=fixture.central.lock().unwrap();
        assert!(!c.releases.is_empty());
        assert!(c.live.is_none());
    });
}

#[test]
fn c1b_cancel_and_tick_wait_for_store_slot_before_taking_launch_lock() {
    with_temp_home(|| {
        let fixture=c1b_fixture();
        for kind in ["cancel","tick"] {
            let plan=c1b_plan(&fixture,kind);
            let uid=plan.claim_guard.uid().to_owned();
            if kind=="tick" {
                fixture.state.lock().unwrap().occupancy_launches.get_mut(&uid).unwrap().deadline=crate::agent_state::unix_now()-1.0;
            }
            let handle=fixture.state.lock().unwrap().messaging.clone();
            let slot=handle.lock().unwrap();
            let lock=crate::occupancy::launch_lock(&fixture.state,&uid);
            let state=Arc::clone(&fixture.state);
            let worker_uid=uid.clone();
            let (started_tx,started_rx)=std::sync::mpsc::channel();
            let (done_tx,done_rx)=std::sync::mpsc::channel();
            let worker=std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                if kind=="cancel" {crate::occupancy::cancel(&state,&worker_uid,Some("ts-caller")).unwrap();}
                else {crate::occupancy::tick(&state);}
                done_tx.send(()).unwrap();
            });
            started_rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
            assert!(done_rx.recv_timeout(std::time::Duration::from_millis(50)).is_err());
            assert!(lock.try_lock().is_ok(),"{kind} acquired launch_lock while waiting for store slot");
            drop(slot);
            done_rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
            worker.join().unwrap();
            assert!(fixture.central.lock().unwrap().live.is_none());
            drop(plan);
        }
    });
}

#[test]
fn c1b_first_stop_timeout_second_stop_success_keeps_compensation_pending() {
    with_temp_home(|| {
        let fixture=c1b_fixture();
        let delay=Arc::new(std::sync::Barrier::new(2));
        OCCUPANCY_EXIT_DELAY.with(|slot|*slot.borrow_mut()=Some(Arc::clone(&delay)));
        let central=Arc::clone(&fixture.central);
        let timed_out=Arc::new(std::sync::atomic::AtomicBool::new(false));
        let timeout_result=Arc::clone(&timed_out);
        c1b_hook("stop_timeout",move || {
            assert!(central.lock().unwrap().live.is_some());
            assert!(central.lock().unwrap().releases.is_empty(),"no release before actual exit confirmation");
            timeout_result.store(true,std::sync::atomic::Ordering::SeqCst);
        });
        // The first stop must return its timeout while the reaper is still
        // paused. Only ProcessCleanup's second stop is allowed to unblock it.
        c1b_hook("cleanup_retry",move || {delay.wait();});
        let state=Arc::clone(&fixture.state);
        c1b_hook("after_spawn",move || {
            let mut s=state.lock().unwrap();
            let uid=s.sessions.values().find(|s|s.uid!="ts-caller").unwrap().uid.clone();
            s.occupancy_launches.get_mut(&uid).unwrap().deadline=crate::agent_state::unix_now()-1.0;
        });
        set_spawn_program_override_for_test(Some(("/bin/sleep".into(),vec!["60".into()])));
        let error=mcp_start_session(&fixture.state,&c1b_params("first-stop-timeout"),Some("ts-caller")).unwrap_err();
        assert!(error.1.contains("exit was not confirmed"),"{error:?}");
        assert!(timed_out.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(fixture.state.lock().unwrap().sessions.len(),1);
        let uid=fixture.central.lock().unwrap().claims[0]["session_uid"].as_str().unwrap().to_owned();
        assert!(fixture.state.lock().unwrap().occupancy_launches[&uid].release_pending);
        crate::occupancy::tick(&fixture.state);
        assert!(fixture.central.lock().unwrap().live.is_none());
        assert!(!fixture.state.lock().unwrap().occupancy_launches[&uid].release_pending);
    });
}

#[test]
fn c1b_continuous_failed_stop_without_standby_journals_claim_until_exit() {
    with_temp_home(|| {
        let fixture=c1b_fixture();
        let wt=fixture.state.lock().unwrap().workspaces["ws-1"].worktree_path.clone().unwrap();
        let task=continuous_task("ct-c1b-no-standby",crate::continuous::task::Engine::Claude,
            crate::continuous::task::RunMode::Fresh,&wt);
        crate::continuous::task::save(&task).unwrap();
        // Keep the real raw funnel but replace the test engine program.
        let state=Arc::clone(&fixture.state);
        c1b_hook("after_check",move || {
            // No standby record exists on a successful first observation.
            assert!(state.lock().unwrap().occupancy_launches.is_empty());
        });
        let state=Arc::clone(&fixture.state);
        c1b_hook("continuous_before_commit",move || {
            let mut s=state.lock().unwrap();
            s.sessions.values_mut().find(|s|s.uid!="ts-caller").unwrap().holder_incarnation=Some(77);
            drop(s);
            panic!("continuous initialization failed after spawn");
        });
        // compose_continuous_spawn_params uses this existing test override.
        set_spawn_program_override_for_test(Some(("/bin/sleep".into(),vec!["60".into()])));
        let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||trigger(&fixture.state,
            &Caller::operator("op-token"),&json!({"task_id":"ct-c1b-no-standby"}))));
        assert!(result.is_err());
        let uid=fixture.central.lock().unwrap().claims[0]["session_uid"].as_str().unwrap().to_owned();
        {
            let s=fixture.state.lock().unwrap();
            let r=s.occupancy_launches.values().find(|r|r.uid==uid).unwrap();
            assert!(r.cleanup_pending);
            assert!(r.claim.as_ref().is_some_and(|c|c["occupancy_id"].is_number()));
            assert!(!r.release_pending);
        }
        assert!(fixture.central.lock().unwrap().live.is_some());
        let pid=fixture.state.lock().unwrap().sessions[&uid].pid;
        fixture.state.lock().unwrap().sessions.get_mut(&uid).unwrap().kill().unwrap();
        c1b_wait_stopped(pid);
        let until=std::time::Instant::now()+std::time::Duration::from_secs(3);
        while fixture.state.lock().unwrap().sessions.contains_key(&uid) {
            assert!(std::time::Instant::now()<until);
            std::thread::yield_now();
        }
        crate::occupancy::tick(&fixture.state);
        assert!(fixture.central.lock().unwrap().live.is_none());
        assert!(!fixture.state.lock().unwrap().occupancy_launches.values().any(|r|r.uid==uid&&r.cleanup_pending));
    });
}

#[test]
fn c1b_task_promotion_resolves_actor_only_after_releasing_launch_lock() {
    with_temp_home(|| {
        let fixture=c1b_fixture();
        let mut plan=c1b_plan(&fixture,"task-promotion");
        let uid=plan.claim_guard.uid().to_owned();
        let wt=plan.worktree_path.clone();
        let state=Arc::clone(&fixture.state);
        let slot_holder=Arc::new(Mutex::new(None));
        let holder_result=Arc::clone(&slot_holder);
        c1b_hook("after_check",move || {
            let handle=state.lock().unwrap().messaging.clone();
            let (held_tx,held_rx)=std::sync::mpsc::channel();
            let (release_tx,release_rx)=std::sync::mpsc::channel();
            let worker=std::thread::spawn(move || {
                let _slot=handle.lock().unwrap();
                held_tx.send(()).unwrap();
                release_rx.recv_timeout(std::time::Duration::from_secs(3)).is_ok()
            });
            held_rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
            *holder_result.lock().unwrap()=Some((worker,release_tx));
        });
        let lock=crate::occupancy::launch_lock(&fixture.state,&uid);
        let holder_result=Arc::clone(&slot_holder);
        c1b_hook("before_promotion",move || {
            assert!(lock.try_lock().is_ok(),"session_actor must not run under launch_lock");
            let (worker,release_tx)=holder_result.lock().unwrap().take().unwrap();
            release_tx.send(()).unwrap();
            assert!(worker.join().unwrap());
        });
        let response=start_session_with_origin(&fixture.state,&json!({
            "uid":uid,"workspace_id":"ws-1","working_dir":wt,"label":"promotion",
            "argv":test_agent_argv("codex", "gpt-6.1-sol", "xhigh", vec!["/bin/sleep".into(), "60".into()]),"session_type":"codex","model":"gpt-6.1-sol","effort":"xhigh",
            "task_id":"task-promote","org":plan.org,
        }),crate::session_watch::default_watcher_spawn_fn(),false,OccupancySpawn::Claimed(&mut plan.claim_guard)).unwrap();
        plan.claim_guard.finish_initialization();
        assert_eq!(response["session_uid"],uid);
        assert!(fixture.state.lock().unwrap().sessions.contains_key(&uid));
    });
}

#[test]
fn c1b_claim_attached_after_admission_snapshot_is_retained_on_failed_stops() {
    with_temp_home(|| {
        let fixture=c1b_fixture();
        fixture.central.lock().unwrap().observation_down=true;
        let wt=fixture.state.lock().unwrap().workspaces["ws-1"].worktree_path.clone().unwrap();
        let task=continuous_task("ct-c1b-attach-race",crate::continuous::task::Engine::Claude,
            crate::continuous::task::RunMode::Fresh,&wt);
        crate::continuous::task::save(&task).unwrap();
        let state=Arc::clone(&fixture.state);
        let central=Arc::clone(&fixture.central);
        c1b_hook("before_claim_attach",move || {
            central.lock().unwrap().observation_down=false;
            // The real heartbeat creates Admission from claim=None before
            // the trigger gets to its normal attach_claim call below.
            crate::occupancy::tick(&state);
        });
        let state=Arc::clone(&fixture.state);
        let central=Arc::clone(&fixture.central);
        let attached=Arc::new(std::sync::atomic::AtomicBool::new(false));
        let attached_result=Arc::clone(&attached);
        c1b_hook("before_lock",move || {
            let uid={let s=state.lock().unwrap();
                let r=s.occupancy_launches.values().find(|r|r.kind=="raw").unwrap();
                assert!(r.claim.is_none());
                assert_eq!(r.state,"admitting");
                r.uid.clone()};
            let claim=central.lock().unwrap().live.clone().unwrap();
            crate::occupancy::attach_claim(&state,&uid,&claim).unwrap();
            attached_result.store(true,std::sync::atomic::Ordering::SeqCst);
        });
        let state=Arc::clone(&fixture.state);
        c1b_hook("after_spawn",move || {
            let mut s=state.lock().unwrap();
            let session=s.sessions.values_mut().find(|s|s.uid!="ts-caller").unwrap();
            session.holder_incarnation=Some(77); // both real stop attempts fail
            let uid=session.uid.clone();
            s.occupancy_launches.get_mut(&uid).unwrap().deadline=crate::agent_state::unix_now()-1.0;
        });
        set_spawn_program_override_for_test(Some(("/bin/sleep".into(),vec!["60".into()])));
        let response=trigger(&fixture.state,&Caller::operator("op-token"),&json!({"task_id":"ct-c1b-attach-race"})).unwrap();
        assert!(attached.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(response["fired"],true);
        let uid=response["session_uid"].as_str().unwrap().to_owned();
        {
            let s=fixture.state.lock().unwrap();
            let r=&s.occupancy_launches[&uid];
            assert!(r.launch_generation>0);
            assert!(r.claim.as_ref().is_some_and(|c|c["occupancy_id"].is_number()));
            assert!(r.cleanup_pending);
            assert!(!r.release_pending);
        }
        crate::occupancy::tick(&fixture.state);
        assert!(fixture.central.lock().unwrap().releases.is_empty());
        assert!(fixture.central.lock().unwrap().live.is_some());
        let pid=fixture.state.lock().unwrap().sessions[&uid].pid;
        fixture.state.lock().unwrap().sessions.get_mut(&uid).unwrap().kill().unwrap();
        c1b_wait_stopped(pid);
        let until=std::time::Instant::now()+std::time::Duration::from_secs(3);
        while fixture.state.lock().unwrap().sessions.contains_key(&uid) {
            assert!(std::time::Instant::now()<until);
            std::thread::yield_now();
        }
        crate::occupancy::tick(&fixture.state);
        assert!(fixture.central.lock().unwrap().live.is_none());
        assert!(!fixture.state.lock().unwrap().occupancy_launches[&uid].cleanup_pending);
    });
}

fn c1b_restore_entry(fixture: &C1bFixture) -> (PathBuf, crate::manifest::ManifestEntry) {
    let wt = fixture.state.lock().unwrap().workspaces["ws-1"].worktree_path.clone().unwrap();
    let mut entry = me("ts-ffffffffffffffff-7", "codex");
    entry.org = Some(serde_json::from_value(json!({"member_id":"mem-existing","acting_as":"main"})).unwrap());
    (wt, entry)
}

#[test]
fn c1b_restore_standby_cancelled_at_spawn_boundary_never_spawns() {
    with_temp_home(|| {
        let fixture = c1b_fixture();
        let (wt, entry) = c1b_restore_entry(&fixture);
        fixture.central.lock().unwrap().observation_down = true;
        let pending = restore_one_session_launch(&fixture.state, "ws-1", &wt, &entry, None, false).unwrap();
        assert_eq!(pending["standby"], true);
        fixture.central.lock().unwrap().observation_down = false;
        let state = Arc::clone(&fixture.state);
        let uid = entry.uid.clone();
        c1b_hook("before_lock", move || {
            assert_eq!(crate::occupancy::cancel(&state, &uid, None).unwrap().unwrap()["cancelled"], true);
        });
        recovery_test_restore_program(true);
        let response = restore_one_session_launch(&fixture.state, "ws-1", &wt, &entry, None, false).unwrap();
        recovery_test_restore_program(false);
        assert_eq!(response["launched"], false);
        assert!(!fixture.state.lock().unwrap().sessions.contains_key(&entry.uid));
        assert!(fixture.central.lock().unwrap().releases.is_empty(), "observation does not own a claim");
    });
}

#[test]
fn c1b_restore_standby_expiring_after_spawn_stops_the_process() {
    with_temp_home(|| {
        let fixture = c1b_fixture();
        let (wt, entry) = c1b_restore_entry(&fixture);
        fixture.central.lock().unwrap().observation_down = true;
        assert_eq!(restore_one_session_launch(&fixture.state, "ws-1", &wt, &entry, None, false).unwrap()["standby"], true);
        fixture.central.lock().unwrap().observation_down = false;
        let state = Arc::clone(&fixture.state);
        let uid = entry.uid.clone();
        let spawned = Arc::new(Mutex::new(None));
        let pid_result = Arc::clone(&spawned);
        c1b_hook("after_spawn", move || {
            let mut s = state.lock().unwrap();
            *pid_result.lock().unwrap() = Some(s.sessions[&uid].pid);
            s.occupancy_launches.get_mut(&uid).unwrap().deadline = crate::agent_state::unix_now() - 1.0;
        });
        recovery_test_restore_program(true);
        let response = restore_one_session_launch(&fixture.state, "ws-1", &wt, &entry, None, false).unwrap();
        recovery_test_restore_program(false);
        assert_eq!(response["launched"], false);
        c1b_wait_stopped(spawned.lock().unwrap().unwrap());
        assert!(!fixture.state.lock().unwrap().sessions.contains_key(&entry.uid));
        assert!(fixture.central.lock().unwrap().releases.is_empty());
    });
}
