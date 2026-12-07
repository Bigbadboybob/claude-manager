//! CM maintenance notice: the operator says "a deploy/restart is in
//! progress" so agents don't read a chat-sync drop as their own failure.
//!
//! `daemon.maintenance` (operator-only) sets or clears the notice on one
//! host. It lands in `<cm root>/maintenance.json`, which survives the brain
//! restart it announces. On the messaging hub the same RPC also publishes a
//! replicated `cm.maintenance` event, which every replica reduces into
//! `messages/main/MAINTENANCE.json`: the hub is the source of truth, and a
//! replica that then loses the hub keeps the last notice it saw. Operator
//! exposure uses the newer record; agent explanations use the local record
//! for local startup and the hub projection for a failed hub link.
//!
//! A notice expires on its own [`GRACE_S`] after `expect_until`, so a
//! forgotten clear can't stick. Without a notice, a replica whose hub link is
//! down with a hub-restart-shaped error (or whose messaging is still
//! starting) reports a generic "hub restarting or unreachable" line instead,
//! never claiming a deploy.
//!
//! Agents see the line only when local messaging is starting or the hub
//! link has failed. Planned restarts set it automatically; setting a notice
//! never broadcasts or wakes agents.
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// How long past `expect_until` a notice stays before it expires on its own.
pub const GRACE_S: i64 = 15 * 60;
/// `expect_until` when the operator gives none.
pub const DEFAULT_EXPECT_S: i64 = 15 * 60;
/// The latest accepted `expect_until`, from now: a longer window is refused
/// (a deploy notice is not a status page).
pub const MAX_EXPECT_S: i64 = 4 * 3600;
/// Local messaging still not open after this long is a local failure, not a
/// restart in progress.
pub const STARTING_TOO_LONG_S: u64 = 10 * 60;
/// Longest accepted reason, in characters.
pub const REASON_MAX_CHARS: usize = 120;
/// The replicated messaging event carrying a hub notice.
pub const EVENT_TYPE: &str = "cm.maintenance";
/// Retained for legacy notification helpers; automatic notices never wake.
pub const RECENT_CHAT_S: i64 = 3600;
/// Must appear in the notification text (delivery is confirmed by finding
/// it in the agent's transcript).
pub const MARKER: &str = "[cm-maintenance]";

const SAVED: &str = "sends are saved locally and will replicate automatically, so don't resend. Cross-host reads may be stale.";

pub fn local_path(cm_root: &Path) -> PathBuf {
    cm_root.join("maintenance.json")
}

/// Where a replica projects the hub's notice.
pub fn projection_path(cm_root: &Path) -> PathBuf {
    cm_root.join("messages/main/MAINTENANCE.json")
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse(v: &Value) -> Option<DateTime<Utc>> {
    v.as_str()
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Utc))
}

fn read(path: &Path) -> Value {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .unwrap_or(Value::Null)
}

fn write(path: &Path, record: &Value) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::state::write_json_atomic(path, &record.to_string(), true)
}

/// Whether `record` is a notice still in force at `now`.
pub fn in_force(record: &Value, now: DateTime<Utc>) -> bool {
    record["active"] == true
        && parse(&record["started_at"]).is_some_and(|started| started <= now)
        && parse(&record["expect_until"])
            .is_some_and(|until| now <= until + chrono::Duration::seconds(GRACE_S))
}

/// The newer of two records by `changed_at` (Null loses).
fn newer(a: Value, b: Value) -> Value {
    match (parse(&a["changed_at"]), parse(&b["changed_at"])) {
        (Some(x), Some(y)) if y > x => b,
        (Some(_), _) => a,
        (None, Some(_)) => b,
        (None, None) => Value::Null,
    }
}

/// The record that decides this host's notice: the newer of the local one
/// and the hub's projection.
pub fn record(cm_root: &Path) -> Value {
    newer(read(&local_path(cm_root)), read(&projection_path(cm_root)))
}

/// The notice in force at `now`, if any.
pub fn current(cm_root: &Path, now: DateTime<Utc>) -> Option<Value> {
    Some(record(cm_root)).filter(|r| in_force(r, now))
}

/// [`current`] at the wall clock (for callers without chrono).
pub fn current_now(cm_root: &Path) -> Option<Value> {
    current(cm_root, Utc::now())
}

