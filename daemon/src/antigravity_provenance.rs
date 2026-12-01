//! Kernel-authenticated agy hooks. No hook-provided pid, root marker or clock
//! establishes identity. Only the launched process, its open presence handle
//! and its own loopback ConversationService may claim a root conversation.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};

/// Trusted at launch, before any cap wrapper is added. Config reloads only
/// select future launches. Device/inode also authenticate an unlinked ELF.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Executable {
    path: PathBuf,
    device: u64,
    inode: u64,
    script: bool,
}
impl Executable {
    pub fn capture(binary: &Path) -> Result<Self, String> {
        use std::io::Read;
        let path =
            fs::canonicalize(binary).map_err(|_| "antigravity launch executable is unavailable")?;
        let mut file =
            fs::File::open(&path).map_err(|_| "antigravity launch executable cannot be opened")?;
        let meta = file
            .metadata()
            .map_err(|_| "antigravity executable identity is unavailable")?;
        let mut head = [0; 2];
        let script = file.read_exact(&mut head).is_ok() && head == *b"#!";
        Ok(Self {
            path,
            device: meta.dev(),
            inode: meta.ino(),
            script,
        })
    }
    fn matches(&self, path: &Path) -> bool {
        fs::metadata(path).is_ok_and(|m| m.dev() == self.device && m.ino() == self.inode)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Root {
    pub session_pid: u32,
    pub session_start: u64,
    pub holder_incarnation: Option<u64>,
    pub pid: u32,
    pub start: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Order {
    pub root: Root,
    /// Kernel process birth tick of the synchronous hook's socket peer.
    pub sequence: u64,
    pub conversation: String,
}
impl Order {
    pub fn permits(&self, root: &Root, sequence: u64, conversation: &str) -> bool {
        self.root == *root
            && (sequence > self.sequence
                || (sequence == self.sequence && conversation == self.conversation))
    }
}

pub struct Peer {
    pub root: Root,
    pub pid: u32,
    pub sequence: u64,
    log: PathBuf,
    csrf: String, // CLI-local per-launch CSRF, never a Google OAuth credential.
}

fn process(pid: u32) -> Result<(u32, u64), String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))
        .map_err(|_| "antigravity process is unavailable")?;
    let fields: Vec<_> = stat
        .rsplit_once(')')
        .ok_or("invalid process stat")?
        .1
        .split_whitespace()
        .collect();
    Ok((
        fields
            .get(1)
            .and_then(|p| p.parse().ok())
            .ok_or("invalid parent pid")?,
        fields
            .get(19)
            .and_then(|p| p.parse().ok())
            .ok_or("invalid process birth time")?,
    ))
}
fn argv(pid: u32) -> Result<Vec<String>, String> {
    let bytes = fs::read(format!("/proc/{pid}/cmdline"))
        .map_err(|_| "antigravity process argv is unavailable")?;
    Ok(bytes
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect())
}
fn arg<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter().enumerate().find_map(|(i, a)| {
        if a == flag {
            args.get(i + 1).map(String::as_str)
        } else {
            a.strip_prefix(&format!("{flag}="))
        }
    })
}
fn program_matches(pid: u32, binary: &Executable) -> bool {
    if binary.matches(Path::new(&format!("/proc/{pid}/exe"))) {
        return true;
    }
    // Test/development scripts are allowed binaries too. Authenticate the
    // configured script's exact path in its interpreter's argv.
    binary.script
        && argv(pid).is_ok_and(|args| {
            args.get(1).is_some_and(|p| {
                fs::canonicalize(p).ok().as_ref() == Some(&binary.path)
                    && binary.matches(Path::new(p))
            })
        })
}

