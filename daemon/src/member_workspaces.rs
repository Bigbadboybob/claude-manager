//! Item-first streams. A reservation stays creating until spawn succeeds;
//! failed creation retains the recorded checkout/branch for an explicit retry.
use crate::control::protocol::{Caller, ErrorCode, Request};
use crate::items::rpc::{Ctx, RpcResult};
use crate::state::DaemonState;
use cm_holder_proto::org::OrgObject;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};

type Gates = (Mutex<HashSet<String>>, Condvar);
fn gates() -> &'static Gates {
    static GATES: OnceLock<Gates> = OnceLock::new();
    GATES.get_or_init(|| (Mutex::new(HashSet::new()), Condvar::new()))
}

/// Held from the first local write through the spawn result, never under the
/// daemon state lock. Different workspace reservations can proceed in parallel.
struct ReservationPermit(String);
impl ReservationPermit {
    fn acquire(id: &str) -> Self {
        let (mutex, changed) = gates();
        let mut active = mutex.lock().unwrap_or_else(|p| p.into_inner());
        while active.contains(id) {
            active = changed.wait(active).unwrap_or_else(|p| p.into_inner());
        }
        active.insert(id.into());
        Self(id.into())
    }
}
impl Drop for ReservationPermit {
    fn drop(&mut self) {
        let (mutex, changed) = gates();
        mutex
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.0);
        changed.notify_all();
    }
}

#[derive(Deserialize)]
struct Reservation {
    id: String,
    member_id: String,
    branch: String,
    repo_url: String,
    kind: String,
    state: String,
    base_sha: Option<String>,
    path: Option<PathBuf>,
    title: String,
    description: Option<String>,
    board: String,
    acting_as: String,
}

struct Operation {
    state: Arc<Mutex<DaemonState>>,
    api: crate::items::api::Api,
    actor: Value,
    daemon_id: String,
    id: String,
    path: PathBuf,
    was_ready: bool,
    spawned: bool,
    completed: bool,
    permit: Option<ReservationPermit>,
}

impl Operation {
    fn settle(&mut self, next: &str, base: Option<&str>, error: Option<&str>) -> RpcResult<Value> {
        let result = self.api.post(
            &format!("/org/workspaces/{}/settle", self.id),
            &json!({
                "actor": self.actor, "daemon_id": self.daemon_id, "state": next,
                "path": self.path, "base_sha": base, "error": error,
            }),
        );
        let reply = match result {
            // An identical-key caller may have read creating before waiting
            // for this permit. Never downgrade the winner's ready record.
            Err((ErrorCode::Conflict, message)) if message.starts_with("already_ready:") => {
                json!({"state":"ready"})
            }
            other => other?,
        };
        if reply["state"] == "ready" {
            self.was_ready = true;
        }
        Ok(reply)
    }

    fn local_state(&self, next: &str) -> RpcResult<()> {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ws) = st.workspaces.get_mut(&self.id) {
            let ready = ws
                .org
                .as_ref()
                .and_then(|o| o.get("workspace_state"))
                .and_then(Value::as_str)
                == Some("ready");
            if !ready || next == "ready" {
                cm_holder_proto::org::set(&mut ws.org, "workspace_state", json!(next));
            }
        }
        persist(&st)
    }

    fn fail(&mut self, detail: &str) {
        if self.completed || self.spawned || self.was_ready {
            return;
        }
        let detail = detail.chars().take(2000).collect::<String>();
        let next = match self.settle("failed", None, Some(&detail)) {
            Ok(reply) if reply["state"] == "ready" => "ready",
            Ok(_) => "failed",
            Err(error) => {
                eprintln!(
                    "cm-daemon: failed workspace {} awaits reconciliation: {}",
                    self.id, error.1
                );
                "failed"
            }
        };
        let _ = self.local_state(next);
        self.completed = true;
    }
}
impl Drop for Operation {
    fn drop(&mut self) {
        self.fail("item spawn aborted before successful spawn; checkout retained for retry");
    }
}

pub struct ItemWorkspace {
    pub id: String,
    pub path: PathBuf,
    pub branch: String,
    pub kind: String,
    pub member_id: String,
    pub board: String,
    pub title: String,
    pub prompt: String,
    acting_as: String,
    operation: Operation,
}

