// Included inside methods::tests: a deterministic PTY executable exercises CM
// without Python or Google. The real fake-model/MCP smoke lives in scripts/antigravity.

fn agy_fixture() -> (TempDir, Arc<Mutex<DaemonState>>) {
    use std::os::unix::fs::PermissionsExt;
    let worktree = tempfile::tempdir().unwrap();
    run_git(worktree.path(), &["init", "-q"]);
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let binary = home.join("agy-test");
    std::fs::write(&binary, "#!/bin/sh\ncase \"$1\" in\n--version) echo 1.5.21;;\nmodels) echo gemini-4-neon;;\n*) printf '\033[?2004h\033[>5uAGY test pane\\r\\n'; exec sleep 30;;\nesac\n").unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
    let data = crate::antigravity::app_data().unwrap();
    std::fs::create_dir_all(data.join("cache")).unwrap();
    std::fs::create_dir_all(data.join("brain")).unwrap();
    // Test-only onboarding fixture; CM production code must never create this.
    std::fs::write(
        data.join("cache/onboarding.json"),
        r#"{"onboardingComplete":true}"#,
    )
    .unwrap();
    let state = state_with_workspace("ws-agy", &worktree);
    {
        let mut st = state.lock().unwrap();
        st.config.antigravity = crate::antigravity::Config {
            enabled: true,
            binary,
        };
        st.config.mcp_server_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../mcp_server/server.py")
            .to_string_lossy()
            .into_owned();
        st.workspaces.get_mut("ws-agy").unwrap().main_repo_path =
            Some(worktree.path().to_path_buf());
    }
    insert_session(&state, "ts-aa-1", "ws-agy");
    (worktree, state)
}

fn agy_report(uid: &str, cwd: &std::path::Path, id: &str) -> Value {
    json!({"session_uid":uid, "kind":"antigravity_hook", "event":"SessionStart", "payload":{
        "conversationId":id, "transcriptPath":crate::antigravity::transcript_path(id).unwrap(),
        "workspacePaths":[cwd],
    }})
}

#[test]
fn antigravity_off_by_default_refuses_before_spawning() {
    let state = make_state_arc();
    let error =
        mcp_start_session(&state, &json!({"type":"antigravity","label":"off"}), None).unwrap_err();
    assert!(
        error.1.contains("[antigravity] enabled = true"),
        "{error:?}"
    );
    assert!(state.lock().unwrap().sessions.is_empty());
    let config: crate::config::DaemonConfig = toml::from_str("").unwrap();
    assert!(!config.antigravity.enabled);
}

