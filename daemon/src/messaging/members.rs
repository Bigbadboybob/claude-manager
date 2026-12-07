//! The API -> coordinator bridge, called only with an authenticated API reply.
use crate::state::DaemonState;
use serde_json::Value;
use serde_json::json;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) fn heartbeat_facts(state: &Arc<Mutex<DaemonState>>) -> Vec<Value> {
    let handle = state.lock().unwrap_or_else(|p| p.into_inner()).messaging.clone();
    let mut facts = {
        // Resource observations are best effort. A busy messaging store must
        // never delay the existing holder heartbeat, including with C3 off.
        let Ok(mut slot) = handle.try_lock() else { return Vec::new(); };
        let Some(store) = slot.as_mut() else { return Vec::new(); };
        store.continuity_resource_facts().unwrap_or_else(|error| {
            eprintln!("cm messaging: member resource facts: {error}");
            Vec::new()
        })
    };
    if facts.is_empty() { return facts; }
    let workspaces = {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        s.workspaces.values().filter_map(|workspace| {
            let kind = match crate::lifecycle_guard::workspace_kind(workspace) {
                crate::lifecycle_guard::WorkspaceKind::Stream => "stream",
                crate::lifecycle_guard::WorkspaceKind::Ephemeral => "ephemeral",
                _ => return None,
            };
            let member = workspace.org.as_ref().and_then(|o|o.get("office_of")).and_then(Value::as_str).map(str::to_owned)
                .or_else(|| s.sessions.values().filter(|session|session.workspace_id==workspace.id)
                    .find_map(|session|crate::assistants::of_session(session).map(|m|m.member_id)));
            Some((member,workspace.id.clone(),workspace.worktree_path.clone(),kind,workspace.is_closed))
        }).collect::<Vec<_>>()
    };
    // Git work runs after both CM locks are dropped. Bound the whole batch
    // and each process; an unobserved checkout is reported honestly.
    let started = Instant::now();
    for fact in &mut facts {
        let mut observed = Vec::new();
        for (member,id,path,kind,closed) in &workspaces {
            if member.as_deref()!=fact["member_id"].as_str() { continue; }
            let dirty = if started.elapsed()<Duration::from_secs(1) {
                path.as_deref().map(dirty_state).unwrap_or("not tracked")
            } else { "not tracked" };
            let daemon = fact["pid"].as_str().and_then(|pid|pid.strip_prefix("agent:")).and_then(|s|s.split_once(':')).map(|(d,_)|d);
            observed.push(json!({"id":id,"daemon_id":daemon,"kind":kind,"path":path,"closed":closed,"dirty_state":dirty}));
        }
        fact["resources"]["workspaces"] = json!(observed);
    }
    facts
}

fn dirty_state(path: &Path) -> &'static str {
    let Ok(mut child) = Command::new("git").args(["--no-optional-locks","-c","core.fsmonitor=false","-C"])
        .arg(path).args(["status","--porcelain","--untracked-files=normal"])
        .stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else { return "not tracked"; };
    let mut stdout = child.stdout.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || { let _ = sender.send(stdout.read(&mut [0_u8])); });
    let started = Instant::now();
    let mut eof = false;
    loop {
        if let Ok(result) = receiver.try_recv() {
            match result {
                Ok(0) => eof = true,
                Ok(_) => { let _ = child.kill(); let _ = child.wait(); return "dirty"; }
                Err(_) => { let _ = child.kill(); let _ = child.wait(); return "not tracked"; }
            }
        }
        if eof {
            if let Ok(Some(status)) = child.try_wait() {
                return if status.success() { "clean" } else { "not tracked" };
            }
        }
        if started.elapsed()>=Duration::from_millis(200) {
            let _ = child.kill(); let _ = child.wait(); return "not tracked";
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub(crate) fn absorb_api_reply(state: &Arc<Mutex<DaemonState>>, reply: &Value) {
    if reply["org"].get("member_continuity").is_none()
        && reply["org"].get("member_private_preferences").is_none() { return; }
    let handle = state.lock().unwrap_or_else(|p| p.into_inner()).messaging.clone();
    // No API call, state lock or per-UID lock is held while entering Store.
    let mut slot = handle.lock().unwrap_or_else(|p| p.into_inner());
    let Some(store) = slot.as_mut() else { return; };
    let mut authority = super::task_authority::View::new(store);
    if let Some(private) = reply["org"].get("member_private_preferences") {
        if let Err(error) = authority.absorb_private_member_preferences(private) {
            eprintln!("cm messaging: private member preferences: {error}");
        }
    }
    if let Some(projection) = reply["org"].get("member_continuity").filter(|_|authority.is_coordinator()) {
        if let Err(error) = authority.publish_member_routes(projection) {
            eprintln!("cm messaging: API member routes: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_dirty_observation_reports_real_changes_and_unknown_paths() {
        let temp = tempfile::tempdir().unwrap();
        assert!(Command::new("git").args(["init","--quiet"]).arg(temp.path()).status().unwrap().success());
        assert_eq!(dirty_state(temp.path()),"clean");
        std::fs::write(temp.path().join("uncommitted"),"keep me").unwrap();
        assert_eq!(dirty_state(temp.path()),"dirty");
        assert_eq!(std::fs::read_to_string(temp.path().join("uncommitted")).unwrap(),"keep me");
        assert_eq!(dirty_state(&temp.path().join("missing")),"not tracked");
    }

    #[test]
    fn off_api_reply_does_not_acquire_the_messaging_slot() {
        let state = Arc::new(Mutex::new(DaemonState::default()));
        let handle = state.lock().unwrap().messaging.clone();
        let _held = handle.lock().unwrap();
        absorb_api_reply(&state,&json!({"org":{"members":{}}}));
        assert!(state.try_lock().is_ok());
    }

    #[test]
    fn resource_facts_do_not_wait_for_a_busy_messaging_slot() {
        let state = Arc::new(Mutex::new(DaemonState::default()));
        let handle = state.lock().unwrap().messaging.clone();
        let _held = handle.lock().unwrap();
        assert!(heartbeat_facts(&state).is_empty());
        assert!(state.try_lock().is_ok());
    }
}