impl ItemWorkspace {
    pub fn org(&self) -> OrgObject {
        let mut org = None;
        crate::assistants::stamp(
            &mut org,
            &self.member_id,
            &self.acting_as,
            "item:central-reservation",
        );
        org.unwrap()
    }

    /// Re-read current membership immediately before spawn, without declaring
    /// creation complete. Argument preparation still owns the failure guard.
    pub fn validate(&mut self) -> RpcResult<()> {
        self.operation.settle("validate", None, None)?;
        Ok(())
    }

    /// Only a successful spawn completes ready. Once a child exists, return
    /// settlement trouble as a warning instead of hiding the accepted UID.
    pub fn spawned(&mut self) -> Option<String> {
        self.operation.spawned = true;
        let result = self
            .operation
            .settle("ready", None, None)
            .and_then(|_| self.operation.local_state("ready"));
        self.operation.completed = result.is_ok();
        self.operation.permit.take();
        result.err().map(|error| {
            format!(
                "session spawned; workspace {} settlement awaits reconciliation: {}",
                self.id, error.1
            )
        })
    }

    pub fn decorate(&self, result: &mut Value, n: i64) {
        result["item"] = json!(n);
        result["board"] = json!(self.board);
        result["workspace_id"] = json!(self.id);
        result["workspace_kind"] = json!(self.kind);
        result["branch"] = json!(self.branch);
    }
}

fn reserve(ctx: &Ctx, params: &Value) -> RpcResult<Reservation> {
    let row = ctx
        .api
        .post("/org/workspaces/reserve", params)
        .map_err(|(code, msg)| {
            if code == ErrorCode::NotFound && msg == "Not Found" {
                (
                    code,
                    "item workspace reservation needs an API deploy with member workspace support"
                        .into(),
                )
            } else {
                (code, msg)
            }
        })?;
    serde_json::from_value(row).map_err(|e| {
        (
            ErrorCode::Internal,
            format!("invalid workspace reservation: {e}"),
        )
    })
}

