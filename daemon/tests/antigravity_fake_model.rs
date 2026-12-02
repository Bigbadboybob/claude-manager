//! Opt-in, offline harness regressions. Run only via cm-test-isolated with
//! CM_AGY_NODE and (for the PTY test) CM_AGY_REAL_BINARY set explicitly.
#![cfg(target_os = "linux")]
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}
fn wait_file(path: &std::path::Path) -> String {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(text) = fs::read_to_string(path) {
            if !text.is_empty() {
                return text;
            }
        }
        assert!(
            Instant::now() < deadline,
            "no evidence at {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(30));
    }
}
fn fake_model(dir: &std::path::Path) -> (ChildGuard, String) {
    let node = std::env::var("CM_AGY_NODE").expect("explicit Node path required");
    let child = Command::new(node)
        .arg(repo().join("scripts/antigravity/fake-model.cjs"))
        .env_clear()
        .env("AGY_SMOKE_EVIDENCE", dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let guard = ChildGuard(child);
    let port = wait_file(&dir.join("model-port"));
    (guard, format!("http://127.0.0.1:{port}"))
}

#[test]
#[ignore = "explicit Node binary; run via cm-test-isolated"]
fn eager_ping_arguments_satisfy_the_agy_schema() {
    let dir = tempfile::tempdir().unwrap();
    let (_model, url) = fake_model(dir.path());
    // agy 1.5.21 adds this required UI summary to an eager MCP tool,
    // even though the underlying MCP ping takes no arguments.
    let request = json!({"contents":[{"role":"user","parts":[{"text":"CALLMCP"}]}],
        "tools":[{"functionDeclarations":[{"name":"mcp_claude-manager_ping",
            "parameters":{"type":"object","properties":{"toolSummary":{"type":"string"}},"required":["toolSummary"]}}]}]});
    let mut response = ureq::post(format!(
        "{url}/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse"
    ))
    .send_json(request.clone())
    .unwrap();
    let text = response.body_mut().read_to_string().unwrap();
    let answer: Value = serde_json::from_str(text.trim().strip_prefix("data: ").unwrap()).unwrap();
    let call = &answer["candidates"][0]["content"]["parts"][0]["functionCall"];
    assert_eq!(call["name"], "mcp_claude-manager_ping");
    for required in request["tools"][0]["functionDeclarations"][0]["parameters"]["required"]
        .as_array()
        .unwrap()
    {
        let key = required.as_str().unwrap();
        assert!(
            call["args"][key].as_str().is_some_and(|s| !s.is_empty()),
            "invalid eager call: missing {key}: {call}"
        );
    }
}

#[test]
#[ignore = "explicit official agy + Node; run via cm-test-isolated"]
fn official_agy_calls_eager_node_mcp_ping() {
    run_official_agy(false);
}

#[test]
#[ignore = "explicit official agy + Node; run via cm-test-isolated"]
fn official_agy_delayed_mcp_registry_is_ready_before_first_prompt() {
    run_official_agy(true);
}

#[test]
#[ignore = "explicit official agy; run via cm-test-isolated with one test thread"]
fn official_agy_descriptor_preflight_preserves_exec_identity() {
    let binary = PathBuf::from(std::env::var("CM_AGY_REAL_BINARY").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir_all(home.join(".gemini/antigravity-cli/cache")).unwrap();
    fs::write(home.join(".gemini/antigravity-cli/settings.json"), r#"{"modelProvider":"gemini"}"#).unwrap();
    fs::write(home.join(".gemini/antigravity-cli/cache/onboarding.json"), r#"{"onboardingComplete":true,"consumerOnboardingComplete":true,"enterpriseOnboardingComplete":true}"#).unwrap();
    struct Environment(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for Environment {
        fn drop(&mut self) {
            for (key, value) in self.0.drain(..) {
                match value { Some(value) => std::env::set_var(key, value), None => std::env::remove_var(key) }
            }
        }
    }
    let values = [
        ("HOME", home.as_os_str().to_owned()),
        ("TMPDIR", dir.path().as_os_str().to_owned()),
        ("GEMINI_API_KEY", "fake-offline-key".into()),
        ("GOOGLE_GEMINI_BASE_URL", "http://127.0.0.1:9".into()),
    ];
    let _environment = Environment(values.iter().map(|(key, _)| (*key, std::env::var_os(key))).collect());
    for (key, value) in values { std::env::set_var(key, value); }
    let started = Instant::now();
    let executable = cm_daemon::antigravity::preflight(
        &cm_daemon::antigravity::Config { enabled:true, binary:binary.clone() },
        cm_daemon::antigravity::MODEL, cm_daemon::antigravity::EFFORT,
    ).unwrap();
    executable.verify_file(&mut fs::File::open(binary).unwrap()).unwrap();
    println!("OFFICIAL_PREFLIGHT_AND_EXEC_HASH_MS={}", started.elapsed().as_millis());
}

fn run_official_agy(delayed_mcp: bool) {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::io::Write;
    let node = std::env::var("CM_AGY_NODE").expect("explicit Node path required");
    let agy = std::env::var("CM_AGY_REAL_BINARY").expect("explicit pinned agy required");
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let log = home.join(".cm/antigravity/ts-node-stub-1/cli.log");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::create_dir_all(home.join(".gemini/config")).unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity-cli/cache")).unwrap();
    fs::write(
        home.join(".gemini/antigravity-cli/settings.json"),
        r#"{"modelProvider":"gemini"}"#,
    )
    .unwrap();
    fs::write(home.join(".gemini/antigravity-cli/cache/onboarding.json"), r#"{"onboardingComplete":true,"consumerOnboardingComplete":true,"enterpriseOnboardingComplete":true}"#).unwrap();
    let stub = dir.path().join("mcp.cjs");
    fs::write(&stub, include_str!("fixtures/antigravity_mcp_stub.cjs")).unwrap();
    fs::write(home.join(".gemini/config/mcp_config.json"), serde_json::to_vec(&json!({"mcpServers":{"claude-manager":{
        "command":node,"args":[stub],"env":{"CM_AGENT_ENGINE":"antigravity"},"tools":{"ping":{"eager":true}}}}})).unwrap()).unwrap();
    let (_model, url) = fake_model(dir.path());
    // Match production: pin/hash BEFORE launch. Hashing the official image
    // after spawn would consume the stub's deliberate pending interval.
    let binary = delayed_mcp.then(|| cm_daemon::antigravity_provenance::Executable::capture(
        std::path::Path::new(&agy)).unwrap());
    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 40,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(agy);
    cmd.env_clear();
    cmd.env("HOME", &home);
    cmd.env("TMPDIR", dir.path());
    cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    cmd.env("TERM", "xterm-256color");
    cmd.env("LANG", "C.UTF-8");
    cmd.env("GEMINI_API_KEY", "fake-offline-key");
    cmd.env("GOOGLE_GEMINI_BASE_URL", &url);
    cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
    cmd.env("CM_TUI_SESSION_ID", "ts-node-stub-1");
    cmd.env("AGY_SMOKE_EVIDENCE", dir.path());
    cmd.env(
        "CM_AGY_STUB_DELAY_MS",
        if delayed_mcp { "1500" } else { "0" },
    );
    cmd.cwd(dir.path());
    cmd.args([
        "--model",
        "gemini-4-neon",
        "--effort",
        "xhigh",
        "--dangerously-skip-permissions",
        "--settings",
    ]);
    cmd.arg(json!({"trustedWorkspaces":[dir.path()],"useG1Credits":false,"artifactReviewPolicy":"always-proceed","enableTerminalSandbox":false}).to_string());
    cmd.arg("--log-file");
    cmd.arg(&log);
    cmd.arg("--csrf_token=offline-readiness-test");
    if !delayed_mcp {
        cmd.args(["-i", "CALLMCP: ping and return own uid"]);
    }
    let mut child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().unwrap();
    let drain = std::thread::spawn(move || {
        let _ = std::io::copy(&mut reader, &mut std::io::sink());
    });
    if delayed_mcp {
        // Use the exact per-process readiness query that CM gates delivery on.
        struct HomeGuard(Option<std::ffi::OsString>);
        impl Drop for HomeGuard {
            fn drop(&mut self) {
                if let Some(home) = self.0.take() {
                    std::env::set_var("HOME", home)
                } else {
                    std::env::remove_var("HOME")
                }
            }
        }
        let _home = HomeGuard(std::env::var_os("HOME"));
        std::env::set_var("HOME", &home);
        let pid = child.process_id().unwrap();
        let start = cm_daemon::agent_state::StateCell::for_process(pid as i32)
            .lock()
            .unwrap()
            .child_start_time
            .unwrap();
        let binary = binary.as_ref().unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        let mut saw_pending = false;
        loop {
            let ready = cm_daemon::antigravity_provenance::launched_peer(
                pid,
                start,
                None,
                binary,
                "ts-node-stub-1",
            )
            .and_then(|peer| peer.cm_mcp_ready())
            .unwrap_or(false);
            if ready {
                break;
            }
            saw_pending = true;
            assert!(
                Instant::now() < until,
                "delayed MCP registry never became ready"
            );
            assert!(
                !dir.path().join("model-requests.jsonl").exists(),
                "first prompt escaped readiness gate"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            saw_pending,
            "regression must exercise pending MCP initialization"
        );
        let mut writer = pair.master.take_writer().unwrap();
        writer
            .write_all(b"\x1b[200~CALLMCP: ping and return own uid\x1b[201~")
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        writer.write_all(b"\r").unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    let passed = loop {
        let result = fs::read_to_string(dir.path().join("tool-results.jsonl")).unwrap_or_default();
        if result.contains("ts-node-stub-1") && result.contains("pong") {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let _ = child.kill();
    let _ = child.wait();
    drop(pair.master);
    let _ = drain.join();
    let result = fs::read_to_string(dir.path().join("tool-results.jsonl")).unwrap_or_default();
    assert!(passed, "official eager MCP ping failed: {result}");
    if delayed_mcp {
        let requests = fs::read_to_string(dir.path().join("model-requests.jsonl")).unwrap();
        let first = requests
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|request| {
                request["tools"]
                    .as_array()
                    .is_some_and(|tools| !tools.is_empty())
            })
            .unwrap();
        assert!(
            first["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|name| name == "mcp_claude-manager_ping"),
            "first turn started without CM's tools: {first}"
        );
    }
    assert!(
        result.contains("Created At: ") && result.contains("Completed At: "),
        "agy MCP wrapper missing: {result}"
    );
    // Exercise the runner's actual parser with the real wrapped tool result,
    // rather than accepting a substring match that can hide parser failures.
    let parsed = Command::new(&node)
        .arg("--test")
        .arg(repo().join("scripts/antigravity/offline-smoke-has-pong.test.cjs"))
        .env_clear()
        .env("CM_AGY_PONG_RESULTS", dir.path().join("tool-results.jsonl"))
        .output()
        .unwrap();
    assert!(
        parsed.status.success(),
        "smoke parser refused real agy output:\n{}\n{}",
        String::from_utf8_lossy(&parsed.stdout),
        String::from_utf8_lossy(&parsed.stderr)
    );
    assert!(fs::read_to_string(dir.path().join("mcp-launcher.log"))
        .unwrap()
        .contains("tools/call"));
}