/// Validate set params and build the active record. Re-setting while a
/// notice is in force keeps its id (and `started_at` unless given), so
/// agents are told once per maintenance window.
pub fn build_set(p: &Value, existing: &Value, now: DateTime<Utc>) -> Result<Value, String> {
    let reason = p["reason"]
        .as_str()
        .unwrap_or("CM redeploy")
        .trim()
        .to_owned();
    if reason.is_empty()
        || reason.chars().count() > REASON_MAX_CHARS
        || reason.chars().any(char::is_control)
    {
        return Err(format!(
            "reason must be one line of 1–{REASON_MAX_CHARS} characters"
        ));
    }
    let time = |key: &str| -> Result<Option<DateTime<Utc>>, String> {
        match &p[key] {
            Value::Null => Ok(None),
            v => parse(v)
                .map(Some)
                .ok_or_else(|| format!("{key} must be an RFC 3339 time")),
        }
    };
    let ongoing = in_force(existing, now);
    let started_at = time("started_at")?
        .or_else(|| ongoing.then(|| parse(&existing["started_at"])).flatten())
        .unwrap_or(now);
    let expect_until =
        time("expect_until")?.unwrap_or_else(|| now + chrono::Duration::seconds(DEFAULT_EXPECT_S));
    if expect_until <= started_at {
        return Err("expect_until must be after started_at".into());
    }
    if expect_until > now + chrono::Duration::seconds(MAX_EXPECT_S) {
        return Err(format!(
            "expect_until is at most 4 hours from now (latest {}); set the notice again to extend it",
            rfc3339(now + chrono::Duration::seconds(MAX_EXPECT_S))
        ));
    }
    let id = match existing["id"].as_str() {
        Some(id) if ongoing => id.to_owned(),
        _ => uuid::Uuid::new_v4().to_string(),
    };
    Ok(json!({
        "id": id,
        "active": true,
        "reason": reason,
        "started_at": rfc3339(started_at),
        "expect_until": rfc3339(expect_until),
        "changed_at": rfc3339(now),
    }))
}

pub fn build_clear(existing: &Value, now: DateTime<Utc>) -> Value {
    // Differentiate a same-second set/clear in the system event request key.
    json!({"id": existing["id"], "active": false, "changed_at": now.to_rfc3339_opts(SecondsFormat::Nanos, true)})
}

/// `{action: "get" | "set" | "clear", reason?, started_at?, expect_until?}`
/// on this host's local record. Returns `(response, newly_set)`:
/// `newly_set` is the record when a set opened a new notice id.
pub fn apply_local(
    cm_root: &Path,
    p: &Value,
    now: DateTime<Utc>,
) -> Result<(Value, Option<Value>), String> {
    let existing = record(cm_root);
    match p["action"].as_str().unwrap_or("get") {
        "get" => Ok((exposure(cm_root, now), None)),
        "set" => {
            let rec = build_set(p, &existing, now)?;
            write(&local_path(cm_root), &rec)
                .map_err(|e| format!("write maintenance notice: {e}"))?;
            let fresh = !(in_force(&existing, now) && existing["id"] == rec["id"]);
            Ok((exposure(cm_root, now), fresh.then_some(rec)))
        }
        "clear" => {
            write(&local_path(cm_root), &build_clear(&existing, now))
                .map_err(|e| format!("write maintenance notice: {e}"))?;
            Ok((exposure(cm_root, now), None))
        }
        _ => Err("action must be get, set or clear".into()),
    }
}

/// [`apply_local`] at the wall clock.
pub fn apply_local_now(cm_root: &Path, p: &Value) -> Result<(Value, Option<Value>), String> {
    apply_local(cm_root, p, Utc::now())
}

/// Reduce a replicated hub notice into the projection.
pub fn project(cm_root: &Path, data: &Value) -> std::io::Result<()> {
    write(&projection_path(cm_root), data)
}

/// The operator-facing state: `{active, notice?, message?}`.
pub fn exposure(cm_root: &Path, now: DateTime<Utc>) -> Value {
    match current(cm_root, now) {
        Some(n) => json!({"active": true, "notice": n, "message": describe(&n, now)}),
        None => json!({"active": false}),
    }
}

fn hhmm(t: Option<DateTime<Utc>>) -> String {
    t.map_or_else(|| "?".into(), |t| t.format("%H:%MZ").to_string())
}

/// `<reason> in progress since 16:26Z (expected until ~16:35Z)`.
fn headline(notice: &Value, now: DateTime<Utc>) -> String {
    let reason = notice["reason"].as_str().unwrap_or("CM redeploy");
    let until = parse(&notice["expect_until"]);
    let over = if until.is_some_and(|u| now > u) {
        ", running over"
    } else {
        ""
    };
    format!(
        "{reason} in progress since {} (expected until ~{}{over})",
        hhmm(parse(&notice["started_at"])),
        hhmm(until),
    )
}

/// The one line agents read for an active notice while local messaging is
/// open (sends are accepted and queue for the hub).
pub fn describe(notice: &Value, now: DateTime<Utc>) -> String {
    format!("{}: {SAVED}", headline(notice, now))
}

/// A replica's line when its hub link is down and no notice says why. Only
/// a replica says this: the hub is never "unreachable" from itself.
pub fn hub_unreachable() -> String {
    format!("CM messaging hub is restarting or unreachable: {SAVED}")
}

const STARTING: &str = "CM messaging on this host is still starting, likely during a CM restart. Nothing was sent; retry the same request (same request_id) in about 30 seconds.";

/// What `messaging_starting` reads as to an agent: sends are refused, not
/// queued.
pub fn messaging_starting() -> String {
    STARTING.into()
}

/// Local messaging starting, under an active notice: the notice's headline
/// with the starting wording (nothing was sent), never "sends are saved".
pub fn messaging_starting_during(notice: &Value, now: DateTime<Utc>) -> String {
    format!(
        "{}: CM messaging on this host is still starting. Nothing was sent; retry the same request (same request_id) in about 30 seconds.",
        headline(notice, now)
    )
}

