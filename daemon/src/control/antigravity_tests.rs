// Rust-only launched process fixture. Successful identities come from the
// child's real open descriptors and loopback API; reports traverse Unix IPC.
struct AgyFixture {
    worktree: TempDir,
    state: Arc<Mutex<DaemonState>>,
    previous_socket: Option<std::ffi::OsString>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    server: Option<std::thread::JoinHandle<()>>,
}
impl Drop for AgyFixture {
    fn drop(&mut self) {
        kill_all_sessions(&self.state);
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(server) = self.server.take() {
            server.join().unwrap();
        }
        match self.previous_socket.take() {
            Some(s) => std::env::set_var("CM_DAEMON_SOCKET", s),
            None => std::env::remove_var("CM_DAEMON_SOCKET"),
        }
    }
}
impl AgyFixture {
    fn launch(&self, label: &str) -> String {
        mcp_start_session(
            &self.state,
            &json!({"type":"antigravity","label":label}),
            Some("ts-aa-1"),
        )
        .unwrap()["session_uid"]
            .as_str()
            .unwrap()
            .to_string()
    }
    fn directory(&self, uid: &str) -> PathBuf {
        PathBuf::from(std::env::var_os("HOME").unwrap())
            .join(".cm/antigravity")
            .join(uid)
    }
    fn id(&self, uid: &str, file: &str) -> String {
        let path = self.directory(uid).join(file);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            if let Ok(id) = std::fs::read_to_string(&path) {
                if !id.is_empty() {
                    return id;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fixture did not publish {}",
                path.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    fn command(&self, uid: &str, command: &str) {
        std::fs::write(self.directory(uid).join("command"), command).unwrap();
    }
    fn request(
        &self,
        uid: &str,
        report: &Value,
        kind: &str,
        barrier: Option<&std::path::Path>,
    ) -> PathBuf {
        let dir = self.directory(uid);
        let name = uuid::Uuid::new_v4().to_string();
        let request = dir.join(format!("{name}.request"));
        let reply = dir.join(format!("{name}.reply"));
        let frame = json!({"id":name,"caller":{"session_uid":uid},"method":"session.agent_report","params":report});
        std::fs::write(&request, serde_json::to_vec(&frame).unwrap()).unwrap();
        self.command(
            uid,
            &format!(
                "{kind}|{}|{}|{}",
                request.display(),
                reply.display(),
                barrier
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or("-".into())
            ),
        );
        reply
    }
    fn reply(&self, path: &std::path::Path) -> Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Ok(bytes) = std::fs::read(path) {
                if let Ok(reply) = serde_json::from_slice(&bytes) { return reply; }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "no hook reply at {}",
                path.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    fn report(&self, uid: &str, report: &Value) -> Value {
        let file = self.request(uid, report, "hook", None);
        self.reply(&file)
    }
    fn rotate(&self, uid: &str) -> String {
        let old = self.id(uid, "current-id");
        self.command(uid, "rotate");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let id = self.id(uid, "current-id");
            if id != old {
                return id;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}
fn agy_fixture() -> AgyFixture {
    let worktree = tempfile::tempdir().unwrap();
    run_git(worktree.path(), &["init", "-q"]);
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let binary = home.join("agy-test");
    let output = std::process::Command::new("rustc")
        .args(["--edition=2021"])
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/antigravity_agent.rs"))
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::copy(&binary, binary.with_extension("peer")).unwrap();
    let data = crate::antigravity::app_data().unwrap();
    std::fs::create_dir_all(data.join("cache")).unwrap();
    std::fs::create_dir_all(data.join("brain")).unwrap();
    std::fs::write(
        data.join("cache/onboarding.json"),
        r#"{"onboardingComplete":true}"#,
    )
    .unwrap();
    let state = state_with_workspace("ws-agy", &worktree);
    {
        let mut s = state.lock().unwrap();
        s.config.antigravity = crate::antigravity::Config {
            enabled: true,
            binary,
        };
        s.config.mcp_server_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../mcp_server/server.py")
            .to_string_lossy()
            .into_owned();
        s.workspaces.get_mut("ws-agy").unwrap().main_repo_path =
            Some(worktree.path().to_path_buf());
    }
    let socket = home.join("hook.sock");
    let previous_socket = std::env::var_os("CM_DAEMON_SOCKET");
    std::env::set_var("CM_DAEMON_SOCKET", &socket);
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = stop.clone();
    let shared = state.clone();
    let server = std::thread::spawn(move || {
        use std::os::fd::AsRawFd;
        while !done.load(std::sync::atomic::Ordering::SeqCst) {
            if let Ok((mut stream, _)) = listener.accept() {
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
                let mut credentials = unsafe { std::mem::zeroed::<libc::ucred>() };
                let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
                assert_eq!(
                    unsafe {
                        libc::getsockopt(
                            stream.as_raw_fd(),
                            libc::SOL_SOCKET,
                            libc::SO_PEERCRED,
                            (&mut credentials as *mut libc::ucred).cast(),
                            &mut len,
                        )
                    },
                    0
                );
                let req = crate::control::wire::read_request(&mut stream)
                    .unwrap()
                    .unwrap();
                let response = crate::control::dispatch::dispatch_request_with_peer_pid(
                    &shared,
                    &req,
                    Some(credentials.pid as u32),
                )
                .into_response();
                crate::control::wire::write_response(&mut stream, &response).unwrap();
            } else {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    });
    insert_session(&state, "ts-aa-1", "ws-agy");
    AgyFixture {
        worktree,
        state,
        previous_socket,
        stop,
        server: Some(server),
    }
}
fn agy_report(uid: &str, cwd: &std::path::Path, id: &str) -> Value {
    json!({"session_uid":uid,"kind":"antigravity_hook","event":"SessionStart","payload":{
        "conversationId":id,"transcriptPath":crate::antigravity::transcript_path(id).unwrap(),"workspacePaths":[cwd]}})
}
#[test]
fn antigravity_off_by_default_refuses_before_spawning() {
    let state = make_state_arc();
    let error =
        mcp_start_session(&state, &json!({"type":"antigravity","label":"off"}), None).unwrap_err();
    assert!(error.1.contains("[antigravity] enabled = true"));
    assert!(state.lock().unwrap().sessions.is_empty());
    let config: crate::config::DaemonConfig = toml::from_str("").unwrap();
    assert!(!config.antigravity.enabled);
}

#[test]
fn antigravity_initial_prompts_wait_for_each_launches_loaded_cm_tools() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let mut uids = Vec::new();
        for label in ["pending MCP A", "pending MCP B"] {
            let launched = mcp_start_session(
                &fixture.state,
                &json!({"type":"antigravity","label":label,"prompt":"call CM ping"}),
                Some("ts-aa-1"),
            )
            .unwrap();
            uids.push(launched["session_uid"].as_str().unwrap().to_owned());
        }
        // Advance the real composer/paint gate, without completing MCP init.
        for _ in 0..8 {
            for uid in &uids {
                fixture.command(uid, "paint");
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let attempts = |uid: &str| {
            let state = fixture.state.lock().unwrap();
            let attempts = state.sessions[uid]
                .prompt_delivery.as_ref().unwrap().lock().unwrap().attempts;
            attempts
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !fixture.directory(&uids[0]).join("mcp-queried").exists() && attempts(&uids[0]) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "delivery never reached MCP/composer readiness"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            attempts(&uids[0]),
            0,
            "initial prompt was typed before this agy loaded CM tools"
        );
        assert_eq!(attempts(&uids[1]), 0);
        // Shared HOME/worktree is not readiness: B becoming ready must not
        // release A. Each launch's own authenticated API must supply the tools.
        std::fs::write(fixture.directory(&uids[1]).join("mcp-ready"), "ready").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while attempts(&uids[1]) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "ready launch never received its prompt"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            attempts(&uids[0]),
            0,
            "another launch's ready MCP state released A"
        );
        std::fs::write(fixture.directory(&uids[0]).join("mcp-ready"), "ready").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while attempts(&uids[0]) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "ready launch never received its prompt"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });
}

#[test]
fn antigravity_mcp_readiness_fails_closed_and_has_a_bounded_wait() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let uid = fixture.launch("readiness refusal");
        fixture.id(&uid, "current-id");
        let ready = json!({"spec":{"serverName":"claude-manager"},"status":"MCP_SERVER_STATUS_READY",
            "tools":[{"name":"ping"},{"name":"list_sessions"}]});
        let mut pending = ready.clone();
        pending["status"] = json!("MCP_SERVER_STATUS_PENDING");
        let mut incomplete = ready.clone();
        incomplete["tools"] = json!([{"name":"ping"}]);
        let mut unrelated = ready.clone();
        unrelated["spec"]["serverName"] = json!("unrelated");
        for states in [
            json!([]),
            json!([pending]),
            json!([incomplete]),
            json!([unrelated]),
            json!([ready.clone(), ready.clone()]),
        ] {
            std::fs::write(
                fixture.directory(&uid).join("mcp-state.json"),
                json!({"states":states}).to_string(),
            )
            .unwrap();
            assert_eq!(
                wait_for_antigravity_mcp(
                    &fixture.state,
                    &uid,
                    std::time::Duration::from_millis(150)
                ),
                Err("antigravity_cm_mcp_not_ready")
            );
            assert!(fixture.state.lock().unwrap().sessions[&uid]
                .prompt_delivery
                .is_none());
        }
        std::fs::write(
            fixture.directory(&uid).join("mcp-state.json"),
            json!({"states":[ready]}).to_string(),
        )
        .unwrap();
        assert!(
            wait_for_antigravity_mcp(&fixture.state, &uid, std::time::Duration::from_secs(1))
                .is_ok()
        );
    });
}

#[test]
fn antigravity_readiness_failures_are_counted_in_health_after_session_removal() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let uid = fixture.launch("readiness counter");
        fixture.id(&uid, "current-id");
        assert_eq!(daemon_health(&fixture.state).unwrap()["antigravity"]["readiness_failure_total"], 0);
        let ticket = super::super::prompt_delivery::Receipt::pending();
        assert!(!antigravity_mcp_delivery_ready(&fixture.state, &uid, &ticket,
            std::time::Duration::from_millis(150)));
        assert_eq!(ticket.lock().unwrap().reason, Some("antigravity_cm_mcp_not_ready"));
        std::fs::write(fixture.directory(&uid).join("mcp-ready"), "ready").unwrap();
        assert!(antigravity_mcp_delivery_ready(&fixture.state, &uid,
            &super::super::prompt_delivery::Receipt::pending(), std::time::Duration::from_secs(1)));
        // A successful wait does not add a failure. The final timeout is one
        // failure regardless of the number of API polls it took.
        assert_eq!(daemon_health(&fixture.state).unwrap()["antigravity"]["readiness_failure_total"], 1);
        kill_all_sessions(&fixture.state);
        assert!(!antigravity_mcp_delivery_ready(&fixture.state, &uid,
            &super::super::prompt_delivery::Receipt::pending(), std::time::Duration::ZERO));
        let health = daemon_health(&fixture.state).unwrap();
        assert_eq!(health["antigravity"]["mcp_readiness_timeout_seconds"], 60);
        assert_eq!(health["antigravity"]["readiness_failure_total"], 2);
        assert_eq!(health["antigravity"]["readiness_failures"]["antigravity_cm_mcp_not_ready"], 1);
        assert_eq!(health["antigravity"]["readiness_failures"]["session_gone"], 1);
    });
}

