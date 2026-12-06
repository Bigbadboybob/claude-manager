//! Item-first member streams. The API reserves an immutable workspace identity
//! before any git/clone/setup work. The manifest is the local durable record.
use crate::control::protocol::{Caller, ErrorCode, Request};
use crate::items::rpc::{Ctx, RpcResult};
use crate::state::DaemonState;
use cm_holder_proto::org::OrgObject;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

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
    api: crate::items::api::Api,
    actor: Value,
    daemon_id: String,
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

    /// Last central member read immediately before spawn, after model/argv
    /// preparation. A concurrent promote/reassign must not use a stale stamp.
    pub fn validate(&self) -> RpcResult<()> {
        self.api.post(&format!("/org/workspaces/{}/settle", self.id), &json!({
            "actor": self.actor, "daemon_id": self.daemon_id, "state": "ready", "path": self.path,
        }))?;
        Ok(())
    }

    pub fn decorate(&self, result: &mut Value, n: i64) {
        result["item"] = json!(n);
        result["board"] = json!(self.board);
        result["workspace_id"] = json!(self.id);
        result["workspace_kind"] = json!(self.kind);
        result["branch"] = json!(self.branch);
    }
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
    let row = ctx
        .api
        .post(
            "/org/workspaces/reserve",
            &json!({
                "actor": ctx.actor(), "board": resolved["slug"], "n": n,
                "daemon_id": ctx.daemon_id, "request_id": request_id,
            }),
        )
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
    let r: Reservation = serde_json::from_value(row).map_err(|e| {
        (
            ErrorCode::Internal,
            format!("invalid workspace reservation: {e}"),
        )
    })?;
    if r.kind != "stream"
        || !r.branch.starts_with("cm-ws/")
        || !matches!(r.acting_as.as_str(), "assistant" | "worker")
    {
        return Err((
            ErrorCode::Conflict,
            "item workspace reservation is not a member stream".into(),
        ));
    }
    let path = r.path.clone().unwrap_or_else(|| {
        crate::worktree::worktree_dir_for_branch(PathBuf::new().as_path(), &r.branch).unwrap()
    });
    let mut org = OrgObject::new();
    for (key, value) in [
        ("workspace_kind", json!(r.kind)),
        ("office_of", json!(r.member_id)),
        ("stream_of", json!(crate::assistants::ASSISTANT)),
        ("branch", json!(r.branch)),
        ("base_sha", json!(r.base_sha)),
        ("daemon_id", json!(ctx.daemon_id)),
        ("workspace_state", json!("creating")),
        // Prevent old task-tree pushes or restart binding inference from
        // treating an item's task hint as ownership of this member checkout.
        ("binding_epoch", json!(1)),
    ] {
        org.insert(key.into(), value);
    }
    let (candidates, repos_dir, allow_clone, allow_entries) = {
        let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(old) = st.workspaces.get(&r.id).and_then(|w| w.org.as_ref()) {
            if old.get("office_of") != Some(&json!(r.member_id))
                || old.get("branch") != Some(&json!(r.branch))
            {
                return Err((
                    ErrorCode::Conflict,
                    "local workspace does not match the central reservation".into(),
                ));
            }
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
        st.workspaces
            .entry(r.id.clone())
            .or_insert_with(|| crate::manifest::ManifestWorkspace {
                id: r.id.clone(),
                name: r.branch.clone(),
                repo_url: Some(r.repo_url.clone()),
                worktree_path: Some(path.clone()),
                org: Some(org),
                ..Default::default()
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
    let prepared = (|| {
        if r.state != "ready" {
            ctx.api.post(&format!("/org/workspaces/{}/settle", r.id), &json!({
                "actor": ctx.actor(), "daemon_id": ctx.daemon_id, "state": "creating", "path": path,
            }))?;
        }
        let allowlist = allow_entries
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
        .map_err(|e| (ErrorCode::Conflict, e.to_string()))?;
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
        // Persist the cut point BEFORE git: a retry after interrupted creation
        // must not move the branch to a newer trunk.
        {
            let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
            let ws = st.workspaces.get_mut(&r.id).unwrap();
            ws.main_repo_path = Some(repo.clone());
            cm_holder_proto::org::set(&mut ws.org, "base_sha", json!(base));
            persist(&st)?;
        }
        if r.state != "ready" {
            ctx.api.post(&format!("/org/workspaces/{}/settle", r.id), &json!({
                "actor": ctx.actor(), "daemon_id": ctx.daemon_id, "state": "creating", "path": path, "base_sha": base,
            }))?;
        }
        if crate::worktree::local_branch_exists(&repo, &r.branch) {
            crate::worktree::ensure_worktree_materialized_from_record(&repo, &path, &r.branch)
                .map_err(git_error)?;
        } else {
            if r.state == "ready" {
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
        crate::worktree::verify_task_worktree_repo(&repo, &path).map_err(git_error)?;
        if crate::worktree::worktree_current_branch(&path).as_deref() != Some(&r.branch) {
            return Err((
                ErrorCode::Conflict,
                "workspace checkout is on a different branch than its record".into(),
            ));
        }
        crate::worktree::setup_worktree(&repo, &path);
        ctx.api.post(
            &format!("/org/workspaces/{}/settle", r.id),
            &json!({
                "actor": ctx.actor(), "daemon_id": ctx.daemon_id, "state": "ready",
                "path": path, "base_sha": base,
            }),
        )?;
        let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
        let ws = st.workspaces.get_mut(&r.id).unwrap();
        cm_holder_proto::org::set(&mut ws.org, "workspace_state", json!("ready"));
        persist(&st)
    })();
    if let Err(error) = prepared {
        // Keep the checkout/branch as evidence, and make interrupted or failed
        // reservations inspectable. Do not erase a ready record on a retry.
        if r.state != "ready" {
            let _ = ctx.api.post(
                &format!("/org/workspaces/{}/settle", r.id),
                &json!({
                    "actor": ctx.actor(), "daemon_id": ctx.daemon_id, "state": "failed",
                    "path": path, "error": error.1.chars().take(2000).collect::<String>(),
                }),
            );
            let mut st = state.lock().unwrap_or_else(|p| p.into_inner());
            let ws = st.workspaces.get_mut(&r.id).unwrap();
            cm_holder_proto::org::set(&mut ws.org, "workspace_state", json!("failed"));
            let _ = persist(&st);
        }
        return Err(error);
    }
    let prompt = match r.description.as_deref().filter(|d| !d.trim().is_empty()) {
        Some(d) => format!("{}\n\n{d}", r.title),
        None => r.title.clone(),
    };
    Ok(ItemWorkspace {
        id: r.id,
        path,
        branch: r.branch,
        kind: r.kind,
        member_id: r.member_id,
        board: r.board,
        title: r.title,
        prompt,
        acting_as: r.acting_as,
        api: ctx.api.clone(),
        actor: ctx.actor(),
        daemon_id: ctx.daemon_id,
    })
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