pub fn authenticate(
    session_pid: u32,
    session_start: u64,
    holder_incarnation: Option<u64>,
    binary: &Executable,
    uid: &str,
    peer_pid: Option<u32>,
) -> Result<Peer, String> {
    let peer_pid = peer_pid.ok_or("antigravity hook requires Unix peer credentials")?;
    if process(session_pid)?.1 != session_start {
        return Err("antigravity launch incarnation changed".into());
    }
    let sequence = process(peer_pid)?.1;
    let log = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is unset")?)
        .join(".cm/antigravity")
        .join(uid)
        .join("cli.log");
    let mut chain = Vec::new();
    let mut at = peer_pid;
    for _ in 0..64 {
        chain.push(at);
        if at == session_pid {
            break;
        }
        let parent = process(at)?.0;
        if parent == 0 || parent == at {
            break;
        }
        at = parent;
    }
    if chain.last() != Some(&session_pid) {
        return Err("antigravity hook is outside the launched process tree".into());
    }
    // Outermost matching agy is the CM launch; the nearest one must be that
    // same process. A nested independent agy never inherits root authority.
    let matching: Vec<_> = chain
        .iter()
        .copied()
        .filter(|pid| program_matches(*pid, binary))
        .collect();
    let root_pid = *matching
        .last()
        .ok_or("launched root antigravity process not found")?;
    if matching.first() != Some(&root_pid) {
        return Err("nested antigravity process cannot report for the launched root".into());
    }
    let args = argv(root_pid)?;
    if arg(&args, "--log-file") != log.to_str() {
        return Err("antigravity root does not match the launch log".into());
    }
    let csrf = arg(&args, "--csrf_token")
        .filter(|v| !v.is_empty())
        .ok_or("antigravity root lacks its launch CSRF flag")?
        .to_string();
    let root = Root {
        session_pid,
        session_start,
        holder_incarnation,
        pid: root_pid,
        start: process(root_pid)?.1,
    };
    Ok(Peer {
        root,
        pid: peer_pid,
        sequence,
        log,
        csrf,
    })
}

/// Find this launch's agy process before it has a conversation/hook. The
/// existing executable, ancestry, birth-time, log and CSRF checks still apply;
/// no client-reported pid or shared schema file can establish readiness.
pub fn launched_peer(
    session_pid: u32,
    session_start: u64,
    holder_incarnation: Option<u64>,
    binary: &Executable,
    uid: &str,
) -> Result<Peer, String> {
    let mut pending = vec![session_pid];
    let mut seen = BTreeSet::new();
    while let Some(pid) = pending.pop() {
        if !seen.insert(pid) || seen.len() > 256 {
            continue;
        }
        if program_matches(pid, binary) {
            if let Ok(peer) = authenticate(
                session_pid,
                session_start,
                holder_incarnation,
                binary,
                uid,
                Some(pid),
            ) {
                return Ok(peer);
            }
        }
        // systemd-run/cap wrappers can fork from any of their threads.
        if let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) {
            for task in tasks.flatten() {
                if let Ok(children) = fs::read_to_string(task.path().join("children")) {
                    pending.extend(
                        children
                            .split_whitespace()
                            .filter_map(|pid| pid.parse::<u32>().ok()),
                    );
                }
            }
        }
    }
    Err("launched antigravity root is not ready".into())
}