#[test]
fn antigravity_picker_create_and_add_bind_only_the_launched_conversation() {
    with_home_and_repo("agyrepo", |home, name| {
        let fixture = agy_fixture();
        let first = fresh_test_uid();
        let create = json!({"uid":first,"workspace_id":"ws-agy-new","label":"from picker",
            "engine":"antigravity","repo_url":name,"slug":"agy-picker"});
        fixture.state.lock().unwrap().config.antigravity.enabled = false;
        assert!(create_session(&fixture.state, &create).unwrap_err().1.contains("disabled"));
        assert!(!home.join(".cm/worktrees/agyrepo-agy-picker").exists());
        fixture.state.lock().unwrap().config.antigravity.enabled = true;
        let mut seeded = create.clone();
        seeded["seed_from"] = json!("no");
        assert!(create_session(&fixture.state, &seeded).unwrap_err().1.contains("snapshots"));
        let created = create_session(&fixture.state, &create).expect("New Workspace");
        let path = PathBuf::from(created["worktree_path"].as_str().unwrap());
        assert!(path.join(".git").exists());
        assert_eq!(created["model"], crate::antigravity::MODEL);
        assert_eq!(created["effort"], crate::antigravity::EFFORT);
        let second = fresh_test_uid();
        let added = add_session(&fixture.state, &json!({"uid":second,"workspace_id":"ws-agy-new",
            "label":"additional","engine":"antigravity","model":"gemini-4-neon","effort":"xhigh"})).expect("Add Session");
        assert_eq!(created["worktree_path"], added["worktree_path"]);
        for uid in [&first, &second] {
            let id = fixture.id(uid, "current-id");
            assert_eq!(fixture.report(uid, &agy_report(uid, &path, &id))["ok"], true);
            let state = fixture.state.lock().unwrap();
            let session = &state.sessions[uid];
            assert_eq!(session.session_type, "antigravity");
            assert_eq!(session.workspace_id, "ws-agy-new");
            assert!(session.managed_by_uid.is_none());
        }
        let raw = json!({"uid":fresh_test_uid(),"workspace_id":"ws-agy-new","label":"raw",
            "argv":["agy"],"env":{},"working_dir":path,"session_type":"antigravity"});
        assert!(start_session(&fixture.state, &raw).unwrap_err().1.contains("raw launch"));
    });
}