/// Local messaging still not open after [`STARTING_TOO_LONG_S`]: a local
/// problem (e.g. a store that cannot open), not the hub.
pub fn messaging_failed_to_start() -> String {
    "CM messaging on this host failed to start (still not open after 10 minutes), so nothing can be sent from here; this is a local problem, not the hub. Tell Swarm-Coord.".into()
}

/// Whether a replica's last sync error looks like the hub restarting.
pub fn hub_restart_signature(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    // Transport-level only: a bare "eof" would also match a payload's
    // "EOF while parsing" (a bad record, not a restart).
    [
        "failed to fill whole buffer",
        "unexpected end of file",
        "unexpected end of stream",
        "broken pipe",
        "connection reset",
        "connection refused",
        "coordinator_unavailable",
    ]
    .iter()
    .any(|s| e.contains(s))
}

/// The `maintenance` field for agent-facing responses, or None. `sync` is
/// the messaging sync status object (`{enabled, connected, role, error}`),
/// Null when unknown.
pub fn field(cm_root: &Path, sync: &Value, now: DateTime<Utc>) -> Option<String> {
    let replica_down = sync["enabled"] == true
        && sync["role"] == "replica"
        && sync["connected"] == false
        && sync
            .get("diagnostic_error")
            .unwrap_or(&sync["error"])
            .as_str()
            .is_some_and(hub_restart_signature);
    if !replica_down {
        return None;
    }
    Some(match hub_notice(cm_root, now) {
        Some(n) => format!(
            "CM messaging hub restarting for deploy — {}",
            describe(&n, now)
        ),
        None => hub_unreachable(),
    })
}

/// Only the authenticated hub projection can establish the cause of a
/// failed hub link. A local replica deploy notice is not hub evidence.
pub fn hub_notice(cm_root: &Path, now: DateTime<Utc>) -> Option<Value> {
    let n = read(&projection_path(cm_root));
    in_force(&n, now).then_some(n)
}

/// Add an explanation to a failed sync snapshot, retaining its diagnostic.
/// Payload/storage corruption is not treated as a restart.
pub fn explain_sync(cm_root: &Path, sync: &mut Value, now: DateTime<Utc>) {
    if let Some(message) = field(cm_root, sync, now) {
        let notice = hub_notice(cm_root, now);
        sync["diagnostic_error"] = sync["error"].clone();
        sync["error"] = json!(if notice.is_some() {
            "hub_restarting_for_deploy"
        } else {
            "hub_unreachable"
        });
        sync["notice"] = json!({"message":message,"retry_after_seconds":30,"deploy":notice});
    }
}

/// A refusal is a retry notice only with evidence of a planned restart.
/// This is not an accepted send or a durable queue receipt.
pub fn retry_result(
    cm_root: &Path,
    method: &str,
    code: &str,
    params: &Value,
    now: DateTime<Utc>,
) -> Option<Value> {
    let (notice, unknown) = match code {
        "messaging_starting" | "draining" => (current_local(cm_root, now)?, false),
        "coordinator_unavailable" => (hub_notice(cm_root, now)?, false),
        "outcome_unknown" => (hub_notice(cm_root, now)?, true),
        _ => return None,
    };
    if code == "messaging_starting"
        && parse(&notice["started_at"]).is_some_and(|started| now > started + chrono::Duration::seconds(STARTING_TOO_LONG_S as i64))
    {
        return None; // Preserve the existing failed-to-start diagnostic.
    }
    let guidance = if unknown {
        "The outcome is unknown; retry the identical request with the same request_id on the same daemon."
    } else if method == "messaging.send" {
        "Nothing was sent; retry the identical request with the same request_id on the same daemon."
    } else {
        "This operation is temporarily unavailable; retry the identical request on the same daemon."
    };
    let mut out = json!({
        "status":"temporarily_unavailable","retryable":true,"retry_after_seconds":30,
        "operation_status":if unknown { "unknown" } else { "not_started" },
        "message":format!("{}: {guidance} Retry in about 30 seconds.", headline(&notice, now)),
        "notice":notice,
    });
    if let Some(id) = params.get("request_id") {
        out["request_id"] = id.clone();
    }
    if method == "messaging.send" {
        out["delivery_status"] = json!(if unknown { "unknown" } else { "not_sent" });
    }
    Some(out)
}

/// The one-time notification text for a new notice.
pub fn announcement(notice: &Value, now: DateTime<Utc>) -> String {
    format!("{MARKER} {} This is informational; continue your task.", describe(notice, now))
}

/// The notification id for a notice: one per notice per session.
pub fn notification_id(notice: &Value) -> String {
    format!("cm-maintenance-{}", notice["id"].as_str().unwrap_or(""))
}

/// Tell each of `targets` once about `notice`. Returns how many were
/// queued (already-queued ones count; publish is idempotent per id).
pub fn announce(cm_root: &Path, notice: &Value, targets: &[String], now: DateTime<Utc>) -> usize {
    let text = announcement(notice, now);
    let id = notification_id(notice);
    targets
        .iter()
        .filter(|uid| match crate::notifications::get(cm_root, uid, &id) {
            Ok(Some(_)) => false,
            _ => match crate::notifications::publish(cm_root, uid, &id, "cm", &text, MARKER) {
                Ok(_) => true,
                Err(e) => {
                    eprintln!("cm maintenance: notify {uid}: {e}");
                    false
                }
            },
        })
        .count()
}

