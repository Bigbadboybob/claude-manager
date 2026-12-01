//! Antigravity slice-1 hook identity and initial-prompt confirmation.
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
) -> MethodResult {
    let uid = params.get("session_uid").and_then(Value::as_str).ok_or((
        ErrorCode::InvalidParams,
        "antigravity report requires session_uid".into(),
    ))?;
    if caller_uid.is_some_and(|caller| caller != uid) {
        return Err((
            ErrorCode::Unauthorized,
            "session.agent_report is self-only".into(),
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
    let mut state = state_arc.lock().unwrap_or_else(|p| p.into_inner());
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
        let qualified = session
            .effort
            .as_ref()
            .map(|effort| format!("{requested}-{effort}"));
        if observed != requested && qualified.as_ref() != Some(observed) {
            return Err((ErrorCode::Conflict, "antigravity modelName differs from the requested model; possible silent substitution".into()));
        }
    }
    if payload.is_subagent
        || payload.agent_id.is_some()
        || payload
            .root_conversation_id
            .as_ref()
            .is_some_and(|root| root != &payload.conversation_id)
    {
        return Err((
            ErrorCode::InvalidParams,
            "antigravity subagent report cannot bind a root session".into(),
        ));
    }
    let worktree = state
        .workspaces
        .get(&session.workspace_id)
        .and_then(|ws| ws.worktree_path.as_deref())
        .ok_or((
            ErrorCode::Conflict,
            "antigravity session has no worktree".into(),
        ))?;
    crate::antigravity::validate_binding(
        &payload.conversation_id,
        &payload.transcript_path,
        worktree,
        &payload.workspace_paths,
    )
    .map_err(|e| (ErrorCode::InvalidParams, e))?;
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
    let changed = session.transcript_path.as_deref() != Some(payload.transcript_path.as_str());
    let session = state.sessions.get_mut(uid).unwrap();
    if changed {
        session.generation = session.generation.saturating_add(1);
        session.transcript_path = Some(payload.transcript_path);
    }
    // PreInvocation is launch-consumption evidence. Full turn-state semantics,
    // including Stop/interrupt/background work, belong to slice 2.
    if event == "PreInvocation" {
        session.stamp_engine_activity();
        let mut cell = session
            .agent_state
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        cell.inputs.hooks.prompt_at = Some(crate::agent_state::unix_now());
    }
    let entry = changed.then(|| transcript_updated_entry(session));
    if let Some(entry) = entry {
        state.persist_sessions_best_effort();
        broadcast_transcript_updated(&state, uid, entry);
    }
    Ok(json!({"ok":true,"applied":true,"bound":true}))
}