#[test]
fn antigravity_usage_is_operator_only_and_runs_the_quota_subcommand() {
    use crate::control::dispatch::{dispatch_request, DispatchOutcome};
    with_temp_home(|| {
        let fixture = agy_fixture();
        let mut request = crate::control::protocol::Request {
            id: "quota".into(), caller: Caller::session("ts-aa-1"),
            method: "usage.antigravity".into(), params: json!({}),
        };
        let call = |r: &crate::control::protocol::Request| dispatch_request(&fixture.state, r).into_response();
        assert_eq!(call(&request).error.unwrap().code, ErrorCode::Unauthorized);
        request.caller = Caller::operator("test");
        request.params = json!({"binary":"forbidden"});
        assert_eq!(call(&request).error.unwrap().code, ErrorCode::InvalidParams);
        request.params = json!({});
        let pending = dispatch_request(&fixture.state, &request);
        assert!(matches!(pending, DispatchOutcome::Deferred(_)));
        let data = pending.into_response().result.unwrap();
        assert_eq!(data["groups"][0]["limits"][0]["percent"], 25.0);
        assert_eq!(data["groups"][0]["limits"][1]["percent"], 87.5);
        fixture.state.lock().unwrap().config.antigravity.enabled = false;
        assert!(call(&request).error.unwrap().message.contains("disabled"));
    });
}

#[test]
fn antigravity_enabled_rpc_spawn_accepts_the_real_models_empty_config_placeholder() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let config = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".gemini/config");
        assert!(!config.join("mcp_config.json").exists());
        // Private scratch-daemon RPC, with the same caller envelope/method
        // as the lane, using only the private Rust server and hook fixture.
        let mut stream =
            std::os::unix::net::UnixStream::connect(std::env::var_os("CM_DAEMON_SOCKET").unwrap())
                .unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let request = crate::control::protocol::Request {
            id: "enabled-after-models".into(),
            caller: Caller::session("ts-aa-1"),
            method: "mcp_start_session".into(),
            params: json!({"type":"antigravity","label":"empty-config regression"}),
        };
        crate::control::wire::write_request(&mut stream, &request).unwrap();
        let response = crate::control::wire::read_response(&mut stream)
            .unwrap()
            .unwrap();
        assert!(response.ok, "enabled fresh spawn failed: {response:?}");
        let result = response.result.unwrap();
        let uid = result["session_uid"].as_str().unwrap();
        let id = fixture.id(uid, "current-id");
        assert_eq!(
            fixture.report(uid, &agy_report(uid, fixture.worktree.path(), &id))["ok"],
            true
        );
        let installed: Value =
            serde_json::from_slice(&std::fs::read(config.join("mcp_config.json")).unwrap())
                .unwrap();
        assert!(installed["mcpServers"]["claude-manager"].is_object());
    });
}

#[test]
fn antigravity_installer_accepts_empty_and_whitespace_config_placeholders() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let server = fixture.state.lock().unwrap().config.mcp_server_path.clone();
        let config = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".gemini/config");
        std::fs::create_dir_all(&config).unwrap();
        for blank in ["", " \r\n\t"] {
            for file in ["mcp_config.json", "hooks.json"] {
                std::fs::write(config.join(file), blank).unwrap();
            }
            crate::antigravity::install(Some(&server)).unwrap();
            let mcp: Value =
                serde_json::from_slice(&std::fs::read(config.join("mcp_config.json")).unwrap())
                    .unwrap();
            let hooks: Value =
                serde_json::from_slice(&std::fs::read(config.join("hooks.json")).unwrap()).unwrap();
            assert!(mcp["mcpServers"]["claude-manager"].is_object());
            assert!(hooks["claude-manager"]["Stop"].is_array());
        }
    });
}

