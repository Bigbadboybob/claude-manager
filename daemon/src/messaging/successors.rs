//! Authenticate once on the home daemon; paired-daemon sync carries that decision.
use super::ChatError;
use crate::{control::protocol::Request, items::rpc::Ctx, state::DaemonState};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

pub(crate) fn set(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Result<Value, ChatError> {
    let ctx = Ctx::capture(state, req).map_err(|(_, message)| ChatError {
        code: "unauthorized".into(),
        message,
    })?;
    let (handle, sync) = {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        if s.draining {
            return Err(ChatError {
                code: "draining".into(),
                message: "Daemon is restarting; retry the same request".into(),
            });
        }
        (s.messaging.clone(), s.messaging_sync.clone())
    };
    let participant = {
        let slot = super::health::messaging_store_lock(&handle);
        let store = slot.as_ref().ok_or_else(super::startup::starting)?;
        if let Some(prior) = store.successor_retry(&ctx.pid, &req.params)? {
            return Ok(prior);
        }
        let reference = req.params["participant"]
            .as_str()
            .ok_or_else(|| ChatError {
                code: "invalid_params".into(),
                message: "participant is required".into(),
            })?;
        store.successor_participant(reference, &[])?
    };
    if !ctx.owner && !ctx.global {
        ctx.api
            .post(
                "/org/participant-authority",
                &json!({"actor":ctx.actor(),"pid":participant}),
            )
            .map_err(|(_, message)| ChatError {
                code: "unauthorized".into(),
                message,
            })?;
    }
    let mut slot = super::health::messaging_store_lock(&handle);
    let store = slot.as_mut().ok_or_else(super::startup::starting)?;
    if store.is_coordinator() {
        return store.set_successor_for(&ctx.pid, &req.params, &[], &participant);
    }
    let sync = sync.ok_or_else(|| ChatError {
        code: "coordinator_unavailable".into(),
        message: "Successor changes need the coordinator; retry the same request".into(),
    })?;
    drop(slot);
    sync.request(
        &ctx.pid,
        "sync.participant_successor",
        &json!({"participant":participant,"request":req.params}),
    )
}

/// Attach historical participant pointers beside a member's current profile.
pub(crate) fn decorate_member(state: &Arc<Mutex<DaemonState>>, value: &mut Value) {
    let handle = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .messaging
        .clone();
    let slot = super::health::messaging_store_lock(&handle);
    let Some(store) = slot.as_ref() else { return };
    fn decorate(store: &super::Store, row: &mut Value) {
        let pid = row["pid"]
            .as_str()
            .or_else(|| row["main"]["pid"].as_str())
            .map(str::to_owned);
        if let Some(pid) = pid {
            store.decorate_successor(&pid, row, &[]);
            if row["replaced_by"].is_object() && row["pid"].is_string() {
                if row.get("id").is_none() {
                    row["id"] = json!(pid);
                }
                if row.get("name").is_none() {
                    row["name"] = json!(store
                        .names
                        .get(&pid)
                        .map(|n| n.name.as_str())
                        .unwrap_or(&pid));
                }
            }
        }
        if let Some(object) = row.as_object_mut() {
            for key in [
                "member",
                "main",
                "participants",
                "members",
                "reports",
                "assistants",
            ] {
                let Some(child) = object.get_mut(key) else {
                    continue;
                };
                match child {
                    Value::Object(_) => decorate(store, child),
                    Value::Array(rows) => {
                        for row in rows {
                            if row.is_object() {
                                decorate(store, row);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    decorate(store, value);
}
