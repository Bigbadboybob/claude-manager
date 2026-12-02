//! Root agy hook identity is established by the Unix peer and the CLI itself.
use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AntigravityHookPayload {
    conversation_id: String,
    transcript_path: String,
    workspace_paths: Vec<PathBuf>,
    #[serde(default)]
    model_name: Option<String>,
    #[serde(default)]
    root_conversation_id: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    is_subagent: bool,
}

pub(super) fn agent_report(
    state_arc: &Arc<Mutex<DaemonState>>,
    params: &Value,
    caller_uid: Option<&str>,
    peer_pid: Option<u32>,
) -> MethodResult {
    let uid = params.get("session_uid").and_then(Value::as_str).ok_or((
        ErrorCode::InvalidParams,
        "antigravity report requires session_uid".into(),
    ))?;
    if caller_uid != Some(uid) {
        return Err((
            ErrorCode::Unauthorized,
            "antigravity hook report requires its own Session caller".into(),
        ));
    }
    let event = params.get("event").and_then(Value::as_str).unwrap_or("");
    if ![
        "SessionStart",
        "PreInvocation",
        "PostInvocation",
        "PreToolUse",
        "PostToolUse",
        "Stop",
    ]
    .contains(&event)
    {
        return Err((
            ErrorCode::InvalidParams,
            "unknown antigravity hook event".into(),
        ));
    }
    let payload: AntigravityHookPayload =
        serde_json::from_value(params.get("payload").cloned().unwrap_or(Value::Null))
            .map_err(|e| (ErrorCode::InvalidParams, format!("antigravity report: {e}")))?;
    let (pid, start, incarnation, binary, worktree, cell) = {
        let state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
        if state.restarting {
            return Err((
                ErrorCode::Conflict,
                "brain restart in progress; retry the latest report".into(),
            ));
        }
        let session = state
            .sessions
            .get(uid)
            .ok_or((ErrorCode::NotFound, "antigravity session not found".into()))?;
        if session.session_type != "antigravity" {
            return Err((
                ErrorCode::InvalidParams,
                "report kind does not match the session engine".into(),
            ));
        }
        if session.last_exit.kernel_set() {
            return Err((ErrorCode::Conflict, "session has exited".into()));
        }
        if let (Some(requested), Some(observed)) = (&session.model, &payload.model_name) {
            if observed != requested
                && session
                    .effort
                    .as_ref()
                    .map(|e| format!("{requested}-{e}"))
                    .as_ref()
                    != Some(observed)
            {
                return Err((ErrorCode::Conflict,"antigravity modelName differs from the requested model; possible silent substitution".into()));
            }
        }
        let worktree = state
            .workspaces
            .get(&session.workspace_id)
            .and_then(|ws| ws.worktree_path.clone())
            .ok_or((
                ErrorCode::Conflict,
                "antigravity session has no worktree".into(),
            ))?;
        let start = session
            .agent_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .child_start_time
            .ok_or((
                ErrorCode::Conflict,
                "antigravity launch has no trusted process incarnation".into(),
            ))?;
        let executable = session
            .agent_state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .antigravity_executable
            .clone()
            .ok_or((
                ErrorCode::Conflict,
                "antigravity launch has no trusted executable identity".into(),
            ))?;
        (
            session.pid as u32,
            start,
            session.holder_incarnation,
            executable,
            worktree,
            session.agent_state.clone(),
        )
    };
    // Optional hook fields only reject; their absence never establishes root.
    if payload.is_subagent
        || payload.agent_id.is_some()
        || payload
            .root_conversation_id
            .as_ref()
            .is_some_and(|id| id != &payload.conversation_id)
    {
        return Err((
            ErrorCode::InvalidParams,
            "antigravity child report cannot bind a root session".into(),
        ));
    }
    crate::antigravity::validate_binding(
        &payload.conversation_id,
        &payload.transcript_path,
        &worktree,
        &payload.workspace_paths,
    )
    .map_err(|e| (ErrorCode::InvalidParams, e))?;
    let peer = crate::antigravity_provenance::authenticate(
        pid,
        start,
        incarnation,
        &binary,
        uid,
        peer_pid,
    )
    .map_err(|e| (ErrorCode::Unauthorized, e))?;
    let stale = |order: &crate::antigravity_provenance::Order| {
        !order.permits(&peer.root, peer.sequence, &payload.conversation_id)
    };
    if cell
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .antigravity_order
        .as_ref()
        .is_some_and(stale)
    {
        return Err((
            ErrorCode::Conflict,
            "stale antigravity hook sequence or launch incarnation".into(),
        ));
    }
    // Proc and loopback I/O are outside the daemon state lock. A root must
    // actually hold the presence descriptor, and its API must identify it as
    // the only claimed root conversation. An arbitrary UUID cannot bind.
    peer.verify_conversation(&payload.conversation_id)
        .map_err(|e| (ErrorCode::Unauthorized, e))?;
    let mut state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
    let session = state.sessions.get(uid).ok_or((
        ErrorCode::NotFound,
        "antigravity session disappeared".into(),
    ))?;
    if state.restarting
        || session.pid as u32 != pid
        || session.holder_incarnation != incarnation
        || !Arc::ptr_eq(&session.agent_state, &cell)
        || session.last_exit.kernel_set()
        || !peer.still_current()
    {
        return Err((
            ErrorCode::Conflict,
            "antigravity launch incarnation changed during report".into(),
        ));
    }
    if state.sessions.iter().any(|(other_uid, other)| {
        other_uid != uid
            && !other.last_exit.kernel_set()
            && other.transcript_path.as_deref() == Some(payload.transcript_path.as_str())
    }) {
        return Err((
            ErrorCode::Conflict,
            "antigravity conversation is already bound to another live session".into(),
        ));
    }
    let session = state.sessions.get_mut(uid).unwrap();
    let mut cell = cell.lock().unwrap_or_else(|p| p.into_inner());
    if cell.antigravity_order.as_ref().is_some_and(stale) {
        return Err((
            ErrorCode::Conflict,
            "stale antigravity hook sequence or launch incarnation".into(),
        ));
    }
    let changed = session.transcript_path.as_deref() != Some(payload.transcript_path.as_str());
    if changed {
        session.generation = session.generation.saturating_add(1);
        session.transcript_path = Some(payload.transcript_path);
    }
    cell.antigravity_order = Some(crate::antigravity_provenance::Order {
        root: peer.root,
        sequence: peer.sequence,
        conversation: payload.conversation_id,
    });
    if event == "PreInvocation" {
        session.stamp_engine_activity();
        cell.inputs.hooks.prompt_at = Some(crate::agent_state::unix_now());
    }
    drop(cell);
    let entry = changed.then(|| transcript_updated_entry(session));
    state.persist_sessions_best_effort();
    if let Some(entry) = entry {
        broadcast_transcript_updated(&state, uid, entry);
    }
    Ok(json!({"ok":true,"applied":true,"bound":true,"kernel_sequence":peer.sequence}))
}