#[test]
fn antigravity_installer_refuses_malformed_nonblank_config_without_replacing_it() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let server = fixture.state.lock().unwrap().config.mcp_server_path.clone();
        let config = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".gemini/config");
        std::fs::create_dir_all(&config).unwrap();
        for file in ["mcp_config.json", "hooks.json"] {
            for name in ["mcp_config.json", "hooks.json"] {
                std::fs::write(config.join(name), "{}").unwrap();
            }
            let path = config.join(file);
            std::fs::write(&path, "{broken").unwrap();
            let error = crate::antigravity::install(Some(&server)).unwrap_err();
            assert!(error.contains(path.to_str().unwrap()), "{error}");
            assert_eq!(std::fs::read_to_string(path).unwrap(), "{broken");
        }
    });
}
#[test]
fn antigravity_spawn_binds_only_process_owned_distinct_conversations() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let a = fixture.launch("one");
        let b = fixture.launch("two");
        let ai = fixture.id(&a, "current-id");
        let bi = fixture.id(&b, "current-id");
        assert_ne!(ai, bi);
        for (uid, id) in [(&a, &ai), (&b, &bi)] {
            let report = agy_report(uid, fixture.worktree.path(), id);
            let accepted = fixture.report(uid, &report);
            assert_eq!(accepted["ok"], true, "{accepted}");
            let generation = fixture.state.lock().unwrap().sessions[uid].generation;
            assert_eq!(fixture.report(uid, &report)["ok"], true);
            assert_eq!(
                fixture.state.lock().unwrap().sessions[uid].generation,
                generation
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let bytes = fixture.state.lock().unwrap().sessions[uid]
                    .fanout
                    .snapshot_since(None)
                    .bytes;
                if String::from_utf8_lossy(&bytes).contains("AGY owned fixture") {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "no PTY output for attach"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let s = fixture.state.lock().unwrap();
            assert_eq!(
                s.sessions[uid].transcript_path.as_deref(),
                crate::antigravity::transcript_path(id).unwrap().to_str()
            );
            let request = crate::control::protocol::Request {
                id: "attach".into(),
                caller: Caller::operator("test"),
                method: "session.attach".into(),
                params: json!({"uid":uid}),
            };
            drop(s);
            assert!(
                crate::control::dispatch::dispatch_request(&fixture.state, &request)
                    .into_response()
                    .ok
            );
        }
        let rows = list_sessions(&fixture.state, &json!({}), Some("ts-aa-1")).unwrap();
        for (uid, id) in [(&a, &ai), (&b, &bi)] {
            let row = rows
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["session_uid"] == uid.as_str())
                .unwrap();
            assert_eq!(row["type"], "antigravity");
            assert_eq!(row["transcript_id"], id.as_str());
            assert_eq!(
                row["transcript_path"],
                json!(crate::antigravity::transcript_path(id).unwrap())
            );
        }
        let mut substitution = agy_report(&a, fixture.worktree.path(), &ai);
        substitution["payload"]["modelName"] = json!("unexpected-model");
        assert_eq!(fixture.report(&a, &substitution)["ok"], false);
        substitution["payload"]["modelName"] = json!("gemini-4-neon-xhigh");
        assert_eq!(fixture.report(&a, &substitution)["ok"], true);
        let foreign = fixture.report(&a, &agy_report(&a, fixture.worktree.path(), &bi));
        assert_eq!(foreign["ok"], false);
        assert!(foreign["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not claimed"));
    });
}

#[test]
fn antigravity_transport_requires_the_bound_launched_root() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let a = fixture.launch("one");
        let b = fixture.launch("two");
        let ai = fixture.id(&a, "current-id");
        let bi = fixture.id(&b, "current-id");
        let transport = |uid: &str| json!({"session_uid":uid,"kind":"antigravity_transport"});
        assert_eq!(fixture.report(&a, &transport(&a))["ok"], false);
        assert_eq!(fixture.report(&a, &agy_report(&a, fixture.worktree.path(), &ai))["ok"], true);
        assert_eq!(fixture.report(&b, &agy_report(&b, fixture.worktree.path(), &bi))["ok"], true);
        let ar = fixture.report(&a, &transport(&a));
        let br = fixture.report(&b, &transport(&b));
        assert_eq!(ar["ok"], true, "{ar}");
        assert_eq!(br["ok"], true, "{br}");
        assert_eq!(ar["result"]["conversation_id"], ai);
        assert_eq!(br["result"]["conversation_id"], bi);
        assert_ne!(ar["result"]["port"], br["result"]["port"]);
        assert_eq!(fixture.report(&a, &transport(&b))["ok"], false);
        fixture.rotate(&a);
        assert_eq!(fixture.report(&a, &transport(&a))["ok"], false);
    });
}

#[test]
fn antigravity_hook_turn_edges_use_authenticated_bound_conversation() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let uid = fixture.launch("turn edges");
        let id = fixture.id(&uid, "current-id");
        let mut report = agy_report(&uid, fixture.worktree.path(), &id);
        report["event"] = json!("PreInvocation");
        assert_eq!(fixture.report(&uid, &report)["ok"], true);
        let state = fixture.state.lock().unwrap();
        let before = crate::agent_state::current(&state.sessions[&uid]);
        assert_eq!(before.state, crate::agent_state::State::Working);
        assert_eq!(before.turn_seq, 1);
        drop(state);
        report["event"] = json!("Stop");
        report["payload"]["fullyIdle"] = json!(false);
        assert_eq!(fixture.report(&uid, &report)["ok"], true);
        assert_eq!(crate::agent_state::current(&fixture.state.lock().unwrap().sessions[&uid]).state,
                   crate::agent_state::State::WorkingBackground);
        report["payload"]["fullyIdle"] = json!(true);
        assert_eq!(fixture.report(&uid, &report)["ok"], true);
        std::thread::sleep(std::time::Duration::from_millis(1600));
        let after = crate::agent_state::current(&fixture.state.lock().unwrap().sessions[&uid]);
        assert_eq!(after.state, crate::agent_state::State::Idle);
        assert_eq!(after.turn_seq, 1);
        assert!(after.last_turn.ended_at.is_some());
    });
}

#[test]
fn antigravity_authenticated_stop_clears_osc_overflow() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let uid = fixture.launch("overflow");
        let id = fixture.id(&uid, "current-id");
        let mut report = agy_report(&uid, fixture.worktree.path(), &id);
        report["event"] = json!("PreInvocation");
        assert_eq!(fixture.report(&uid, &report)["ok"], true);
        let fanout = fixture.state.lock().unwrap().sessions[&uid].fanout.clone();
        for _ in 0..129 { fanout.push(b"\x1b]7501;state=working:app=antigravity\x07"); }
        {
            let state = fixture.state.lock().unwrap();
            let current = crate::agent_state::current(&state.sessions[&uid]);
            assert_ne!(current.state, crate::agent_state::State::Unknown);
            assert!(state.sessions[&uid].agent_state.lock().unwrap().inputs.agy_osc_overflow);
        }
        report["event"] = json!("Stop");
        report["payload"]["fullyIdle"] = json!(true);
        assert_eq!(fixture.report(&uid, &report)["ok"], true);
        std::thread::sleep(std::time::Duration::from_millis(1600));
        let state = fixture.state.lock().unwrap();
        assert_eq!(crate::agent_state::current(&state.sessions[&uid]).state, crate::agent_state::State::Idle);
        assert!(!state.sessions[&uid].agent_state.lock().unwrap().inputs.agy_osc_overflow);
    });
}

