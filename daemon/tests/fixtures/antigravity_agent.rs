// Rust-only offline process fixture: owns real presence handles and a real
// loopback metadata API; its separate hook executable uses a Unix socket.
use std::{
    env,
    fs::{self, File},
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};
fn flag(args: &[String], key: &str) -> Option<String> {
    args.iter().enumerate().find_map(|(i, a)| {
        if a == key {
            args.get(i + 1).cloned()
        } else {
            a.strip_prefix(&format!("{key}=")).map(str::to_string)
        }
    })
}
fn uuid() -> String {
    fs::read_to_string("/proc/sys/kernel/random/uuid")
        .unwrap()
        .trim()
        .to_string()
}
fn claim(home: &Path, requested: Option<&str>) -> (String, File) {
    let data = home.join(".gemini/antigravity-cli");
    let id = requested.filter(|id| data.join("conversations").join(format!("{id}.db")).is_file())
        .map(str::to_owned).unwrap_or_else(uuid);
    fs::create_dir_all(data.join("conversations")).unwrap();
    fs::OpenOptions::new().create(true).append(true).open(data.join("conversations").join(format!("{id}.db"))).unwrap();
    let logs = data.join("brain").join(&id).join(".system_generated/logs");
    fs::create_dir_all(&logs).unwrap();
    fs::OpenOptions::new().create(true).append(true).open(logs.join("transcript_full.jsonl")).unwrap();
    fs::create_dir_all(data.join("presence")).unwrap();
    let handle = File::create(data.join("presence").join(format!("{id}.lock"))).unwrap();
    (id, handle)
}
fn metadata(mut stream: TcpStream, roots: &[(String, String)], dir: &Path) {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut input = Vec::new();
    let mut buf = [0; 4096];
    loop {
        let n = stream.read(&mut buf).unwrap_or(0);
        if n == 0 {
            return;
        }
        input.extend_from_slice(&buf[..n]);
        if let Some(end) = input.windows(4).position(|p| p == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&input[..end]);
            let len = head
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if (len > 0 && input.len() >= end + 4 + len) || input[end + 4..].contains(&b'}') {
                break;
            }
        }
    }
    let text: String = String::from_utf8_lossy(&input)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let id = text
        .split("\"conversationId\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .unwrap_or("");
    let root = roots
        .iter()
        .find(|(i, _)| i == id)
        .map(|(_, root)| root.as_str())
        .unwrap_or("missing");
    let body = if text.contains("/GetMcpServerStates") {
        fs::write(dir.join("mcp-queried"), "yes").unwrap();
        let status = if dir.join("mcp-ready").exists() {
            "MCP_SERVER_STATUS_READY"
        } else {
            "MCP_SERVER_STATUS_PENDING"
        };
        fs::read_to_string(dir.join("mcp-state.json")).unwrap_or_else(|_|
            format!("{{\"states\":[{{\"spec\":{{\"serverName\":\"claude-manager\"}},\"status\":\"{status}\",\"tools\":[{{\"name\":\"ping\"}},{{\"name\":\"list_sessions\"}}]}}]}}"))
    } else {
        format!("{{\"id\":\"{id}\",\"metadata\":{{\"rootConversationId\":\"{root}\"}}}}")
    };
    write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
}
fn hook(exe: &Path, request: &str, reply: &str, barrier: &str) {
    Command::new(exe)
        .args(["--hook", request, reply, barrier])
        .spawn()
        .unwrap();
}
fn main() {
    unsafe extern "C" {
        fn prctl(option: i32, arg: i32, a: usize, b: usize, c: usize) -> i32;
    }
    unsafe {
        prctl(1, 9, 0, 0, 0);
    }
    let args: Vec<_> = env::args().collect();
    if args.get(1).map(String::as_str) == Some("--version") {
        println!("1.5.21");
        return;
    }
    if args.get(1).map(String::as_str) == Some("usage") {
        assert_eq!(args[2..], ["--json"]);
        println!("{}", r#"{"status":"SUCCESS","command":{"data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"weekly","remaining_fraction":0.75},{"window":"5h","remaining_fraction":0.125}]}]}}}"#);
        return;
    }
    if args.get(1).map(String::as_str) == Some("models") {
        // Real 1.5.21 creates this empty placeholder during the first models
        // probe. It must not erase an existing user's MCP configuration.
        let config = PathBuf::from(env::var_os("HOME").unwrap()).join(".gemini/config");
        fs::create_dir_all(&config).unwrap();
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(config.join("mcp_config.json"))
        {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!("models config placeholder: {error}"),
        }
        println!("gemini-4-neon-xhigh");
        return;
    }
    if args.get(1).map(String::as_str) == Some("--hook") {
        let (request, reply, barrier) = (&args[2], &args[3], &args[4]);
        fs::write(format!("{reply}.peer"), std::process::id().to_string()).unwrap();
        if barrier != "-" {
            while !Path::new(barrier).exists() {
                thread::sleep(Duration::from_millis(5))
            }
        }
        let mut socket = UnixStream::connect(env::var_os("CM_DAEMON_SOCKET").unwrap()).unwrap();
        let bytes = fs::read(request).unwrap();
        socket
            .write_all(&(bytes.len() as u32).to_be_bytes())
            .unwrap();
        socket.write_all(&bytes).unwrap();
        let mut len = [0; 4];
        socket.read_exact(&mut len).unwrap();
        let mut bytes = vec![0; u32::from_be_bytes(len) as usize];
        socket.read_exact(&mut bytes).unwrap();
        fs::write(reply, bytes).unwrap();
        return;
    }
    let home = PathBuf::from(env::var_os("HOME").unwrap());
    let uid = env::var("CM_TUI_SESSION_ID").unwrap();
    let nested = args.iter().any(|a| a == "--nested");
    let dir = home.join(".cm/antigravity").join(if nested {
        format!("{uid}-nested")
    } else {
        uid.clone()
    });
    fs::create_dir_all(&dir).unwrap();
    let exe = env::current_exe().unwrap();
    let peer_exe = exe.with_extension("peer");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = flag(&args, "--log-file").unwrap();
    fs::write(
        log,
        format!("Language server listening on random port at {port} for HTTP\n"),
    )
    .unwrap();
    let requested = flag(&args, "--conversation");
    let (mut current, mut held) = claim(&home, requested.as_deref());
    let mut children: Vec<(String, File)> = Vec::new();
    fs::write(dir.join("current-id"), &current).unwrap();
    let _ = Command::new("stty").args(["-icanon", "-echo", "min", "1", "time", "0"]).status();
    println!("\x1b[?2004h\x1b[>5uAGY owned fixture");
    let input_log = dir.join("input-bytes");
    thread::spawn(move || {
        let mut input = std::io::stdin().lock();
        let mut bytes = [0u8; 4096];
        while let Ok(n) = input.read(&mut bytes) {
            if n == 0 { break; }
            if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&input_log) {
                let _ = file.write_all(&bytes[..n]);
            }
        }
    });
    if let Some(request) = flag(&args, "--emit-request") {
        hook(
            &peer_exe,
            &request,
            &flag(&args, "--emit-reply").unwrap(),
            "-",
        )
    }
    loop {
        if let Ok(command) = fs::read_to_string(dir.join("command")) {
            fs::remove_file(dir.join("command")).unwrap();
            let fields: Vec<_> = command.trim().split('|').collect();
            match fields[0] {
                "paint" => println!("\x1b[?2004h\x1b[>5u{}", "AGY composer paint\r\n".repeat(40)),
                "rotate" => {
                    let next = claim(&home, None);
                    current = next.0;
                    held = next.1;
                    children.clear();
                    fs::write(dir.join("current-id"), &current).unwrap();
                }
                "child" => {
                    let next = claim(&home, None);
                    fs::write(dir.join("child-id"), &next.0).unwrap();
                    children.push(next);
                }
                "hook" => hook(&peer_exe, fields[1], fields[2], fields[3]),
                "nested" => {
                    Command::new(&exe)
                        .args(["--nested", "--log-file"])
                        .arg(dir.join("nested.log"))
                        .arg("--csrf_token=nested-csrf")
                        .args(["--emit-request", fields[1], "--emit-reply", fields[2]])
                        .spawn()
                        .unwrap();
                }
                _ => panic!("unexpected fixture command"),
            }
        }
        if let Ok((stream, _)) = listener.accept() {
            let mut roots = vec![(current.clone(), current.clone())];
            roots.extend(children.iter().map(|(id, _)| (id.clone(), current.clone())));
            metadata(stream, &roots, &dir);
        }
        std::hint::black_box(&held);
        thread::sleep(Duration::from_millis(5));
    }
}