fn fds(pid: u32) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(format!("/proc/{pid}/fd"))
        .map_err(|_| "antigravity root descriptors are unavailable".to_string())?
    {
        let entry = entry.map_err(|_| "antigravity descriptor scan failed")?;
        match fs::read_link(entry.path()) {
            Ok(path) => paths.push(path),
            // Unrelated sockets can close during a proc scan. Conversation
            // presence claims themselves are compared before and after I/O.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err("antigravity descriptor scan was denied".into()),
        }
    }
    Ok(paths)
}
fn claims(peer: &Peer) -> Result<BTreeSet<String>, String> {
    let presence = super::antigravity::app_data()
        .ok_or("HOME is unset")?
        .join("presence");
    Ok(fds(peer.root.pid)?
        .into_iter()
        .filter_map(|path| {
            if path.parent()? != presence {
                return None;
            }
            let id = path.file_stem()?.to_str()?;
            (path.extension()?.to_str()? == "lock"
                && super::antigravity::transcript_path(id).is_some())
            .then(|| id.to_string())
        })
        .collect())
}
fn port(peer: &Peer) -> Result<u16, String> {
    let log = fs::read_to_string(&peer.log).map_err(|_| "antigravity launch log is unavailable")?;
    let port: u16 = log
        .lines()
        .rev()
        .find_map(|line| {
            line.split_once("Language server listening on random port at ")
                .and_then(|(_, tail)| tail.split_whitespace().next())
                .and_then(|n| n.parse().ok())
        })
        .ok_or("antigravity root loopback API port is not ready")?;
    let sockets: BTreeSet<_> = fds(peer.root.pid)?
        .into_iter()
        .filter_map(|p| {
            p.to_str()?
                .strip_prefix("socket:[")?
                .strip_suffix(']')
                .map(str::to_string)
        })
        .collect();
    let owned = ["tcp", "tcp6"]
        .iter()
        .filter_map(|table| fs::read_to_string(format!("/proc/{}/net/{table}", peer.root.pid)).ok())
        .any(|table| {
            table.lines().skip(1).any(|line| {
                let fields: Vec<_> = line.split_whitespace().collect();
                fields.get(3) == Some(&"0A")
                    && fields.get(9).is_some_and(|inode| sockets.contains(*inode))
                    && fields
                        .get(1)
                        .and_then(|s| s.split_once(':'))
                        .is_some_and(|(addr, p)| {
                            [
                                "0100007F",
                                "00000000000000000000000001000000",
                                "00000000",
                                "00000000000000000000000000000000",
                            ]
                            .contains(&addr)
                                && u16::from_str_radix(p, 16).ok() == Some(port)
                        })
            })
        });
    if !owned {
        return Err("antigravity loopback API listener is not owned by the launched root".into());
    }
    Ok(port)
}
impl Peer {
    /// Query the actual launched process, never the host's shared schema
    /// cache. READY must include CM's core tools in this process's registry.
    pub fn cm_mcp_ready(&self) -> Result<bool, String> {
        let port = port(self)?;
        let agent = ureq::Agent::new_with_config(
            ureq::config::Config::builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_millis(500)))
                .build(),
        );
        let mut response = agent.post(&format!(
            "http://127.0.0.1:{port}/exa.language_server_pb.LanguageServerService/GetMcpServerStates"
        )).header("x-antigravity-csrf-token", &self.csrf).send_json(json!({}))
            .map_err(|_| "antigravity MCP readiness query failed")?;
        let value: Value = response
            .body_mut()
            .read_json()
            .map_err(|_| "invalid antigravity MCP readiness response")?;
        if !self.still_current() {
            return Err("antigravity launch changed during readiness query".into());
        }
        let Some(states) = value["states"].as_array() else {
            return Ok(false);
        };
        let cm: Vec<_> = states
            .iter()
            .filter(|state| state["spec"]["serverName"] == "claude-manager")
            .collect();
        if cm.len() != 1 || cm[0]["status"] != "MCP_SERVER_STATUS_READY" {
            return Ok(false);
        }
        Ok(cm[0]["tools"].as_array().is_some_and(|tools| {
            ["ping", "list_sessions"]
                .iter()
                .all(|name| tools.iter().any(|tool| tool["name"] == *name))
        }))
    }

    pub fn still_current(&self) -> bool {
        process(self.root.session_pid).is_ok_and(|p| p.1 == self.root.session_start)
            && process(self.root.pid).is_ok_and(|p| p.1 == self.root.start)
            && process(self.pid).is_ok_and(|p| p.1 == self.sequence)
    }
    pub fn verify_conversation(&self, id: &str) -> Result<(), String> {
        let before = claims(self)?;
        if !before.contains(id) {
            return Err("antigravity UUID is not claimed by the launched root process".into());
        }
        let port = port(self)?;
        let agent = ureq::Agent::new_with_config(
            ureq::config::Config::builder()
                .proxy(None)
                .timeout_global(Some(Duration::from_secs(1)))
                .build(),
        );
        let mut root_claims = BTreeSet::new();
        if before.len() > 32 {
            return Err("antigravity root ownership is ambiguous".into());
        }
        for claim in &before {
            let mut response = agent
                .post(&format!(
                    "http://127.0.0.1:{port}/product.v1.ConversationService/GetConversation"
                ))
                .header("x-antigravity-csrf-token", &self.csrf)
                .send_json(json!({"conversationId":claim}))
                .map_err(|_| "antigravity root conversation verification failed")?;
            let value: Value = response
                .body_mut()
                .read_json()
                .map_err(|_| "invalid antigravity root conversation metadata")?;
            if value["id"].as_str() == Some(claim)
                && value["metadata"]["rootConversationId"].as_str() == Some(claim)
            {
                root_claims.insert(claim.clone());
            }
        }
        if root_claims != BTreeSet::from([id.to_string()]) {
            return Err(
                "antigravity conversation is a child or root ownership is unverified/ambiguous"
                    .into(),
            );
        }
        if !self.still_current() || claims(self)? != before {
            return Err("antigravity ownership changed during verification".into());
        }
        Ok(())
    }
}