#[test]
fn antigravity_interrupt_is_bound_and_idempotent_without_stop_hook() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let uid = fixture.launch("interrupt");
        let id = fixture.id(&uid, "current-id");
        assert_eq!(fixture.report(&uid, &agy_report(&uid, fixture.worktree.path(), &id))["ok"], true);
        let request = json!({"session_uid":uid,"request_id":"agy-interrupt-once","note":"cancel current turn"});
        let first = interrupt_session(&fixture.state, &request, Some("ts-aa-1")).unwrap();
        assert_eq!(first["status"], "uncertain");
        let bytes = std::fs::read(fixture.directory(&uid).join("input-bytes")).unwrap_or_default();
        assert!(bytes.windows(1).any(|w| w == b"\x1b"));
        let second = interrupt_session(&fixture.state, &request, Some("ts-aa-1")).unwrap();
        assert_eq!(second, first);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(std::fs::read(fixture.directory(&uid).join("input-bytes")).unwrap_or_default(), bytes);
    });
}

#[test]
fn antigravity_osc_interrupt_fragmented_status_and_monitor_state() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let uid = fixture.launch("osc interrupt");
        let id = fixture.id(&uid, "current-id");
        assert_eq!(fixture.report(&uid, &agy_report(&uid, fixture.worktree.path(), &id))["ok"], true);
        let fanout = fixture.state.lock().unwrap().sessions[&uid].fanout.clone();
        fanout.push(b"\x1b]7501;state=working:app=antigravity\x07");
        fanout.push(b"\x1b]7501;state=idle:app=antigravity\x07");
        let a = crate::agent_state::current(&fixture.state.lock().unwrap().sessions[&uid]);
        assert_eq!(a.state, crate::agent_state::State::Idle);
        assert_eq!(a.last_turn.status, Some(crate::agent_state::TurnStatus::Interrupted));
        fanout.push(b"\x1b]7501;state=blocked:kind=permission:app=antigravity\x1b");
        fanout.push(b"\\");
        let waiting = crate::agent_state::current(&fixture.state.lock().unwrap().sessions[&uid]);
        assert_eq!(waiting.state, crate::agent_state::State::WaitingOnHuman);
        fanout.push(b"\x1b]7501;state=error:app=antigravity:msg=NDI5\x07");
        assert_eq!(crate::agent_state::current(&fixture.state.lock().unwrap().sessions[&uid]).state,
            crate::agent_state::State::Errored);
    });
}

#[test]
fn antigravity_send_input_submits_one_prompt_to_its_own_pty() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let a = fixture.launch("input one");
        let b = fixture.launch("input two");
        let _ = fixture.id(&a, "current-id");
        let _ = fixture.id(&b, "current-id");
        let text = "unique-antigravity-input-123";
        let reply = send_input(&fixture.state, &json!({"session_uid":a,"text":text}), Some("ts-aa-1")).unwrap();
        assert_eq!(reply["ok"], true);
        let path = fixture.directory(&a).join("input-bytes");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            let bytes = std::fs::read(&path).unwrap_or_default();
            if bytes.windows(5).any(|w| w == b"\x1b[13u") {
                let received = String::from_utf8_lossy(&bytes);
                assert_eq!(received.matches(text).count(), 1);
                assert!(!std::fs::read(fixture.directory(&b).join("input-bytes")).unwrap_or_default().windows(text.len()).any(|w| w == text.as_bytes()));
                break;
            }
            assert!(std::time::Instant::now() < deadline, "prompt was not submitted: {bytes:?}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    });
}

#[test]
fn antigravity_restart_rechecks_provenance_before_stopping() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        fixture.state.lock().unwrap().daemon_sessions_path = Some(PathBuf::from(std::env::var_os("HOME").unwrap()).join("sessions.json"));
        let uid = fixture.launch("restart");
        let id = fixture.id(&uid, "current-id");
        assert_eq!(fixture.report(&uid, &agy_report(&uid, fixture.worktree.path(), &id))["ok"], true);
        fixture.state.lock().unwrap().restarting = true;
        assert!(antigravity_restart_preflight(&fixture.state, &json!({"uid":uid})).is_err());
        fixture.state.lock().unwrap().restarting = false;
        let mut identity = antigravity_restart_preflight(&fixture.state, &json!({"uid":uid})).unwrap();
        identity["generation"] = json!(999999);
        assert!(kill_session(&fixture.state, &json!({"session_uid":uid,"antigravity_restart":identity}), None).is_err());
        assert!(fixture.state.lock().unwrap().sessions.contains_key(&uid));
        let identity = antigravity_restart_preflight(&fixture.state, &json!({"uid":uid})).unwrap();
        std::fs::remove_file(crate::antigravity::transcript_path(&id).unwrap()).unwrap();
        assert!(kill_session(&fixture.state, &json!({"session_uid":uid,"antigravity_restart":identity}), None).is_err());
        assert!(fixture.state.lock().unwrap().sessions.contains_key(&uid));
    });
}

