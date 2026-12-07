//! The API -> coordinator bridge, called only with an authenticated API reply.
use crate::state::DaemonState;
use serde_json::Value;
use std::sync::{Arc, Mutex};

pub(crate) fn heartbeat_facts(state: &Arc<Mutex<DaemonState>>) -> Vec<Value> {
    let handle = state.lock().unwrap_or_else(|p| p.into_inner()).messaging.clone();
    let mut slot = handle.lock().unwrap_or_else(|p| p.into_inner());
    let Some(store) = slot.as_mut() else { return Vec::new(); };
    store.continuity_resource_facts().unwrap_or_else(|error| {
        eprintln!("cm messaging: member resource facts: {error}");
        Vec::new()
    })
}

pub(crate) fn absorb_api_reply(state: &Arc<Mutex<DaemonState>>, reply: &Value) {
    let Some(projection) = reply["org"].get("member_continuity") else { return; };
    let handle = state.lock().unwrap_or_else(|p| p.into_inner()).messaging.clone();
    // No API call, state lock or per-UID lock is held while entering Store.
    let mut slot = handle.lock().unwrap_or_else(|p| p.into_inner());
    let Some(store) = slot.as_mut().filter(|s| s.is_coordinator()) else { return; };
    if let Err(error) = store.publish_member_routes(projection) {
        eprintln!("cm messaging: API member routes: {error}");
    }
}
