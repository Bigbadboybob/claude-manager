//! Daemon-side control plane. Phase 1 of doc/persistent-host-daemon.md
//! migrates these submodules one at a time:
//!
//!   - [`protocol`] — wire types. Stateless; moved in slice 4.
//!   - [`wire`] — per-connection length-prefixed JSON framing
//!     (read_request / write_response). Slice 10a-shell.
//!   - [`dispatch`] — method router. Placeholder in 10a-shell that
//!     returns `UnknownMethod` for every method; 10b started routing
//!     `ping`, 10c-b adds `start_session`.
//!   - [`methods`] — JSON-RPC method bodies that take `&mut DaemonState`.
//!     Seeded by 10c-b with `start_session`. 10c-d will add
//!     `send_input`, `kill_session`, `read_session_output` as the
//!     TUI's `tui/src/control/methods.rs` relocates here function-by-
//!     function.
//!   - `server`, `queue` — still in `tui/src/control/` because they
//!     touch the TUI's `App` state. They follow the `App`-state
//!     migration (10b–10e), at which point the deferred half of
//!     slice 4 (`server.rs` + `queue.rs` relocation) lands here.

pub mod auth;
mod board_token;
mod codex_delivery;
pub(crate) mod input_receipt;
pub mod prompt_delivery;
pub mod continuous_drain;
pub mod dispatch;
pub mod methods;
pub mod operator;
pub mod protocol;
pub mod send_key;
pub(crate) mod session_launch;
pub mod stream;
pub mod tls;
pub mod wire;

/// A durable quota hold remains authoritative even if relay state is absent.
/// Treat an unreadable path as held: input must not bypass an uncertain park.
pub(crate) fn codex_park_exists(root: &std::path::Path, uid: &str) -> bool {
    crate::notifications::directory(root, uid).join("codex-park").try_exists().unwrap_or(true)
}

/// The durable Codex marker can outlive a manual or automatic restart until
/// the first post-failure turn completes. A changed pid is not enough to make
/// it stale because the in-place restart deliberately keeps the same failure
/// fence while it publishes its reconcile notice.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CodexParkState {
    Absent,
    Active(serde_json::Value),
    Stale(serde_json::Value),
}

impl CodexParkState {
    pub(crate) fn is_active(&self) -> bool {
        matches!(self, Self::Active(_))
    }

    pub(crate) fn metadata(&self) -> Option<&serde_json::Value> {
        match self {
            Self::Active(value) | Self::Stale(value) => Some(value),
            Self::Absent => None,
        }
    }
}

/// Classify the current Codex quota marker against the session's latest
/// observed turn. The automatic wake path still treats the file itself as a
/// durable fence. This classifier is for explicit control calls and for the
/// quota-restart worker, where a post-failure turn is positive evidence that
/// the old marker no longer describes the live process.
pub(crate) fn codex_park_state(
    root: &std::path::Path,
    uid: &str,
    session: &crate::session::DaemonSession,
) -> CodexParkState {
    let current = crate::agent_state::current(session);
    let value = match crate::notifications::read_codex_park(root, uid) {
        Ok(Some(value)) => value,
        Ok(None) => {
            return if current.detail.parked_reason.is_some() {
                CodexParkState::Active(serde_json::Value::Null)
            } else {
                CodexParkState::Absent
            };
        }
        Err(_) => return CodexParkState::Active(serde_json::Value::Null),
    };

    let stale = value["thread_id"].as_str()
        .zip(crate::session::transcript_id_from_path(
            session.transcript_path.as_deref().unwrap_or_default(),
        ))
        .is_some_and(|(park_thread, current_thread)| park_thread != current_thread)
        || value["failed_at"].as_f64().is_some_and(|failed_at| {
            current.latest_start_at
                .or(current.engine_turn_started_at)
                .is_some_and(|started_at| started_at > failed_at)
                || (current.last_turn.status == Some(crate::agent_state::TurnStatus::Completed)
                    && current.last_turn.ended_at.is_some_and(|ended_at| ended_at > failed_at))
        });

    if stale {
        CodexParkState::Stale(value)
    } else {
        CodexParkState::Active(value)
    }
}

/// Build the warning returned with explicit input/key delivery. Park files
/// currently carry no account identifier, so this intentionally reports the
/// durable reason and timing without inventing an account name.
pub(crate) fn codex_park_warning(
    park: &CodexParkState,
    session: &crate::session::DaemonSession,
) -> serde_json::Value {
    let current = crate::agent_state::current(session);
    let metadata = park.metadata();
    let reason = metadata
        .and_then(|value| value["reason"].as_str())
        .or(current.detail.parked_reason.as_deref())
        .unwrap_or("quota_or_account_failure");
    let parked_since = metadata
        .and_then(|value| value["failed_at"].as_f64())
        .or_else(|| current.detail.parked_reason.as_ref().map(|_| current.since));
    let resumes_at = metadata
        .and_then(|value| value["resumes_at"].as_f64())
        .or(current.detail.resumes_at);
    let mut warning = serde_json::json!({
        "code": "codex_quota_park",
        "message": "Codex session is parked on a quota or account failure; input was accepted for immediate delivery, not held for readiness recovery. The current process may remain tied to the exhausted account, so an in-place restart may be needed before it can make progress.",
        "reason": reason,
        "delivery": "immediate",
    });
    if let Some(value) = parked_since { warning["parked_since"] = serde_json::json!(value); }
    if let Some(value) = resumes_at { warning["resumes_at"] = serde_json::json!(value); }
    warning
}

#[cfg(test)]
mod park_tests {
    #[test]
    fn park_stat_error_is_treated_as_parked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("not-a-directory");
        std::fs::write(&root, "").unwrap();
        assert!(super::codex_park_exists(&root, "session"));
    }
}