#[test]
fn antigravity_revive_preserves_conversation_and_rejects_missing_or_wrong_provenance() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let manifest = PathBuf::from(std::env::var_os("HOME").unwrap()).join("daemon-sessions.json");
        fixture.state.lock().unwrap().daemon_sessions_path = Some(manifest);
        let uid = fixture.launch("resume");
        let id = fixture.id(&uid, "current-id");
        assert_eq!(fixture.report(&uid, &agy_report(&uid, fixture.worktree.path(), &id))["ok"], true);
        let record = crate::resume_identity::lookup_uid(&fixture.state.lock().unwrap(), &uid).unwrap().unwrap();
        let path = record.entry.transcript_path.clone().unwrap();
        assert!(crate::antigravity::validate_resume(&record, "wrong", fixture.worktree.path(), &id, Some(&path)).is_err());
        assert!(crate::antigravity::validate_resume(&record, "ws-agy", fixture.worktree.path(), &id, Some("/tmp/forged")).is_err());
        kill_session(&fixture.state, &json!({"session_uid":uid}), None).unwrap();
        poll_until_session_removed(&fixture.state, &uid);
        let wrong_worktree = fixture.worktree.path().join("must-not-create");
        assert!(revive_session(&fixture.state, &json!({"uid":uid,"worktree_path":wrong_worktree})).is_err());
        assert!(!wrong_worktree.exists());
        assert!(revive_session(&fixture.state, &json!({"uid":uid,"task_id":"wrong-task"})).is_err());
        assert!(!fixture.state.lock().unwrap().sessions.contains_key(&uid));
        // Reload the durable archive as a new brain would.
        fixture.state.lock().unwrap().resume_history = Mutex::new(Default::default());
        revive_session(&fixture.state, &json!({"uid":uid})).unwrap();
        let state = fixture.state.lock().unwrap();
        assert_eq!(state.sessions[&uid].transcript_path.as_deref(), Some(path.as_str()));
        assert_eq!(state.workspaces["ws-agy"].worktree_path.as_deref(), Some(fixture.worktree.path()));
        drop(state);
        kill_session(&fixture.state, &json!({"session_uid":uid}), None).unwrap();
        poll_until_session_removed(&fixture.state, &uid);
        std::fs::remove_file(&path).unwrap();
        assert!(revive_session(&fixture.state, &json!({"uid":uid})).unwrap_err().1.contains("transcript is missing"));
        assert!(!fixture.state.lock().unwrap().sessions.contains_key(&uid));
        std::fs::write(&path, "{\"step_index\":0,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-12-07T00:00:00Z\",\"content\":\"<USER_REQUEST>hello</USER_REQUEST>\"}\n").unwrap();
        let db = crate::antigravity::app_data().unwrap().join("conversations").join(format!("{id}.db"));
        std::fs::remove_file(&db).unwrap();
        assert!(revive_session(&fixture.state, &json!({"uid":uid})).unwrap_err().1.contains("database is missing"));
        std::fs::write(&db, "fixture").unwrap();
        // Exercise the startup restore composer separately from revive.
        let cache = TaskModelCache::new();
        restore_one_session_with(&fixture.state, "ws-agy", fixture.worktree.path(), &record.entry, Some(&cache)).unwrap();
        assert_eq!(fixture.state.lock().unwrap().sessions[&uid].transcript_path.as_deref(), Some(path.as_str()));
    });
}
#[test]
fn antigravity_reports_refuse_unclaimed_children_nested_processes_and_missing_peer() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let uid = fixture.launch("root");
        let id = fixture.id(&uid, "current-id");
        let valid = agy_report(&uid, fixture.worktree.path(), &id);
        assert_eq!(
            session_agent_report(&fixture.state, &valid, Some(&uid))
                .unwrap_err()
                .0,
            ErrorCode::Unauthorized
        );
        let forged = uuid::Uuid::new_v4().to_string();
        let denied = fixture.report(&uid, &agy_report(&uid, fixture.worktree.path(), &forged));
        assert_eq!(denied["ok"], false);
        assert!(denied["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not claimed"));
        fixture.command(&uid, "child");
        let child = fixture.id(&uid, "child-id");
        let denied = fixture.report(&uid, &agy_report(&uid, fixture.worktree.path(), &child));
        assert_eq!(denied["ok"], false);
        assert!(denied["error"]["message"]
            .as_str()
            .unwrap()
            .contains("child"));
        let path = fixture.request(&uid, &valid, "nested", None);
        let denied = fixture.reply(&path);
        assert_eq!(denied["ok"], false);
        assert!(denied["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nested"));
        assert!(fixture.state.lock().unwrap().sessions[&uid]
            .transcript_path
            .is_none());
        for (field, bad) in [
            ("transcriptPath", json!("/tmp/forged.jsonl")),
            ("workspacePaths", json!(["/unrelated"])),
        ] {
            let mut bad_report = valid.clone();
            bad_report["payload"][field] = bad;
            assert_eq!(fixture.report(&uid, &bad_report)["ok"], false);
        }
        assert_eq!(fixture.report(&uid, &valid)["ok"], true);
    });
}
#[test]
fn antigravity_delayed_report_cannot_rollback_newer_binding_or_incarnation() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let uid = fixture.launch("ordered");
        let a = fixture.id(&uid, "current-id");
        let report_a = agy_report(&uid, fixture.worktree.path(), &a);
        assert_eq!(fixture.report(&uid, &report_a)["ok"], true);
        let barrier = fixture.directory(&uid).join("allow-old-hook");
        let delayed = fixture.request(&uid, &report_a, "hook", Some(&barrier));
        let peer = PathBuf::from(format!("{}.peer", delayed.display()));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !peer.exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        let b = fixture.rotate(&uid);
        let report_b = agy_report(&uid, fixture.worktree.path(), &b);
        assert_eq!(fixture.report(&uid, &report_b)["ok"], true);
        let generation = fixture.state.lock().unwrap().sessions[&uid].generation;
        fixture.state.lock().unwrap().daemon_sessions_path =
            Some(fixture.directory(&uid).join("daemon-sessions.json"));
        crate::agent_state::save_checked(&fixture.state).unwrap();
        {
            let mut state = fixture.state.lock().unwrap();
            let session = state.sessions.get_mut(&uid).unwrap();
            // Adoption constructs a fresh cell from the surviving process.
            // Exercise the real disk sidecar, not StateCell serde directly.
            session.agent_state = crate::agent_state::StateCell::for_process(session.pid);
            assert!(session
                .agent_state
                .lock()
                .unwrap()
                .antigravity_order
                .is_none());
            assert!(session
                .agent_state
                .lock()
                .unwrap()
                .antigravity_executable
                .is_none());
            assert!(crate::agent_state::restore(&state).unwrap() >= 1);
            let cell = state.sessions[&uid].agent_state.lock().unwrap();
            assert_eq!(cell.antigravity_order.as_ref().unwrap().conversation, b);
            assert!(cell.antigravity_executable.is_some());
        }
        std::fs::write(barrier, "go").unwrap();
        let stale = fixture.reply(&delayed);
        assert_eq!(stale["ok"], false);
        assert!(stale["error"]["message"]
            .as_str()
            .unwrap()
            .contains("stale"));
        let state = fixture.state.lock().unwrap();
        assert_eq!(state.sessions[&uid].generation, generation);
        assert_eq!(
            state.sessions[&uid].transcript_path.as_deref(),
            crate::antigravity::transcript_path(&b).unwrap().to_str()
        );
        let order = state.sessions[&uid]
            .agent_state
            .lock()
            .unwrap()
            .antigravity_order
            .clone()
            .unwrap();
        let mut different = order.root.clone();
        different.session_start += 1;
        assert!(!order.permits(&different, order.sequence + 1, &b));
    });
}

