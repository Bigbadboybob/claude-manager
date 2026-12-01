//! Scratch CM attach stream and the smoke runner's own Node client. No Python,
//! live socket or Google runtime is needed to isolate a quiet-PTY timeout.
use cm_daemon::{
    control::{
        dispatch::{dispatch_request, DispatchOutcome},
        protocol::{Caller, Request},
        stream, wire,
    },
    session::{DaemonSession, SpawnParams},
    state::DaemonState,
};
use serde_json::json;
use std::{
    fs,
    os::unix::net::UnixListener,
    process::Command,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[test]
#[ignore = "explicit Node path; run via cm-test-isolated"]
fn antigravity_attach_capture_keeps_reading_after_a_quiet_pty() {
    let node = std::env::var("CM_AGY_NODE").expect("explicit Node path required");
    let dir = tempfile::tempdir().unwrap();
    let mut params = SpawnParams::new("ts-aa-1", "quiet agy fixture", "/bin/sh");
    params.session_type = "antigravity".into();
    params.working_dir = Some(dir.path().into());
    // Real PTY output after more than the harness's 10-second RPC timeout.
    params.args = vec!["-c".into(), "printf 'AGY startup banner\\r\\n'; sleep 11; printf 'CM offline smoke complete\\r\\n'; exec sleep 30".into()];
    let mut state = DaemonState::new();
    state
        .sessions
        .insert("ts-aa-1".into(), DaemonSession::spawn(params).unwrap());
    let state = Arc::new(Mutex::new(state));
    let caller = Caller::operator("offline-test");
    let ticket = dispatch_request(
        &state,
        &Request {
            id: "ticket".into(),
            caller: caller.clone(),
            method: "session.attach".into(),
            params: json!({"uid":"ts-aa-1"}),
        },
    )
    .into_response();
    assert!(ticket.ok, "{ticket:?}");
    let ticket = ticket.result.unwrap()["attach_ticket"]
        .as_str()
        .unwrap()
        .to_owned();
    let socket = dir.path().join("attach.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let shared = state.clone();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut connection = loop {
            if let Ok((socket, _)) = listener.accept() {
                break socket;
            }
            assert!(Instant::now() < deadline, "attach client did not connect");
            std::thread::sleep(Duration::from_millis(10));
        };
        let request = wire::read_request(&mut connection).unwrap().unwrap();
        let DispatchOutcome::AttachStream { response, handle } =
            dispatch_request(&shared, &request)
        else {
            panic!("attach.open refused");
        };
        wire::write_response(&mut connection, &response).unwrap();
        stream::handle_attach_stream(&mut connection, shared, handle);
    });
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let output = Command::new(node)
        .arg(repo.join("daemon/tests/fixtures/antigravity_attach_capture.cjs"))
        .env_clear()
        .env("CM_AGY_ATTACH_SOCKET", &socket)
        .env("CM_AGY_ATTACH_TICKET", ticket)
        .env("CM_AGY_ATTACH_EVIDENCE", dir.path())
        .output()
        .unwrap();
    // Always reap the fake PTY and join the real attach server before asserting.
    state.lock().unwrap().sessions.clear();
    server.join().unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "attach capture failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let evidence = fs::read_to_string(dir.path().join("observed.json")).unwrap();
    assert!(
        evidence.contains("\"rawLate\":true"),
        "CM stream did not deliver late bytes: {evidence}"
    );
}