pub fn mint(
    state: &Arc<Mutex<DaemonState>>,
    uid: &str,
    n: i64,
    board: Option<&str>,
    request_id: Option<&str>,
) -> RpcResult<ItemWorkspace> {
    if n < 1 || n > i32::MAX as i64 {
        return Err((
            ErrorCode::InvalidParams,
            "item must be a positive 32-bit item number".into(),
        ));
    }
    let params = json!({"board": board});
    let ctx = Ctx::capture(
        state,
        &Request {
            id: String::new(),
            caller: Caller::session(uid),
            method: "mcp_start_session".into(),
            params: params.clone(),
        },
    )?;
    let resolved = crate::items::rpc::resolve_board(&ctx, &params)?;
    crate::items::rpc::authorize_edit(&ctx, &params, &resolved)?;
    let request_id = request_id
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let params = json!({"actor":ctx.actor(), "board":resolved["slug"], "n":n, "daemon_id":ctx.daemon_id, "request_id":request_id});
    let mut r = reserve(&ctx, &params)?;
    let permit = ReservationPermit::acquire(&r.id);
    let initial_path = r.path.clone().unwrap_or_else(|| {
        crate::worktree::worktree_dir_for_branch(PathBuf::new().as_path(), &r.branch).unwrap()
    });
    // Installed before the first local persist AND before re-reading the API:
    // errors from either operation must not strand a creating reservation.
    let mut operation = Operation {
        state: Arc::clone(state),
        api: ctx.api.clone(),
        actor: ctx.actor(),
        daemon_id: ctx.daemon_id.clone(),
        id: r.id.clone(),
        path: initial_path,
        was_ready: r.state == "ready",
        spawned: false,
        completed: false,
        permit: Some(permit),
    };
    let prepared = (|| {
        r = reserve(&ctx, &params)?;
        if r.id != operation.id
            || r.kind != "stream"
            || !r.branch.starts_with("cm-ws/")
            || !matches!(r.acting_as.as_str(), "assistant" | "worker")
        {
            return Err((
                ErrorCode::Conflict,
                "invalid member stream reservation".into(),
            ));
        }
        operation.was_ready |= r.state == "ready";
        let (candidates, repos_dir, allow_clone, entries) = {
            let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
            // Re-read the local record after waiting for the reservation's
            // permit. In particular, never replace a winner's base/path/state.
            if let Some(ws) = st.workspaces.get(&r.id) {
                let old = ws.org.as_ref();
                if old.and_then(|o| o.get("office_of")) != Some(&json!(r.member_id))
                    || old.and_then(|o| o.get("branch")) != Some(&json!(r.branch))
                {
                    return Err((
                        ErrorCode::Conflict,
                        "local workspace differs from its reservation".into(),
                    ));
                }
                operation.was_ready |= old
                    .and_then(|o| o.get("workspace_state"))
                    .and_then(Value::as_str)
                    == Some("ready");
                if let Some(path) = ws.worktree_path.as_ref() {
                    operation.path = path.clone();
                }
            }
            if let Some(path) = r.path.as_ref() {
                if st.workspaces.contains_key(&r.id) && operation.path != *path {
                    return Err((
                        ErrorCode::Conflict,
                        "local and central workspace paths differ".into(),
                    ));
                }
                operation.path = path.clone();
            }
            let candidates = st
                .workspaces
                .values()
                .flat_map(|w| {
                    w.main_repo_path
                        .iter()
                        .chain(w.worktree_path.iter())
                        .cloned()
                })
                .collect::<Vec<_>>();
            let mut org = OrgObject::new();
            for (key, value) in [
                ("workspace_kind", json!(r.kind)),
                ("office_of", json!(r.member_id)),
                ("stream_of", json!(crate::assistants::ASSISTANT)),
                ("branch", json!(r.branch)),
                ("base_sha", json!(r.base_sha)),
                ("daemon_id", json!(ctx.daemon_id)),
                ("binding_epoch", json!(1)),
                (
                    "workspace_state",
                    json!(if operation.was_ready {
                        "ready"
                    } else {
                        "creating"
                    }),
                ),
            ] {
                org.insert(key.into(), value);
            }
            st.workspaces.entry(r.id.clone()).or_insert_with(|| {
                crate::manifest::ManifestWorkspace {
                    id: r.id.clone(),
                    name: r.branch.clone(),
                    repo_url: Some(r.repo_url.clone()),
                    worktree_path: Some(operation.path.clone()),
                    org: Some(org),
                    ..Default::default()
                }
            });
            persist(&st)?;
            (
                candidates,
                st.config.repos_dir_or_default(),
                st.config.allow_clone,
                st.config
                    .repos
                    .iter()
                    .map(|e| (e.name.clone(), e.url.clone()))
                    .collect::<Vec<_>>(),
            )
        };
        if !operation.was_ready {
            operation.settle("creating", None, None)?;
        }
        let allowlist = entries
            .iter()
            .map(|(name, url)| crate::worktree::RepoAllow { name, url })
            .collect::<Vec<_>>();
        let repo = crate::worktree::locate_repo_clone(
            &r.repo_url,
            &candidates,
            &repos_dir,
            allow_clone,
            &allowlist,
        )
        .map_err(|e| (ErrorCode::Conflict, e))?;
        let local_base = state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .workspaces
            .get(&r.id)
            .and_then(|ws| {
                ws.org
                    .as_ref()?
                    .get("base_sha")?
                    .as_str()
                    .map(str::to_owned)
            });
        let base = if let Some(base) = r.base_sha.as_ref().or(local_base.as_ref()) {
            base.clone()
        } else {
            crate::worktree::resolve_project_main(&repo)
                .map_err(git_error)?
                .1
        };
        {
            let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
            let ws = st.workspaces.get_mut(&r.id).unwrap();
            ws.main_repo_path = Some(repo.clone());
            cm_holder_proto::org::set(&mut ws.org, "base_sha", json!(base));
            persist(&st)?;
        }
        if !operation.was_ready {
            operation.settle("creating", Some(&base), None)?;
        }
        if crate::worktree::local_branch_exists(&repo, &r.branch) {
            crate::worktree::ensure_worktree_materialized_from_record(
                &repo,
                &operation.path,
                &r.branch,
            )
            .map_err(git_error)?;
        } else {
            if operation.was_ready {
                return Err((
                    ErrorCode::Conflict,
                    format!(
                        "recorded workspace branch {} is missing; refusing to replace its work",
                        r.branch
                    ),
                ));
            }
            crate::worktree::create_subtask_worktree(
                &repo,
                &r.branch,
                crate::worktree::SubtaskStart::Base(&base),
            )
            .map_err(git_error)?;
        }
        crate::worktree::verify_task_worktree_repo(&repo, &operation.path).map_err(git_error)?;
        if crate::worktree::worktree_current_branch(&operation.path).as_deref() != Some(&r.branch) {
            return Err((
                ErrorCode::Conflict,
                "workspace checkout differs from its recorded branch".into(),
            ));
        }
        crate::worktree::setup_worktree(&repo, &operation.path);
        operation.local_state(if operation.was_ready {
            "ready"
        } else {
            "creating"
        })
    })();
    if let Err(error) = prepared {
        operation.fail(&error.1);
        return Err(error);
    }
    let prompt = match r.description.as_deref().filter(|d| !d.trim().is_empty()) {
        Some(d) => format!("{}\n\n{d}", r.title),
        None => r.title.clone(),
    };
    Ok(ItemWorkspace {
        id: r.id,
        path: operation.path.clone(),
        branch: r.branch,
        kind: r.kind,
        member_id: r.member_id,
        board: r.board,
        title: r.title,
        prompt,
        acting_as: r.acting_as,
        operation,
    })
}