#[test]
fn antigravity_config_reload_keeps_the_launched_executable_identity() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let uid = fixture.launch("binary A");
        let id = fixture.id(&uid, "current-id");
        let binary_a = fixture
            .state
            .lock()
            .unwrap()
            .config
            .antigravity
            .binary
            .clone();
        let binary_b = binary_a.with_file_name("agy-reloaded");
        std::fs::copy(&binary_a, &binary_b).unwrap();
        let path = crate::config::default_config_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            format!(
                "[antigravity]\nenabled = true\nbinary = {}\n",
                serde_json::to_string(&binary_b).unwrap()
            ),
        )
        .unwrap();
        reload_config(&fixture.state).unwrap();
        assert_eq!(
            fixture.state.lock().unwrap().config.antigravity.binary,
            binary_b
        );
        // Reload precedes the first hook: identity must have been pinned by
        // launch, not learned from a previous (possibly forged) report.
        assert_eq!(
            fixture.report(&uid, &agy_report(&uid, fixture.worktree.path(), &id))["ok"],
            true
        );
    });
}

// The test-only pause is after the preflight/capture and before either spawn
// backend. A separate thread replaces the executable while spawn is paused;
// neither test relies on timing or on an invented conversation UUID.
fn antigravity_exec_replacement_race(atomic_replace: bool) {
    with_temp_home(|| {
        use std::os::unix::fs::MetadataExt;
        let fixture = agy_fixture();
        let binary = fixture.state.lock().unwrap().config.antigravity.binary.clone();
        let original_inode = std::fs::metadata(&binary).unwrap().ino();
        let mut changed = std::fs::read(&binary).unwrap();
        changed.extend_from_slice(b"different executable content after preflight");
        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let (changed_tx, changed_rx) = std::sync::mpsc::channel();
        let (uid_tx, uid_rx) = std::sync::mpsc::channel();
        let target = binary.clone();
        let replacement = std::thread::spawn(move || {
            paused_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            if atomic_replace {
                let next = target.with_extension("replacement");
                std::fs::copy(&target, &next).unwrap();
                // Identical bytes and a different inode exercise the dev/ino
                // fence independently of the content hash.
                std::fs::rename(next, &target).unwrap();
                assert_ne!(std::fs::metadata(&target).unwrap().ino(), original_inode);
            } else {
                std::fs::write(&target, &changed).unwrap();
                assert_eq!(std::fs::metadata(&target).unwrap().ino(), original_inode);
            }
            changed_tx.send(()).unwrap();
        });
        ANTIGRAVITY_BEFORE_EXEC.with(|hook| *hook.borrow_mut() = Some(Box::new(move |uid| {
            uid_tx.send(uid.to_owned()).unwrap();
            paused_tx.send(()).unwrap();
            changed_rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        })));
        ANTIGRAVITY_SPAWNED_PID.with(|pid| pid.set(None));
        let result = mcp_start_session(&fixture.state,
            &json!({"type":"antigravity","label":"capture-exec race"}), Some("ts-aa-1"));
        replacement.join().unwrap();
        let uid = uid_rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap();
        let error = result.expect_err("a changed executable was acknowledged as an agy spawn");
        assert!(error.1.contains("antigravity launch executable changed"), "{error:?}");
        assert!(!fixture.state.lock().unwrap().sessions.contains_key(&uid), "mismatched child escaped into registry");
        let pid = ANTIGRAVITY_SPAWNED_PID.with(|pid| pid.take()).expect("test must reach actual spawn");
        assert!(!PathBuf::from(format!("/proc/{pid}")).exists(), "mismatched child was not reaped");
    });
}

#[test]
fn antigravity_capture_exec_atomic_replace_is_refused_before_ack() {
    antigravity_exec_replacement_race(true);
}

#[test]
fn antigravity_capture_exec_same_inode_overwrite_is_refused_before_ack() {
    antigravity_exec_replacement_race(false);
}

#[test]
fn antigravity_preflight_descriptor_stays_immutable_during_source_overwrite() {
    with_temp_home(|| {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let fixture = agy_fixture();
        let binary = fixture.state.lock().unwrap().config.antigravity.binary.clone();
        let (executable, image) = crate::antigravity_provenance::Executable::open(&binary).unwrap();
        let descriptor = format!("/proc/{}/fd/{}", std::process::id(), image.as_raw_fd());
        let mut attempted_write = std::fs::OpenOptions::new().write(true).open(&descriptor).unwrap();
        assert!(attempted_write.write_all(b"overwrite").is_err(), "preflight image was writable");
        drop(attempted_write);
        let original = std::fs::read(&binary).unwrap();
        std::fs::write(&binary, b"temporary in-place replacement during probes").unwrap();
        for argument in ["--version", "models"] {
            let output = std::process::Command::new(&descriptor).arg(argument).output().unwrap();
            assert!(output.status.success(), "sealed preflight probe failed");
            assert!(String::from_utf8_lossy(&output.stdout).contains(
                if argument == "--version" { "1.5.21" } else { "gemini-4-neon" }));
        }
        assert!(executable.verify_file(&mut std::fs::File::open(&binary).unwrap()).is_err());
        std::fs::write(&binary, original).unwrap();
        executable.verify_file(&mut std::fs::File::open(&binary).unwrap()).unwrap();
    });
}