/// This host's own record (not the hub's projection).
pub fn local_record(cm_root: &Path) -> Value {
    read(&local_path(cm_root))
}

pub fn current_local(cm_root: &Path, now: DateTime<Utc>) -> Option<Value> {
    let n = local_record(cm_root);
    in_force(&n, now).then_some(n)
}

fn brain_instance() -> &'static str {
    static INSTANCE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    INSTANCE.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// A planned restart owns its notice. Drop clears it on any abort; exec/exit
/// preserves it for the next brain. No daemon/store locks overlap here.
pub struct DeployGuard {
    state: State,
    id: Value,
}

fn publish_record(state: &State, record: &Value) {
    let handle = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .messaging
        .clone();
    // Best effort: notification metadata must not extend a restart behind
    // a busy store. A missed hub notice means "unreachable", never a guess.
    if let Ok(mut slot) = handle.try_lock() {
        if let Some(store) = slot.as_mut() {
            if let Err(e) = store.publish_maintenance(record) {
                eprintln!("cm-daemon: deploy notice replication: {e}");
            }
        }
    };
}

pub fn begin_deploy(state: &State) -> std::io::Result<DeployGuard> {
    let (root, handle) = {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        (s.messaging_root.clone(), s.messaging.clone())
    };
    let scope = match handle.try_lock() {
        Ok(slot) => slot.as_ref().map(|s| {
            if !s.sync_enabled() {
                "standalone"
            } else if s.is_coordinator() {
                "hub"
            } else {
                "replica"
            }
        }),
        Err(_) => None,
    }
    .or_else(|| {
        let config = crate::messaging::sync::Config::load(&root).ok().flatten()?;
        if !config.configured {
            return Some("standalone");
        }
        let id = std::fs::read_to_string(root.join("daemon-id")).ok()?;
        Some(if id.trim() == config.coordinator_id { "hub" } else { "replica" })
    })
    .unwrap_or("local");
    let now = Utc::now();
    let n = json!({
        "id":uuid::Uuid::new_v4().to_string(),"active":true,
        "automatic":true,"kind":"brain_restart","scope":scope,
        "socket_path":crate::default_socket_path(),
        "brain_instance":brain_instance(),"reason":"CM restart for deploy",
        "started_at":rfc3339(now),"changed_at":now.to_rfc3339_opts(SecondsFormat::Nanos, true),
        "expect_until":rfc3339(now + chrono::Duration::seconds(180)),
    });
    write(&local_path(&root), &n)?;
    publish_record(state, &n);
    Ok(DeployGuard {
        state: state.clone(),
        id: n["id"].clone(),
    })
}

fn clear_deploy(state: &State, id: &Value) {
    let root = state
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .messaging_root
        .clone();
    let n = local_record(&root);
    if n["automatic"] != true || n["active"] != true || &n["id"] != id {
        return;
    }
    let clear = build_clear(&n, Utc::now());
    match write(&local_path(&root), &clear) {
        Ok(()) => publish_record(state, &clear),
        Err(e) => eprintln!("cm-daemon: deploy notice clear: {e}"),
    }
}

impl Drop for DeployGuard {
    fn drop(&mut self) {
        clear_deploy(&self.state, &self.id);
    }
}

/// Called after messaging and registry restoration. An opener finishing in
/// the retiring brain must not clear the restart it is about to perform.
pub fn messaging_ready(state: &State) {
    let (root, handle, restored) = {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        (s.messaging_root.clone(), s.messaging.clone(), s.messaging_registry_restored)
    };
    if !restored || !handle.try_lock().is_ok_and(|s| s.as_ref().is_some_and(|s| s.degraded.is_none())) {
        return;
    }
    let n = local_record(&root);
    if n["brain_instance"]
        .as_str()
        .is_some_and(|owner| owner != brain_instance())
    {
        clear_deploy(state, &n["id"]);
    }
}

type State = std::sync::Arc<std::sync::Mutex<crate::state::DaemonState>>;

/// Where local messaging stands, for [`field_at`].
#[derive(Clone, Debug, PartialEq)]
pub enum Local {
    /// The store is open; its sync status (`Store::sync_status`).
    Open(Value),
    /// The opener has run for this long without opening the store.
    Starting(std::time::Duration),
    /// The store is busy (never waited on) or messaging was never started.
    Unknown,
}

/// The `maintenance` field given where local messaging stands:
/// - starting: nothing was sent, retry (under a notice's headline when one
///   is in force); after [`STARTING_TOO_LONG_S`], a local failure;
/// - open: a contextual line only when the replica's hub link has failed;
/// - unknown: stay quiet.
pub fn field_at(cm_root: &Path, local: &Local, now: DateTime<Utc>) -> Option<String> {
    match local {
        Local::Starting(age) if age.as_secs() > STARTING_TOO_LONG_S => {
            Some(messaging_failed_to_start())
        }
        Local::Starting(_) => Some(match &current_local(cm_root, now) {
            Some(n) => messaging_starting_during(n, now),
            None => messaging_starting(),
        }),
        Local::Open(sync) => field(cm_root, sync, now),
        Local::Unknown => None,
    }
}