/// The API also covers reservations absent from the local manifest (e.g. the
/// very first persist failed). Hold the gate registry through the API call so
/// a new local mint cannot start between the active snapshot and reconciliation.
pub fn reconcile_once(state: &Arc<Mutex<DaemonState>>) -> RpcResult<()> {
    let active = gates().0.lock().unwrap_or_else(|p| p.into_inner());
    let (url, token, messaging, live, local_creating) = {
        let st = state.lock().unwrap_or_else(|p| p.into_inner());
        (
            st.config.api_url.clone(),
            st.config.api_token.clone(),
            st.messaging.clone(),
            st.sessions
                .values()
                .map(|s| s.workspace_id.clone())
                .collect::<HashSet<_>>(),
            st.workspaces
                .iter()
                .filter(|(_, ws)| {
                    ws.org
                        .as_ref()
                        .and_then(|org| org.get("workspace_state"))
                        .and_then(Value::as_str)
                        == Some("creating")
                })
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>(),
        )
    };
    let daemon_id = messaging
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map(|s| s.daemon_id.clone())
        .ok_or((
            ErrorCode::Internal,
            "workspace reconciliation awaits messaging identity".into(),
        ))?;
    let api = crate::items::api::Api::from_config(&url, &token)?;
    let result = api.post(
        "/org/workspaces/reconcile",
        &json!({"daemon_id":daemon_id,
        "active_workspace_ids":active.iter().collect::<Vec<_>>(),"live_workspace_ids":live,
        "local_creating_workspace_ids":local_creating,"older_than_seconds":600}),
    )?;
    let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
    for row in result["reconciled"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(result["states"].as_array().into_iter().flatten())
    {
        if let (Some(id), Some(next)) = (row["id"].as_str(), row["state"].as_str()) {
            if !matches!(next, "ready" | "failed") {
                continue;
            }
            if let Some(ws) = st.workspaces.get_mut(id) {
                if ws
                    .org
                    .as_ref()
                    .and_then(|o| o.get("workspace_state"))
                    .and_then(Value::as_str)
                    != Some("ready")
                {
                    cm_holder_proto::org::set(&mut ws.org, "workspace_state", json!(next));
                }
            }
        }
    }
    persist(&st)
}

pub fn start(state: &Arc<Mutex<DaemonState>>) {
    let state = Arc::clone(state);
    let _ = std::thread::Builder::new()
        .name("member-workspace-reconcile".into())
        .spawn(move || loop {
            if let Err(error) = reconcile_once(&state) {
                eprintln!("cm-daemon: member workspace reconciliation: {}", error.1);
            }
            std::thread::sleep(std::time::Duration::from_secs(60));
        });
}

fn git_error(e: anyhow::Error) -> (ErrorCode, String) {
    (ErrorCode::Conflict, e.to_string())
}
fn persist(state: &DaemonState) -> RpcResult<()> {
    if let Some(path) = state.daemon_sessions_path.as_ref() {
        state.save_daemon_sessions(path).map_err(|e| {
            (
                ErrorCode::Internal,
                format!("could not persist member workspace: {e}"),
            )
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reconciliation_fixture(root: &std::path::Path, id: &str) -> Arc<Mutex<DaemonState>> {
        let state = Arc::new(Mutex::new(DaemonState::default()));
        {
            let mut st = state.lock().unwrap();
            st.messaging_root = root.join("messaging");
            let mut org = OrgObject::new();
            org.insert("workspace_kind".into(), json!("stream"));
            org.insert("workspace_state".into(), json!("creating"));
            st.workspaces.insert(
                id.into(),
                crate::manifest::ManifestWorkspace {
                    id: id.into(),
                    org: Some(org),
                    ..Default::default()
                },
            );
        }
        crate::messaging::startup::open_for_test(&state).unwrap();
        state
    }

    #[test]
    fn lost_settle_reply_recovers_local_creating_from_central_ready() {
        let _env = crate::test_support::env_lock();
        let root = tempfile::tempdir().unwrap();
        let state = reconciliation_fixture(root.path(), "lost-settle");
        let central = Arc::new(Mutex::new("creating"));
        let phase = Arc::clone(&central);
        let (url, _) = crate::items::org::test_stub(move |_, path, body| {
            match path {
                "/org/workspaces/lost-settle/settle" => {
                    assert_eq!(body["state"], "ready");
                    *phase.lock().unwrap() = "ready";
                    // Commit succeeded; the client cannot read the reply.
                    (200, "{".into())
                }
                "/org/workspaces/reconcile" => {
                    assert!(body["local_creating_workspace_ids"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("lost-settle")));
                    assert!(body["live_workspace_ids"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("lost-settle")));
                    (200,json!({"reconciled":[],"states":[{"id":"lost-settle","state":*phase.lock().unwrap()}]}).to_string())
                }
                _ => (404, "{}".into()),
            }
        });
        {
            let mut st = state.lock().unwrap();
            st.config.api_url = url.clone();
            st.config.api_token = "fixture".into();
            let mut params =
                crate::session::SpawnParams::new("ts-lost-child", "child", "/bin/sleep");
            params.args = vec!["30".into()];
            params.workspace_id = "lost-settle".into();
            st.sessions.insert(
                "ts-lost-child".into(),
                crate::session::DaemonSession::spawn(params).unwrap(),
            );
        }
        let mut workspace = ItemWorkspace {
            id: "lost-settle".into(),
            path: root.path().join("checkout"),
            branch: "cm-ws/member-1234567".into(),
            kind: "stream".into(),
            member_id: "member".into(),
            board: "work".into(),
            title: "title".into(),
            prompt: "brief".into(),
            acting_as: "assistant".into(),
            operation: Operation {
                state: Arc::clone(&state),
                api: crate::items::api::Api::from_config(&url, "fixture").unwrap(),
                actor: json!({"pid":"caller"}),
                daemon_id: "host".into(),
                id: "lost-settle".into(),
                path: root.path().join("checkout"),
                was_ready: false,
                spawned: false,
                completed: false,
                permit: None,
            },
        };
        assert!(workspace
            .spawned()
            .unwrap()
            .contains("settlement awaits reconciliation"));
        assert_eq!(*central.lock().unwrap(), "ready");
        assert_eq!(
            state.lock().unwrap().workspaces["lost-settle"]
                .org
                .as_ref()
                .unwrap()["workspace_state"],
            "creating"
        );
        reconcile_once(&state).unwrap();
        assert_eq!(
            state.lock().unwrap().workspaces["lost-settle"]
                .org
                .as_ref()
                .unwrap()["workspace_state"],
            "ready"
        );
        state.lock().unwrap().sessions.clear();
    }

    #[test]
    fn lost_reconcile_reply_recovers_local_creating_from_central_failed() {
        let _env = crate::test_support::env_lock();
        let root = tempfile::tempdir().unwrap();
        let state = reconciliation_fixture(root.path(), "lost-reconcile");
        let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = Arc::clone(&first);
        let (url, _) = crate::items::org::test_stub(move |_, path, body| {
            assert_eq!(path, "/org/workspaces/reconcile");
            assert!(body["local_creating_workspace_ids"]
                .as_array()
                .unwrap()
                .contains(&json!("lost-reconcile")));
            if flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
                // Central failed was committed but this reconciliation reply
                // was lost. The next call returns no newly changed rows.
                (200, "{".into())
            } else {
                (
                    200,
                    json!({"reconciled":[],"states":[{"id":"lost-reconcile","state":"failed"}]})
                        .to_string(),
                )
            }
        });
        {
            let mut st = state.lock().unwrap();
            st.config.api_url = url;
            st.config.api_token = "fixture".into();
        }
        assert!(reconcile_once(&state).is_err());
        assert_eq!(
            state.lock().unwrap().workspaces["lost-reconcile"]
                .org
                .as_ref()
                .unwrap()["workspace_state"],
            "creating"
        );
        reconcile_once(&state).unwrap();
        assert_eq!(
            state.lock().unwrap().workspaces["lost-reconcile"]
                .org
                .as_ref()
                .unwrap()["workspace_state"],
            "failed"
        );
    }

    #[test]
    fn a_concurrent_winners_already_ready_reply_is_success_and_never_downgraded() {
        let _env = crate::test_support::env_lock();
        let (url, seen) = crate::items::org::test_stub(|_, _, _| {
            (409,json!({"detail":{"code":"already_ready","message":"a ready workspace cannot return to creating/failed"}}).to_string())
        });
        let mut operation = Operation {
            state: Arc::new(Mutex::new(DaemonState::default())),
            api: crate::items::api::Api::from_config(&url, "fixture").unwrap(),
            actor: json!({"pid":"caller"}),
            daemon_id: "host".into(),
            id: "winner".into(),
            path: PathBuf::from("/work/winner"),
            was_ready: false,
            spawned: false,
            completed: false,
            permit: None,
        };
        assert_eq!(
            operation.settle("creating", None, None).unwrap()["state"],
            "ready"
        );
        drop(operation);
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "the loser must not attempt failed after observing ready"
        );
    }

    #[test]
    fn startup_reconciliation_excludes_active_mints_and_preserves_local_ready() {
        let _env = crate::test_support::env_lock();
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Mutex::new(DaemonState::default()));
        {
            let mut st = state.lock().unwrap();
            st.messaging_root = root.path().join("messaging");
            for (id, phase) in [("abandoned", "creating"), ("winner", "ready")] {
                let mut org = OrgObject::new();
                org.insert("workspace_kind".into(), json!("stream"));
                org.insert("workspace_state".into(), json!(phase));
                st.workspaces.insert(
                    id.into(),
                    crate::manifest::ManifestWorkspace {
                        id: id.into(),
                        org: Some(org),
                        ..Default::default()
                    },
                );
            }
        }
        crate::messaging::startup::open_for_test(&state).unwrap();
        let _permit = ReservationPermit::acquire("still-minting");
        let (url, _) = crate::items::org::test_stub(move |method, path, body| {
            assert_eq!((method, path), ("POST", "/org/workspaces/reconcile"));
            assert!(body["active_workspace_ids"]
                .as_array()
                .unwrap()
                .contains(&json!("still-minting")));
            assert_eq!(body["older_than_seconds"], 600);
            (200,json!({"reconciled":[{"id":"abandoned","state":"failed"},{"id":"winner","state":"failed"}]}).to_string())
        });
        {
            let mut st = state.lock().unwrap();
            st.config.api_url = url;
            st.config.api_token = "fixture".into();
        }
        reconcile_once(&state).unwrap();
        let st = state.lock().unwrap();
        assert_eq!(
            st.workspaces["abandoned"].org.as_ref().unwrap()["workspace_state"],
            "failed"
        );
        assert_eq!(
            st.workspaces["winner"].org.as_ref().unwrap()["workspace_state"],
            "ready"
        );
    }
}