#[test]
fn antigravity_exec_verification_skips_wrapper_argv_and_accepts_exec_or_child() {
    with_temp_home(|| {
        struct Reap(std::process::Child);
        impl Drop for Reap {
            fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); }
        }
        let fixture = agy_fixture();
        let config = fixture.state.lock().unwrap().config.clone();
        for (uid, script) in [
            ("ts-ba-1", "sleep 0.05; exec \"$@\""),
            ("ts-ba-2", "sleep 0.05; \"$@\" & wait"),
        ] {
            let (program, args, _, executable) = crate::antigravity::launch(&config.antigravity,
                uid, fixture.worktree.path(), "gemini-4-neon", "xhigh", Some(&config.mcp_server_path), None).unwrap();
            let child = Reap(std::process::Command::new("/bin/sh")
                .args(["-c", script, "cap-wrapper"]).arg(program).args(args)
                .env("CM_TUI_SESSION_ID", uid).spawn().unwrap());
            executable.verify_spawn(child.0.id(), uid, true).unwrap();
            // Ensure the fixture armed its parent-death signal before reaping.
            fixture.id(uid, "current-id");
        }
    });
}

#[test]
fn antigravity_old_executable_without_hash_cannot_authenticate_a_hook() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let uid = fixture.launch("old executable pin");
        let id = fixture.id(&uid, "current-id");
        {
            let state = fixture.state.lock().unwrap();
            let mut cell = state.sessions[&uid].agent_state.lock().unwrap();
            let mut old = serde_json::to_value(cell.antigravity_executable.as_ref().unwrap()).unwrap();
            old.as_object_mut().unwrap().remove("sha256");
            cell.antigravity_executable = Some(serde_json::from_value(old).unwrap());
        }
        let report = fixture.report(&uid, &agy_report(&uid, fixture.worktree.path(), &id));
        assert_eq!(report["ok"], false, "old inode-only pin conferred launch authority");
        assert!(fixture.state.lock().unwrap().sessions[&uid].transcript_path.is_none());
    });
}

#[test]
fn antigravity_old_restart_sidecar_defaults_to_no_unverified_launch_authority() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let uid = fixture.launch("legacy sidecar");
        let path = fixture.directory(&uid).join("daemon-sessions.json");
        fixture.state.lock().unwrap().daemon_sessions_path = Some(path.clone());
        crate::agent_state::save_checked(&fixture.state).unwrap();
        let sidecar = path.with_file_name("daemon-agent-state.json");
        let mut value: Value = serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
        let record = value["sessions"][&uid].as_object_mut().unwrap();
        record.remove("antigravity_order");
        record.remove("antigravity_executable");
        std::fs::write(&sidecar, serde_json::to_vec(&value).unwrap()).unwrap();
        let mut state = fixture.state.lock().unwrap();
        let session = state.sessions.get_mut(&uid).unwrap();
        session.agent_state = crate::agent_state::StateCell::for_process(session.pid);
        assert!(crate::agent_state::restore(&state).unwrap() >= 1);
        let cell = state.sessions[&uid].agent_state.lock().unwrap();
        assert!(cell.antigravity_order.is_none());
        assert!(cell.antigravity_executable.is_none());
    });
}
#[test]
fn antigravity_preflight_and_installer_preserve_owner_choices() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let state = fixture.state.clone();
        let config = state.lock().unwrap().config.clone();
        let global = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".gemini/config");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(
            global.join("mcp_config.json"),
            r#"{"otherSetting":7,"mcpServers":{"unrelated":{"command":"keep"}}}"#,
        )
        .unwrap();
        std::fs::write(global.join("hooks.json"), r#"{"unrelated":{"Stop":[]}}"#).unwrap();
        crate::antigravity::install(Some(&config.mcp_server_path)).unwrap();
        crate::antigravity::install(Some(&config.mcp_server_path)).unwrap();
        let mcp: Value =
            serde_json::from_slice(&std::fs::read(global.join("mcp_config.json")).unwrap())
                .unwrap();
        let hooks: Value =
            serde_json::from_slice(&std::fs::read(global.join("hooks.json")).unwrap()).unwrap();
        assert_eq!(mcp["otherSetting"], 7);
        assert_eq!(mcp["mcpServers"]["unrelated"]["command"], "keep");
        assert_eq!(
            mcp["mcpServers"]["claude-manager"]["env"]["CM_AGENT_ENGINE"],
            "antigravity"
        );
        assert!(hooks["unrelated"].is_object());
        assert_eq!(hooks["claude-manager"]["Stop"].as_array().unwrap().len(), 1);
        crate::antigravity::preflight(&config.antigravity, "gemini-4-neon", "xhigh").unwrap();
        assert!(
            crate::antigravity::preflight(&config.antigravity, "unlisted-model", "xhigh")
                .unwrap_err()
                .contains("not listed")
        );
        std::fs::remove_file(
            crate::antigravity::app_data()
                .unwrap()
                .join("cache/onboarding.json"),
        )
        .unwrap();
        assert!(
            crate::antigravity::preflight(&config.antigravity, "gemini-4-neon", "xhigh")
                .unwrap_err()
                .contains("onboarding")
        );
        kill_all_sessions(&state);
    });
}

#[test]
fn antigravity_later_slices_are_refused_explicitly() {
    with_temp_home(|| {
        let fixture = agy_fixture();
        let state = fixture.state.clone();
        let entry = me("ts-aa-2", "antigravity");
        assert!(compose_restore_params_launch(
            &state,
            "ws-agy",
            std::path::Path::new("/tmp"),
            &entry,
            None,
            false
        )
        .unwrap_err()
        .1
        .contains("antigravity resume requires a recorded conversation"));
        state
            .lock()
            .unwrap()
            .sessions
            .get_mut("ts-aa-1")
            .unwrap()
            .session_type = "antigravity".into();
        assert!(resolve_fork_source(&state.lock().unwrap(), "ts-aa-1")
            .unwrap_err()
            .1
            .contains("antigravity fork"));
        assert!(set_workflow_context(
            &state,
            &json!({"uid":"ts-aa-1","workflow_run_id":"test","workflow_role":"worker"})
        )
        .unwrap_err()
        .1
        .contains("antigravity workflow"));
        assert_eq!(
            crate::models::infer_engine("gemini-4-neon"),
            Some("antigravity")
        );
        assert!(crate::models::check_engine("codex", "gemini-4-neon").is_err());
        assert!(filed_task_defaults(Some("gemini-4-neon"), None, None)
            .unwrap_err()
            .1
            .contains("antigravity task"));
        kill_all_sessions(&state);
    });
}