/// [`field_at`] for this daemon right now. Takes the daemon lock, then
/// (without waiting) the store slot, never both at once.
pub fn field_for(state: &State) -> Option<String> {
    let (root, handle, opening_since) = {
        let s = state.lock().unwrap_or_else(|p| p.into_inner());
        (
            s.messaging_root.clone(),
            s.messaging.clone(),
            s.messaging_opening_since,
        )
    };
    // Never wait on a busy store (ping must stay quick).
    let status = |slot: &Option<crate::messaging::Store>| match slot.as_ref() {
        Some(store) => Local::Open(store.sync_status()),
        // No store yet: "starting" only once the opener runs (a daemon that
        // never starts messaging, e.g. in tests, says nothing about it).
        None => opening_since.map_or(Local::Unknown, |t| Local::Starting(t.elapsed())),
    };
    let local = match handle.try_lock() {
        Ok(slot) => status(&slot),
        Err(std::sync::TryLockError::Poisoned(p)) => status(&p.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => Local::Unknown,
    };
    field_at(&root, &local, Utc::now())
}

/// Note that `uid` just used chat.
pub fn stamp_chat(state: &State, uid: &str) {
    let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
    s.last_chat_at.insert(uid.to_owned(), std::time::Instant::now());
    // Keep it bounded between notices: only registry sessions matter.
    if s.last_chat_at.len() > 2 * s.sessions.len() + 64 {
        prune_chat(&mut s);
    }
}

/// Whether a session in this engine state should be told now: only one in
/// the middle of a turn. Idle, waiting and reported agents are not woken;
/// they see the `maintenance` field on their next chat call.
pub fn wakeable(state: crate::agent_state::State, reported: bool) -> bool {
    use crate::agent_state::State as S;
    !reported && matches!(state, S::Working | S::WorkingBackground)
}

/// Live agent sessions mid-turn that used chat within [`RECENT_CHAT_S`].
/// Also drops `last_chat_at` entries for sessions no longer registered.
pub fn announce_targets(state: &State) -> Vec<String> {
    let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
    prune_chat(&mut s);
    let window = std::time::Duration::from_secs(RECENT_CHAT_S as u64);
    let mut out: Vec<String> = s
        .sessions
        .iter()
        .filter(|(uid, sess)| {
            matches!(sess.session_type.as_str(), "claude-code" | "claude" | "codex")
                && s.last_chat_at.get(*uid).is_some_and(|t| t.elapsed() <= window)
                && wakeable(crate::agent_state::current(sess).state, sess.reported_done().is_some())
        })
        .map(|(uid, _)| uid.clone())
        .collect();
    out.sort();
    out
}

/// Forget chat use of sessions no longer in the registry.
pub fn prune_chat(s: &mut crate::state::DaemonState) {
    let live: std::collections::HashSet<String> = s.sessions.keys().cloned().collect();
    s.last_chat_at.retain(|uid, _| live.contains(uid));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_working_antigravity_receives_maintenance_notice() {
        let mut st = crate::state::DaemonState::default();
        for engine in ["antigravity", "codex", "bash"] {
            let mut params = crate::session::SpawnParams::new(engine, "fixture", "/bin/sleep");
            params.args = vec!["60".into()];
            params.session_type = engine.into();
            let session = crate::session::DaemonSession::spawn(params).unwrap();
            session.agent_state.lock().unwrap().apply_agy_prompt(crate::agent_state::unix_now()).unwrap();
            st.sessions.insert(engine.into(), session);
            st.last_chat_at.insert(engine.into(), std::time::Instant::now());
        }
        let state = std::sync::Arc::new(std::sync::Mutex::new(st));
        let targets = announce_targets(&state);
        for session in state.lock().unwrap().sessions.values_mut() { let _ = session.kill(); }
        assert_eq!(targets, ["antigravity", "codex"]);
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn a_notice_persists_on_disk_and_reads_back_after_a_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let now = at("2026-10-23T16:26:00Z");
        let (resp, fresh) = apply_local(
            tmp.path(),
            &json!({"action":"set","reason":"CM redeploy","expect_until":"2026-10-23T16:35:00Z"}),
            now,
        )
        .unwrap();
        assert_eq!(resp["active"], true);
        let fresh = fresh.expect("a new notice");
        // A "restart": nothing in memory, the file alone answers.
        let n = current(tmp.path(), at("2026-10-23T16:30:00Z")).expect("still in force");
        assert_eq!(n["id"], fresh["id"]);
        assert_eq!(
            describe(&n, at("2026-10-23T16:30:00Z")),
            "CM redeploy in progress since 16:26Z (expected until ~16:35Z): sends are saved locally and will replicate automatically, so don't resend. Cross-host reads may be stale."
        );
        // Re-setting while active extends it under the same id: no new announcement.
        let (_, again) = apply_local(
            tmp.path(),
            &json!({"action":"set","expect_until":"2026-10-23T16:45:00Z"}),
            at("2026-10-23T16:31:00Z"),
        )
        .unwrap();
        assert!(again.is_none());
        let n = current(tmp.path(), at("2026-10-23T16:31:00Z")).unwrap();
        assert_eq!((n["id"].clone(), n["started_at"].as_str()), (fresh["id"].clone(), Some("2026-10-23T16:26:00Z")));
        // Clear.
        apply_local(tmp.path(), &json!({"action":"clear"}), at("2026-10-23T16:33:00Z")).unwrap();
        assert!(current(tmp.path(), at("2026-10-23T16:33:00Z")).is_none());
        assert_eq!(exposure(tmp.path(), at("2026-10-23T16:33:00Z"))["active"], false);
        // Bad input.
        for bad in [json!({"action":"set","reason":""}), json!({"action":"set","expect_until":"soon"}),
                    json!({"action":"set","started_at":"2026-10-23T17:00:00Z","expect_until":"2026-10-23T16:00:00Z"}),
                    json!({"action":"pause"})] {
            assert!(apply_local(tmp.path(), &bad, now).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_forgotten_notice_expires_after_the_grace_period() {
        let tmp = tempfile::tempdir().unwrap();
        apply_local(tmp.path(), &json!({"action":"set","expect_until":"2026-10-23T16:35:00Z"}), at("2026-10-23T16:26:00Z")).unwrap();
        let over = at("2026-10-23T16:40:00Z");
        assert!(describe(&current(tmp.path(), over).unwrap(), over).contains("running over"));
        assert!(current(tmp.path(), at("2026-10-23T16:50:00Z")).is_some(), "inside the grace period");
        assert!(current(tmp.path(), at("2026-10-23T16:50:01Z")).is_none(), "expired");
        // A later set after expiry opens a new notice (and announces again).
        let (_, fresh) = apply_local(tmp.path(), &json!({"action":"set"}), at("2026-10-23T18:00:00Z")).unwrap();
        assert!(fresh.is_some());
    }

    #[test]
    fn the_newer_of_the_hub_projection_and_the_local_record_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let hub = json!({"id":"h","active":true,"reason":"CM redeploy","started_at":"2026-10-23T16:26:00Z",
                         "expect_until":"2026-10-23T16:35:00Z","changed_at":"2026-10-23T16:26:00Z"});
        project(tmp.path(), &hub).unwrap();
        let now = at("2026-10-23T16:28:00Z");
        assert_eq!(current(tmp.path(), now).unwrap()["id"], "h", "a replica shows the hub's notice");
        // A local clear after it wins; a newer hub set wins back.
        apply_local(tmp.path(), &json!({"action":"clear"}), at("2026-10-23T16:29:00Z")).unwrap();
        assert!(current(tmp.path(), at("2026-10-23T16:29:30Z")).is_none());
        let mut later = hub.clone();
        later["changed_at"] = json!("2026-10-23T16:30:00Z");
        project(tmp.path(), &later).unwrap();
        assert!(current(tmp.path(), at("2026-10-23T16:31:00Z")).is_some());
    }

    #[test]
    fn the_field_shows_a_notice_or_a_generic_hub_line_but_never_claims_a_deploy_without_one() {
        let tmp = tempfile::tempdir().unwrap();
        let now = at("2026-10-23T16:28:00Z");
        let down =
            |err: &str| json!({"enabled":true,"role":"replica","connected":false,"error":err});
        assert_eq!(field(tmp.path(), &Value::Null, now), None);
        for err in [
            "storage_error: failed to fill whole buffer",
            "storage_error: Broken pipe (os error 32)",
            "storage_error: Connection reset by peer (os error 104)",
            "unexpected end of file",
            "coordinator_unavailable: hub gone",
        ] {
            let f = field(tmp.path(), &down(err), now).unwrap();
            assert!(
                f.starts_with("CM messaging hub is restarting or unreachable")
                    && !f.contains("redeploy"),
                "{f}"
            );
        }
        assert_eq!(field(tmp.path(), &down("enrollment revoked"), now), None);
        // Review 2026-10-23: a payload's EOF is a bad record, not a restart.
        assert_eq!(
            field(
                tmp.path(),
                &down("storage_error: EOF while parsing a value at line 1 column 0"),
                now
            ),
            None
        );
        assert_eq!(
            field(
                tmp.path(),
                &down("invalid_record: unexpected eof in frame body"),
                now
            ),
            None
        );
        assert_eq!(
            field(
                tmp.path(),
                &json!({"enabled":true,"role":"replica","connected":true,"error":"eof"}),
                now
            ),
            None
        );
        assert_eq!(
            field(
                tmp.path(),
                &json!({"enabled":true,"role":"coordinator","connected":false,"error":"eof"}),
                now
            ),
            None
        );
        apply_local(
            tmp.path(),
            &json!({"action":"set","reason":"CM redeploy"}),
            now,
        )
        .unwrap();
        assert_eq!(
            field(tmp.path(), &Value::Null, now),
            None,
            "healthy calls stay quiet"
        );
        assert!(
            field(tmp.path(), &down("Broken pipe"), now)
                .unwrap()
                .contains("unreachable"),
            "a local notice is not hub evidence"
        );
        project(tmp.path(), &local_record(tmp.path())).unwrap();
        assert!(field(tmp.path(), &down("Broken pipe"), now)
            .unwrap()
            .contains("hub restarting for deploy"));
        assert!(
            field(tmp.path(), &down("storage_error: corrupt payload"), now).is_none(),
            "even under a deploy, corruption stays an error"
        );
    }

    /// Review 2026-10-23: expect_until is capped at now + 4 h.
    #[test]
    fn expect_until_is_capped_at_four_hours() {
        let tmp = tempfile::tempdir().unwrap();
        let now = at("2026-10-23T16:00:00Z");
        assert!(apply_local(tmp.path(), &json!({"action":"set","expect_until":"2026-10-23T20:00:00Z"}), now).is_ok());
        let e = apply_local(tmp.path(), &json!({"action":"set","expect_until":"2026-10-23T20:00:01Z"}), now).unwrap_err();
        assert!(e.contains("at most 4 hours") && e.contains("2026-10-23T20:00:00Z"), "{e}");
    }

    /// Review 2026-10-23: local messaging starting says nothing was sent
    /// (never "sends are saved"), turns into a local failure after 10 min,
    /// and the hub never calls itself unreachable.
    #[test]
    fn starting_open_and_failed_local_messaging_read_differently() {
        let tmp = tempfile::tempdir().unwrap();
        let now = at("2026-10-23T16:28:00Z");
        let mins = |m: u64| std::time::Duration::from_secs(m * 60);
        let starting = field_at(tmp.path(), &Local::Starting(mins(1)), now).unwrap();
        assert!(
            starting.contains("still starting")
                && starting.contains("Nothing was sent")
                && !starting.contains("saved"),
            "{starting}"
        );
        let failed = field_at(tmp.path(), &Local::Starting(mins(11)), now).unwrap();
        assert!(
            failed.contains("failed to start")
                && failed.contains("Tell Swarm-Coord")
                && !failed.contains("hub is"),
            "{failed}"
        );
        assert_eq!(field_at(tmp.path(), &Local::Unknown, now), None);
        let hub_down = json!({"enabled":true,"role":"coordinator","connected":false,"error":"storage_error: Broken pipe"});
        assert_eq!(
            field_at(tmp.path(), &Local::Open(hub_down), now),
            None,
            "the hub never says hub unreachable"
        );
        // Under a notice: its headline, still with the starting wording.
        apply_local(
            tmp.path(),
            &json!({"action":"set","reason":"CM redeploy"}),
            now,
        )
        .unwrap();
        let during = field_at(tmp.path(), &Local::Starting(mins(1)), now).unwrap();
        assert!(
            during.starts_with("CM redeploy in progress since 16:28Z")
                && during.contains("Nothing was sent")
                && !during.contains("saved"),
            "{during}"
        );
        assert!(
            field_at(tmp.path(), &Local::Open(json!({})), now).is_none(),
            "a healthy call stays quiet"
        );
        assert!(
            field_at(tmp.path(), &Local::Starting(mins(11)), now)
                .unwrap()
                .contains("failed to start"),
            "a stuck store outranks the notice"
        );
    }

    /// Review 2026-10-23: only sessions mid-turn are woken.
    #[test]
    fn only_working_sessions_are_woken() {
        use crate::agent_state::State as S;
        assert!(wakeable(S::Working, false) && wakeable(S::WorkingBackground, false));
        for st in [S::Idle, S::WaitingOnHuman, S::Errored, S::Starting, S::Exited, S::Unknown] {
            assert!(!wakeable(st, false), "{st:?}");
        }
        assert!(!wakeable(S::Working, true), "a reported session is not woken");
    }

    #[test]
    fn each_session_is_told_once_per_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let now = at("2026-10-23T16:28:00Z");
        let (_, n) = apply_local(tmp.path(), &json!({"action":"set"}), now).unwrap();
        let n = n.unwrap();
        let targets = vec!["ts-a".to_string(), "ts-b".to_string()];
        assert_eq!(announce(tmp.path(), &n, &targets, now), 2);
        assert_eq!(announce(tmp.path(), &n, &targets, at("2026-10-23T16:29:00Z")), 0, "already told");
        let queued = crate::notifications::get(tmp.path(), "ts-a", &notification_id(&n)).unwrap().unwrap();
        assert!(queued["text"].as_str().unwrap().starts_with(MARKER));
    }

    fn test_state(root: &Path) -> State {
        let mut s = crate::state::DaemonState::default();
        s.messaging_root = root.into();
        s.messaging_registry_restored = true;
        *s.messaging.lock().unwrap() = Some(crate::messaging::Store::open(root).unwrap());
        std::sync::Arc::new(std::sync::Mutex::new(s))
    }

    #[test]
    fn planned_restart_marker_survives_until_successor_ready_and_abort_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        let guard = begin_deploy(&state).unwrap();
        let mut n = current_local(tmp.path(), Utc::now()).unwrap();
        assert_eq!(n["kind"], "brain_restart");
        assert_eq!(
            parse(&n["expect_until"]).unwrap() - parse(&n["started_at"]).unwrap(),
            chrono::Duration::seconds(180)
        );
        messaging_ready(&state);
        assert!(
            current_local(tmp.path(), Utc::now()).is_some(),
            "old opener cannot clear its pending restart"
        );
        // Simulate loading the file in a successor brain, without a restart.
        n["brain_instance"] = json!("retired-brain");
        write(&local_path(tmp.path()), &n).unwrap();
        state.lock().unwrap().messaging_registry_restored = false;
        messaging_ready(&state);
        assert!(current_local(tmp.path(), Utc::now()).is_some(), "registry restoration is required");
        state.lock().unwrap().messaging_registry_restored = true;
        let handle = state.lock().unwrap().messaging.clone();
        handle.lock().unwrap().as_mut().unwrap().degraded = Some("bad journal".into());
        messaging_ready(&state);
        assert!(current_local(tmp.path(), Utc::now()).is_some(), "a corrupt store is not ready");
        handle.lock().unwrap().as_mut().unwrap().degraded = None;
        messaging_ready(&state);
        assert!(current_local(tmp.path(), Utc::now()).is_none());
        drop(guard);
        let guard = begin_deploy(&state).unwrap();
        assert!(current_local(tmp.path(), Utc::now()).is_some());
        drop(guard);
        assert!(
            current_local(tmp.path(), Utc::now()).is_none(),
            "aborted attempt clears"
        );
        assert!(
            !tmp.path().join("notifications").exists(),
            "no native broadcast"
        );
    }

    #[test]
    fn marker_cleanup_does_not_clear_a_replacement_or_manual_notice() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        let old = begin_deploy(&state).unwrap();
        let replacement = begin_deploy(&state).unwrap();
        let id = local_record(tmp.path())["id"].clone();
        drop(old);
        assert_eq!(current_local(tmp.path(), Utc::now()).unwrap()["id"], id);
        drop(replacement);
        apply_local_now(
            tmp.path(),
            &json!({"action":"set","reason":"manual maintenance"}),
        )
        .unwrap();
        messaging_ready(&state);
        assert!(current_local(tmp.path(), Utc::now()).is_some());
    }

    #[test]
    fn busy_store_does_not_block_marker_and_role_comes_from_persisted_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        let handle = state.lock().unwrap().messaging.clone();
        let slot = handle.lock().unwrap();
        let store = slot.as_ref().unwrap();
        std::fs::write(tmp.path().join("messaging-sync.json"), json!({
            "version":1,"configured":true,"coordinator_id":store.daemon_id,"space_id":store.space_id,
        }).to_string()).unwrap();
        let guard = begin_deploy(&state).unwrap();
        assert_eq!(local_record(tmp.path())["scope"], "hub");
        drop(guard); // Also never waits on the busy store when aborting.
        assert!(current_local(tmp.path(), Utc::now()).is_none());
    }

    #[test]
    fn retry_notices_are_truthful_expire_and_preserve_request_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        let _guard = begin_deploy(&state).unwrap();
        let params = json!({"request_id":"same-id","body":"hello"});
        let n = local_record(tmp.path());
        let now = parse(&n["started_at"]).unwrap();
        for code in ["messaging_starting", "draining"] {
            let r = retry_result(tmp.path(), "messaging.send", code, &params, now).unwrap();
            assert_eq!(r["delivery_status"], "not_sent");
            assert_eq!(r["request_id"], "same-id");
            assert!(r.get("event_id").is_none() && r.get("event").is_none());
            assert!(r["message"].as_str().unwrap().contains("Nothing was sent"));
        }
        let read = retry_result(tmp.path(), "messaging.read", "draining", &json!({}), now).unwrap();
        assert!(read.get("delivery_status").is_none());
        assert!(!read["message"].as_str().unwrap().contains("sent"));
        assert!(
            retry_result(tmp.path(), "messaging.send", "storage_error", &params, now).is_none()
        );
        assert!(retry_result(
            tmp.path(),
            "messaging.send",
            "draining",
            &params,
            now - chrono::Duration::seconds(1)
        )
        .is_none());
        assert!(retry_result(tmp.path(), "messaging.send", "messaging_starting", &params, now + chrono::Duration::minutes(11)).is_none(), "a stuck local store remains a startup failure");
        assert!(retry_result(
            tmp.path(),
            "messaging.send",
            "draining",
            &params,
            now + chrono::Duration::minutes(19)
        )
        .is_none());
        project(tmp.path(), &n).unwrap();
        let unknown = retry_result(
            tmp.path(),
            "messaging.send",
            "outcome_unknown",
            &params,
            now,
        )
        .unwrap();
        assert_eq!(unknown["delivery_status"], "unknown");
        assert_eq!(unknown["request_id"], "same-id");
    }

    #[test]
    fn hub_notice_explains_transport_loss_and_preserves_diagnostics() {
        let tmp = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let n = build_set(&json!({}), &Value::Null, now).unwrap();
        project(tmp.path(), &n).unwrap();
        let mut sync = json!({"enabled":true,"role":"replica","connected":false,"error":"storage_error: failed to fill whole buffer"});
        explain_sync(tmp.path(), &mut sync, now);
        assert_eq!(sync["error"], "hub_restarting_for_deploy");
        assert_eq!(
            sync["diagnostic_error"],
            "storage_error: failed to fill whole buffer"
        );
        assert!(sync["notice"]["message"]
            .as_str()
            .unwrap()
            .contains("saved locally"));
        assert!(
            field(tmp.path(), &sync, now).is_some(),
            "decorated status still produces contextual line"
        );
        // Local cleanup cannot erase an unrelated hub deployment.
        apply_local(
            tmp.path(),
            &json!({"action":"clear"}),
            now + chrono::Duration::seconds(1),
        )
        .unwrap();
        assert!(hub_notice(tmp.path(), now + chrono::Duration::seconds(2)).is_some());
    }
}
