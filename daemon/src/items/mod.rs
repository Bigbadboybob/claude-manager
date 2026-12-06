//! Work items and boards (doc/items-board.md).
//!
//! Items live in the planning API on cm-manager. Agents reach them only
//! through their own daemon, which knows who is calling: it resolves the
//! caller's messaging participant id, task and board, resolves holder names,
//! checks editing rights, stamps the `actor`, and forwards.

pub mod api;
pub mod chat;
pub mod gate;
pub mod grants;
pub mod heartbeat;
pub mod held;
pub mod org;
pub mod discovery;
pub mod roster;
pub mod session_scope;
pub mod task_object_scope;
pub mod task_object_audit;
pub mod rpc;
pub(crate) mod s4_attribution;

/// Start the items background work (the holder-state heartbeat and the
/// gate-receipt refresh, doc/gate-receipts.md §8).
pub fn start(state: &std::sync::Arc<std::sync::Mutex<crate::state::DaemonState>>) {
    heartbeat::start(state);
    session_scope::start(state);
    gate::start_refresh(state);
}
