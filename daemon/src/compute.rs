//! Session-authenticated proxy for the planning API's compute lease service.
use std::sync::{Arc, Mutex};
use serde_json::{Map, Value};
use crate::control::protocol::{Caller, ErrorCode, Request, Response};
use crate::state::DaemonState;

pub fn dispatch(state: &Arc<Mutex<DaemonState>>, req: &Request) -> Response {
    let result = (|| {
        let resources = matches!(req.method.as_str(), "resources.list" | "resources.update" | "compute.schedule");
        match &req.caller {
            Caller::Session(_) => (),
            Caller::Operator(_) if resources => {
                if !crate::control::operator::strong_operator_auth_configured() {
                    return Err((ErrorCode::Unauthorized, "resource Owner calls require configured operator authentication".into()));
                }
                crate::control::operator::require_strong_operator(&req.caller)?;
            },
            _ => return Err((ErrorCode::Unauthorized, "compute leases require a session caller".into())),
        }
        let ctx = crate::items::rpc::Ctx::capture(state, req)?;
        let mut body: Map<String, Value> = req.params.as_object().cloned()
            .ok_or((ErrorCode::InvalidParams, "expected object parameters".into()))?;
        // Always replace the untrusted parameter with the daemon's identity.
        body.insert("actor".into(), ctx.actor());
        let path = match req.method.as_str() {
            "compute.request" => "/compute/request",
            "compute.extend" => "/compute/extend",
            "compute.release" => "/compute/release",
            "compute.status" => "/compute/status",
            "compute.clear_quarantine" => "/compute/clear-quarantine",
            "resources.list" => "/resources/list",
            "resources.update" => "/resources/update",
            "compute.schedule" => "/resources/schedule",
            _ => return Err((ErrorCode::UnknownMethod, "unknown compute method".into())),
        };
        let value = ctx.api.post(path, &Value::Object(body))?;
        // Protect the control framing even against an older or broken API.
        if req.method == "compute.status" && serde_json::to_vec(&value)
            .map_err(|e| (ErrorCode::Internal, e.to_string()))?.len() > 1024 * 1024 {
            return Err((ErrorCode::Internal,
                "compute_status exceeds 1 MiB; request a specific lease_id or a smaller history limit".into()));
        }
        Ok(value)
    })();
    match result {
        Ok(value) => Response::ok(req.id.clone(), value),
        Err((code, message)) => Response::err(req.id.clone(), code, message),
    }
}