#[test]
fn antigravity_spawn_attaches_and_two_same_worktree_sessions_bind_distinct_ids() {
    with_temp_home(|| {
        let (worktree, state) = agy_fixture();
        let first = mcp_start_session(
            &state,
            &json!({"type":"antigravity","label":"one"}),
            Some("ts-aa-1"),
        )
        .unwrap();
        let second = mcp_start_session(
            &state,
            &json!({"type":"antigravity","label":"two"}),
            Some("ts-aa-1"),
        )
        .unwrap();
        let a = first["session_uid"].as_str().unwrap();
        let b = second["session_uid"].as_str().unwrap();
        let first_id = uuid::Uuid::new_v4().to_string();
        let second_id = uuid::Uuid::new_v4().to_string();
        assert_ne!(a, b);
        for (uid, id) in [(a, &first_id), (b, &second_id)] {
            let report = agy_report(uid, worktree.path(), id);
            assert_eq!(
                session_agent_report(&state, &report, Some(uid)).unwrap()["bound"],
                true
            );
            let generation = state.lock().unwrap().sessions[uid].generation;
            session_agent_report(&state, &report, Some(uid)).unwrap();
            assert_eq!(
                state.lock().unwrap().sessions[uid].generation,
                generation,
                "idempotent reports"
            );
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                let bytes = state.lock().unwrap().sessions[uid]
                    .fanout
                    .snapshot_since(None)
                    .bytes;
                if String::from_utf8_lossy(&bytes).contains("AGY test pane") {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "no PTY output");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let request = crate::control::protocol::Request {
                id: "attach-agy".into(),
                caller: Caller::operator("test"),
                method: "session.attach".into(),
                params: json!({"uid":uid}),
            };
            let attached =
                crate::control::dispatch::dispatch_request(&state, &request).into_response();
            assert!(attached.ok, "{attached:?}");
            assert!(attached.result.unwrap()["attach_ticket"].is_string());
        }
        let rows = list_sessions(&state, &json!({}), Some("ts-aa-1")).unwrap();
        let rows = rows.as_array().unwrap();
        for (uid, id) in [(a, &first_id), (b, &second_id)] {
            let row = rows.iter().find(|row| row["session_uid"] == uid).unwrap();
            assert_eq!(row["type"], "antigravity");
            assert_eq!(
                row["transcript_path"],
                json!(crate::antigravity::transcript_path(id).unwrap())
            );
            assert_eq!(
                crate::session::transcript_id_from_path(row["transcript_path"].as_str().unwrap())
                    .as_deref(),
                Some(id.as_str())
            );
        }
        let mut substitution = agy_report(a, worktree.path(), &first_id);
        substitution["payload"]["modelName"] = json!("unexpected-model");
        assert_eq!(
            session_agent_report(&state, &substitution, Some(a))
                .unwrap_err()
                .0,
            ErrorCode::Conflict
        );
        substitution["payload"]["modelName"] = json!("gemini-4-neon-xhigh");
        session_agent_report(&state, &substitution, Some(a)).unwrap();
        let mut duplicate = agy_report(b, worktree.path(), &first_id);
        assert_eq!(
            session_agent_report(&state, &duplicate, Some(b))
                .unwrap_err()
                .0,
            ErrorCode::Conflict
        );
        duplicate["payload"]["transcriptPath"] = json!("/tmp/forged/transcript_full.jsonl");
        assert_eq!(
            session_agent_report(&state, &duplicate, Some(b))
                .unwrap_err()
                .0,
            ErrorCode::InvalidParams
        );
        assert_eq!(
            state.lock().unwrap().sessions[b].transcript_path,
            Some(
                crate::antigravity::transcript_path(&second_id)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            )
        );
        // Rebinding a later root conversation invalidates cursors once.
        let newer_id = uuid::Uuid::new_v4().to_string();
        let before = state.lock().unwrap().sessions[a].generation;
        session_agent_report(&state, &agy_report(a, worktree.path(), &newer_id), Some(a)).unwrap();
        assert_eq!(state.lock().unwrap().sessions[a].generation, before + 1);
        kill_all_sessions(&state);
    });
}

#[test]
fn antigravity_reports_refuse_forgery_symlinks_children_and_foreign_callers() {
    with_temp_home(|| {
        let (worktree, state) = agy_fixture();
        state
            .lock()
            .unwrap()
            .sessions
            .get_mut("ts-aa-1")
            .unwrap()
            .session_type = "antigravity".into();
        let id = uuid::Uuid::new_v4().to_string();
        let valid = agy_report("ts-aa-1", worktree.path(), &id);
        assert_eq!(
            session_agent_report(&state, &valid, Some("ts-bb-2"))
                .unwrap_err()
                .0,
            ErrorCode::Unauthorized
        );
        for (field, bad) in [
            ("transcriptPath", json!("/tmp/forged.jsonl")),
            ("workspacePaths", json!(["/unrelated"])),
            (
                "rootConversationId",
                json!(uuid::Uuid::new_v4().to_string()),
            ),
            ("agentId", json!("child")),
            ("isSubagent", json!(true)),
            ("conversationId", json!("../forged")),
        ] {
            let mut report = valid.clone();
            report["payload"][field] = bad;
            assert_eq!(
                session_agent_report(&state, &report, Some("ts-aa-1"))
                    .unwrap_err()
                    .0,
                ErrorCode::InvalidParams,
                "{field}"
            );
        }
        let foreign = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            foreign.path(),
            crate::antigravity::app_data()
                .unwrap()
                .join("brain")
                .join(&id),
        )
        .unwrap();
        assert_eq!(
            session_agent_report(&state, &valid, Some("ts-aa-1"))
                .unwrap_err()
                .0,
            ErrorCode::InvalidParams
        );
        assert!(state.lock().unwrap().sessions["ts-aa-1"]
            .transcript_path
            .is_none());
        kill_all_sessions(&state);
    });
}

#[test]
fn antigravity_preflight_and_installer_preserve_owner_choices() {
    with_temp_home(|| {
        let (_worktree, state) = agy_fixture();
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
        let (_worktree, state) = agy_fixture();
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
        .contains("antigravity resume/revive/restore"));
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
        assert!(send_input(
            &state,
            &json!({"session_uid":"ts-aa-1","text":"hello"}),
            Some("ts-aa-1")
        )
        .unwrap_err()
        .1
        .contains("antigravity send_input"));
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
