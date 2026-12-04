//! Authenticated, receipt-bound control of the existing Codex relay.
use serde_json::{json, Value};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub(super) fn call(
    root: &Path,
    uid: &str,
    pid: libc::pid_t,
    request: &Value,
) -> io::Result<Option<Value>> {
    let registry = crate::notifications::directory(root, uid).join("interrupt-control");
    let bytes = match std::fs::File::open(registry) {
        Ok(file) => {
            let mut b = Vec::new();
            file.take(4097).read_to_end(&mut b)?;
            b
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if bytes.len() > 4096 {
        return Err(io::Error::other("oversized relay registry"));
    }
    let endpoint: Value = serde_json::from_slice(&bytes)?;
    // Version 1 reused the daemon counter as a relay counter, including when
    // checking submission evidence. Never arm that incompatible protocol.
    if endpoint["capacity_fork_override"] != 2 {
        return Ok(None);
    }
    let socket = endpoint["socket"]
        .as_str()
        .ok_or_else(|| io::Error::other("missing relay socket"))?;
    let mut stream = UnixStream::connect(socket)?;
    verify_peer(&stream, pid)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    serde_json::to_writer(&mut stream, request)?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    let mut reply = String::new();
    BufReader::new(stream.take(65537)).read_line(&mut reply)?;
    if reply.len() > 65536 {
        return Err(io::Error::other("oversized capacity relay reply"));
    }
    serde_json::from_str(&reply)
        .map(Some)
        .map_err(io::Error::other)
}

#[cfg(target_os = "linux")]
fn verify_peer(stream: &UnixStream, pid: libc::pid_t) -> io::Result<()> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut length,
        )
    } == 0;
    if !ok || cred.pid != pid {
        return Err(io::Error::other("capacity relay process changed"));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn verify_peer(_stream: &UnixStream, _pid: libc::pid_t) -> io::Result<()> {
    Err(io::Error::other(
        "capacity relay requires Linux peer credentials",
    ))
}

pub(super) fn request(target: &super::Target, receipt: &super::Receipt, action: &str) -> Value {
    json!({"op":"capacity_fork_override", "action":action,
        "request_id":receipt.model_request_id, "session_uid":target.uid,
        "pid":target.pid, "incarnation":target.incarnation,
        "thread_id":crate::session::transcript_id_from_path(&receipt.source_transcript),
        "model":receipt.requested_model, "turn_seq":receipt.turn_seq,
        "relay_turn_seq":receipt.relay_turn_seq,
        "failure_at":receipt.failure_at, "receipt_path":target.receipt})
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    #[test]
    fn capability_absence_and_peer_identity_are_checked_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(call(dir.path(), "uid", 0, &json!({})).unwrap().is_none());
        let registry = crate::notifications::directory(dir.path(), "uid");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(registry.join("interrupt-control"), "{}").unwrap();
        assert!(call(dir.path(), "uid", 0, &json!({})).unwrap().is_none());
        std::fs::write(registry.join("interrupt-control"),
            json!({"socket":"must-not-connect", "capacity_fork_override":1}).to_string()).unwrap();
        assert!(call(dir.path(), "uid", 0, &json!({})).unwrap().is_none(),
            "v1 relays retain same-model fallback without an incompatible arm");
        let socket = dir.path().join("relay.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        std::fs::write(
            registry.join("interrupt-control"),
            json!({"socket":socket,"capacity_fork_override":2}).to_string(),
        )
        .unwrap();
        assert!(call(dir.path(), "uid", 0, &json!({}))
            .unwrap_err()
            .to_string()
            .contains("process changed"));
        let (mut rejected, _) = listener.accept().unwrap();
        let mut bytes = String::new();
        rejected.read_to_string(&mut bytes).unwrap();
        assert!(bytes.is_empty());
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["action"], "arm");
            reader
                .get_mut()
                .write_all(b"{\"status\":\"armed\"}\n")
                .unwrap();
        });
        let proof = call(
            dir.path(),
            "uid",
            std::process::id() as libc::pid_t,
            &json!({"action":"arm"}),
        )
        .unwrap()
        .unwrap();
        assert_eq!(proof["status"], "armed");
        server.join().unwrap();
    }
}
