//! S6 admission and durable, process-free standby launches.
//!
//! A pending record never grants member authority. The API's CAS claim is the
//! only way a new uid becomes main; no checkout or agent is touched beforehand.

use crate::control::protocol::ErrorCode;
use crate::items::api::Api;
use crate::state::DaemonState;
use cm_holder_proto::org::OrgObject;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};

type Result<T> = std::result::Result<T, (ErrorCode, String)>;
pub const REASON: &str = "waiting for the API to admit the main session";
pub const TIMEOUT_SECS: f64 = 1800.0;

/// The hot-reloadable spawn gate. Observation, fencing and backfill do not
/// consult this switch; only new admission/standby work does.
pub(crate) fn admission_enabled(state: &Arc<Mutex<DaemonState>>) -> bool {
    state.lock().unwrap_or_else(|p| p.into_inner()).config.occupancy_admission
        == crate::config::OccupancyAdmission::On
}

/// Legacy hosts without the org cache keep the pre-S6 spawn path.
pub(crate) fn admission_needed(member_param: bool, cache_loaded: bool, stamped_member: bool) -> bool {
    member_param || cache_loaded || stamped_member
}

#[cfg(test)]
mod tests {
    use super::{admission_needed, Admission, Launch};
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    #[test]
    fn legacy_host_without_org_cache_keeps_the_existing_spawn_path() {
        assert!(!admission_needed(false, false, false));
        assert!(admission_needed(true, false, false));
        assert!(admission_needed(false, true, false));
        assert!(admission_needed(false, false, true));
    }

    #[test]
    fn use_occupancy_false_stages_the_legacy_batch_without_a_claim_or_standby() {
        // This is the deploy-day mixed-rollout contract: no org cache means
        // the old path is selected before any CAS or durable standby record.
        assert!(!admission_needed(false, false, false));
    }

    #[test]
    fn cancel_during_admitting_never_finishes_the_claim() {
        let state = Arc::new(Mutex::new(crate::state::DaemonState::new()));
        let uid = "ts-cancel-admitting";
        state.lock().unwrap().occupancy_launches.insert(uid.into(), Launch {
            uid: uid.into(), request_id: "req-cancel".into(), caller_uid: None,
            kind: "member".into(), params: json!({}), created_at: 0.0,
            deadline: crate::agent_state::unix_now() + 60.0, state: "cancelled".into(),
            reason: "cancelled".into(), claim: Some(json!({"occupancy_id": 9, "occupancy_generation": 2})),
            result: None, claim_request: None, worktree_path: None, release_pending: true, cleanup_pending: false, launch_generation: 0,
        });
        let admission = Admission { key: "cancel-test".into(), record: state.lock().unwrap().occupancy_launches[uid].clone(), api_context: None };
        assert!(!admission.finish(&state, json!({"session_uid": uid})).unwrap());
        assert_eq!(state.lock().unwrap().occupancy_launches[uid].state, "cancelled");
    }

    #[test]
    fn admitting_deadline_cannot_finish_or_overwrite_the_failure() {
        let state = Arc::new(Mutex::new(crate::state::DaemonState::new()));
        let uid = "ts-deadline-admitting";
        state.lock().unwrap().occupancy_launches.insert(uid.into(), Launch {
            uid: uid.into(), request_id: "req-deadline".into(), caller_uid: None,
            kind: "member".into(), params: json!({}), created_at: 0.0,
            deadline: crate::agent_state::unix_now() - 1.0, state: "admitting".into(),
            reason: "expired".into(), claim: Some(json!({"occupancy_id": 10, "occupancy_generation": 3})),
            result: None, claim_request: None, worktree_path: None, release_pending: true, cleanup_pending: false, launch_generation: 0,
        });
        let admission = Admission { key: "deadline-test".into(), record: state.lock().unwrap().occupancy_launches[uid].clone(), api_context: None };
        assert!(!admission.finish(&state, json!({"session_uid": uid})).unwrap());
        assert_eq!(state.lock().unwrap().occupancy_launches[uid].state, "failed");
    }

    #[test]
    fn admission_off_is_the_default_and_makes_no_claim_or_standby() {
        let state = Arc::new(Mutex::new(crate::state::DaemonState::new()));
        assert!(!super::admission_enabled(&state));
        let result = super::claim_continuous(&state, "ct-off", "ts-off", "ws-off", "fire-off", "off")
            .expect("off gate is local and does not need API credentials");
        assert!(result.is_none());
        assert!(state.lock().unwrap().occupancy_launches.is_empty());
    }
}
const QUEUE_UID: &str = "__occupancy_launches__";

thread_local! { static CALLER:std::cell::RefCell<Option<String>>=const{std::cell::RefCell::new(None)}; }
pub(crate) struct CallerScope(Option<String>);
impl Drop for CallerScope {fn drop(&mut self){CALLER.with(|c|*c.borrow_mut()=self.0.take());}}
pub(crate) fn caller_scope(uid:Option<&str>)->CallerScope {
    CallerScope(CALLER.with(|c|std::mem::replace(&mut *c.borrow_mut(),uid.map(str::to_owned))))
}
fn caller()->Option<String>{CALLER.with(|c|c.borrow().clone())}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Launch {
    pub uid: String,
    pub request_id: String,
    pub caller_uid: Option<String>,
    pub kind: String,
    pub params: Value,
    pub created_at: f64,
    pub deadline: f64,
    pub state: String,
    pub reason: String,
    pub claim: Option<Value>,
    /// Durable CAS request, distinct from the accepted claim used to release.
    #[serde(default)]
    pub claim_request: Option<Value>,
    pub result: Option<Value>,
    #[serde(default)]
    pub worktree_path: Option<PathBuf>,
    #[serde(default)]
    pub release_pending: bool,
    #[serde(default)]
    pub cleanup_pending: bool,
    /// Local admission attempt, independent of the accepted API generation.
    #[serde(default)]
    pub launch_generation: u64,
}

impl Launch {
    pub fn public(&self, now: f64) -> Value {
        json!({"session_uid":self.uid,"uid":self.uid,"label":self.params["label"],
            "request_id":self.request_id,
            "type":self.params.get("type").or_else(||self.params.get("session_type")),
            "state":self.state,"reason":self.reason,"age_s":(now-self.created_at).max(0.0),
            "created_at":self.created_at,"deadline":self.deadline,"launched":false,
            "standby":self.state == "standby","member":self.params["member"],
            "managed_by_uid":self.caller_uid,"task_id":self.params["task_id"]})
    }
}

fn path(state: &DaemonState) -> PathBuf { state.messaging_root.join("occupancy-launches.json") }

pub(crate) fn load(state: &Arc<Mutex<DaemonState>>) -> Result<()> {
    let file = {
        let s = state.lock().unwrap_or_else(|p|p.into_inner());
        if s.occupancy_loaded { return Ok(()); }
        path(&s)
    };
    let records = match std::fs::read(&file) {
        Ok(bytes) => serde_json::from_slice::<BTreeMap<String, Launch>>(&bytes)
            .map_err(|e|(ErrorCode::Internal,format!("invalid occupancy launch queue {}: {e}",file.display())))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => return Err((ErrorCode::Internal,format!("read occupancy launch queue: {e}"))),
    };
    let mut s = state.lock().unwrap_or_else(|p|p.into_inner());
    if !s.occupancy_loaded {
        s.occupancy_launches = records;
        s.occupancy_loaded = true;
    }
    Ok(())
}

fn io_lock() -> &'static Mutex<()> { static LOCK: OnceLock<Mutex<()>>=OnceLock::new(); LOCK.get_or_init(||Mutex::new(())) }

/// Order: lifecycle gate -> store slot -> launch lock -> state. Never obtain
/// this lock with state held. A launch holds it through process insertion and
/// durable completion; cancel and deadline expiry therefore cannot release a
/// main while it is spawning. No state mutex spans spawn, API or persist.
pub(crate) fn launch_lock(state: &Arc<Mutex<DaemonState>>, uid: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Weak<Mutex<()>>>>> = OnceLock::new();
    let root = state.lock().unwrap_or_else(|p| p.into_inner()).messaging_root.clone();
    let key = format!("{}:{uid}", root.display());
    let mut locks = LOCKS.get_or_init(Mutex::default).lock().unwrap_or_else(|p| p.into_inner());
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) { return lock; }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

/// Stop a failed admitted process before compensating its central claim.
/// Both the holder signal and pidfd signal run outside the state mutex.
fn stop_spawned(state: &Arc<Mutex<DaemonState>>, uid: &str) -> Result<()> {
    let signal = {
        let mut s = state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(session) = s.sessions.get(uid) else { return Ok(()); };
        session.last_exit.mark_operator_kill_requested();
        let signal = (session.holder_incarnation, session.s4_pidfd());
        s.record_kill_request(uid, "occupancy admission failed", crate::agent_state::unix_now());
        signal
    };
    if let Some(incarnation) = signal.0 {
        let holder = crate::holder_mode::global().ok_or((ErrorCode::Internal, "cannot stop admitted holder process: holder unavailable".into()))?;
        holder.signal(uid, incarnation, libc::SIGKILL, "occupancy admission failed")
            .map_err(|e| (ErrorCode::Internal, format!("stop admitted holder process: {e}")))?;
    } else {
        let pidfd = signal.1.ok_or((ErrorCode::Internal, "cannot stop admitted process: pidfd unavailable".into()))?;
        crate::session::send_sigkill_via_pidfd(&pidfd)
            .map_err(|e| (ErrorCode::Internal, format!("stop admitted process: {e}")))?;
    }
    // Let the actual reaper/holder exit event preserve its incarnation,
    // tombstone and acknowledgement. Do not synthesize an exit before the
    // holder has delivered it. A timeout retains the claim for safety.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if !state.lock().unwrap_or_else(|p|p.into_inner()).sessions.contains_key(uid) { return Ok(()); }
        if std::time::Instant::now() >= until {
            #[cfg(test)]
            crate::control::methods::occupancy_spawn_hook("stop_timeout");
            return Err((ErrorCode::Internal, "admitted process exit was not confirmed; central claim retained".into()));
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// One journal transition for both confirmed exit and a failed/unconfirmed
/// stop. Every owner supplies its claim, including continuous launches that
/// have no standby row. This transition never performs an API call.
fn record_cleanup(state: &Arc<Mutex<DaemonState>>, uid: &str, request_id: &str, launch_generation: u64,
                  claim: Option<&Value>, reason: &str, confirmed_gone: bool) -> Result<()> {
    {
        let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
        let claim=claim.filter(|c|c["occupancy_id"].is_number());
        // A claim can be attached after Admission was snapshotted. Match the
        // stable attempt, preserve its live claim when the snapshot has none,
        // and never mutate a different launch generation of this UID.
        let key=s.occupancy_launches.iter().find(|(_,r)|r.uid==uid
            && r.request_id==request_id && r.launch_generation==launch_generation)
            .map(|(key,_)|key.clone()).or_else(||claim.map(|c|release_key(request_id,c)));
        let Some(key)=key else {return Ok(());};
        let r=s.occupancy_launches.entry(key).or_insert_with(||Launch {
            uid:uid.into(),request_id:request_id.into(),caller_uid:None,kind:"release".into(),params:json!({}),
            created_at:crate::agent_state::unix_now(),deadline:crate::agent_state::unix_now()+TIMEOUT_SECS,
            state:"failed".into(),reason:reason.into(),claim:claim.cloned(),claim_request:None,result:None,
            worktree_path:None,release_pending:false,cleanup_pending:false,launch_generation,
        });
        if let Some(claim)=claim {r.claim=Some(claim.clone());}
        if r.state!="cancelled" {r.state=if confirmed_gone {"failed"} else {"running"}.into();}
        r.reason=reason.into();
        r.result=None;
        r.cleanup_pending=!confirmed_gone;
        r.release_pending=confirmed_gone && r.claim.as_ref().is_some_and(|c|c["occupancy_id"].is_number());
    }
    persist(state)
}

pub(crate) fn attach_claim(state: &Arc<Mutex<DaemonState>>, uid: &str, claim: &Value) -> Result<()> {
    let lock=launch_lock(state,uid);
    let _launch=lock.lock().unwrap_or_else(|p|p.into_inner());
    {
        let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
        let Some(r)=s.occupancy_launches.get_mut(uid) else {return Ok(());};
        r.claim=Some(claim.clone());
    }
    persist(state)
}

fn acknowledge_release(state: &Arc<Mutex<DaemonState>>, uid: &str, claim: &Value) -> Result<()> {
    {
        let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
        s.occupancy_launches.retain(|_,r| {
            if r.uid==uid && r.claim.as_ref()==Some(claim) {
                if r.kind=="release" {return false;}
                r.release_pending=false;
            }
            true
        });
    }
    persist(state)
}

/// Armed immediately after insertion, declared before the state guard so an
/// unwind drops state first. It never releases a claim before confirmed exit.
pub(crate) struct ProcessCleanup {
    state: Arc<Mutex<DaemonState>>,
    uid: String,
    armed: bool,
    claim: Option<Value>,
    request_id: String,
    launch_generation: u64,
}

impl ProcessCleanup {
    pub(crate) fn new(state: &Arc<Mutex<DaemonState>>, uid: &str, claim: Option<Value>, request_id: String, launch_generation: u64) -> Self {
        Self { state: Arc::clone(state), uid: uid.into(), armed: true, claim, request_id, launch_generation }
    }
    pub(crate) fn disarm(&mut self) { self.armed=false; }
}

impl Drop for ProcessCleanup {
    fn drop(&mut self) {
        if !self.armed {return;}
        #[cfg(test)]
        crate::control::methods::occupancy_spawn_hook("cleanup_retry");
        if let Err((_,message))=stop_spawned(&self.state,&self.uid) {
            eprintln!("cm occupancy {}: {message}",self.uid);
            let _=record_cleanup(&self.state,&self.uid,&self.request_id,self.launch_generation,self.claim.as_ref(),&message,false);
        } else {
            let _=record_cleanup(&self.state,&self.uid,&self.request_id,self.launch_generation,self.claim.as_ref(),"process exited before spawn completion",true);
        }
    }
}

fn persist(state: &Arc<Mutex<DaemonState>>) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // Lock order is io_lock -> state, never the reverse. Callers must end
    // state mutation scopes (including error/cleanup paths) before entering.
    // Snapshot after serializing writers so an older snapshot cannot win.
    let _serial = io_lock().lock().unwrap_or_else(|p|p.into_inner());
    let (file, records, watcher) = {
        let s = state.lock().unwrap_or_else(|p|p.into_inner());
        (path(&s),s.occupancy_launches.clone(),s.manifest_watcher.clone())
    };
    let save = || -> std::io::Result<()> {
        if let Some(parent)=file.parent() { std::fs::create_dir_all(parent)?; }
        let temp=file.with_extension("json.tmp");
        let mut output=std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&temp)?;
        output.write_all(&serde_json::to_vec(&records)?)?;
        output.sync_all()?;
        std::fs::rename(&temp,&file)?;
        if let Some(parent)=file.parent() { std::fs::File::open(parent)?.sync_all()?; }
        Ok(())
    };
    save().map_err(|e|(ErrorCode::Internal,format!("persist occupancy launch queue: {e}")))?;
    watcher.broadcast(crate::manifest::ManifestDiff::Updated { uid:QUEUE_UID.into(), entry:json!({
        "occupancy_launches":records.values().filter(|r|r.kind != "release" && r.state != "running").map(|r|r.public(crate::agent_state::unix_now())).collect::<Vec<_>>()
    }) });
    Ok(())
}

pub(crate) fn snapshot(state: &DaemonState, caller: Option<&str>) -> Vec<Value> {
    let now=crate::agent_state::unix_now();
    state.occupancy_launches.values().filter(|r|r.kind != "release" && !matches!(r.state.as_str(),"running"|"cancelled")
        && caller.is_none_or(|uid|r.caller_uid.as_deref() == Some(uid)))
        .map(|r|r.public(now)).collect()
}

pub(crate) fn cancel(state: &Arc<Mutex<DaemonState>>, uid: &str, caller: Option<&str>) -> Result<Option<Value>> {
    load(state)?;
    // Ordinary kills (including admission OFF) must retain the legacy path
    // without resolving API identity or waiting for the messaging store.
    if !state.lock().unwrap_or_else(|p|p.into_inner()).occupancy_launches.contains_key(uid) {
        return Ok(None);
    }
    let api_context = api(state).ok(); // store slot before launch lock
    let lock = launch_lock(state, uid);
    let _launch = lock.lock().unwrap_or_else(|p| p.into_inner());
    {
        let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
        let Some(record)=s.occupancy_launches.get_mut(uid) else {return Ok(None)};
        if record.state == "running" {return Ok(None)};
        if caller.is_some() && record.caller_uid.as_deref() != caller {
            return Err((ErrorCode::Unauthorized,"only Owner or the original launcher may cancel a standby launch".into()));
        }
        record.state="cancelled".into();
        record.reason="cancelled by Owner or the launcher".into();
        record.release_pending=record.claim.as_ref().is_some_and(|c| c["occupancy_id"].is_number());
    }
    persist(state)?;
    let record=state.lock().unwrap_or_else(|p|p.into_inner()).occupancy_launches.get(uid).cloned();
    if let Some(record)=record {let admission=Admission{record,key:"cancel-release".into(),api_context};let _=admission.release(state);}
    Ok(Some(json!({"ok":true,"cancelled":true,"session_uid":uid,"launched":false})))
}

fn flights() -> &'static Mutex<HashSet<String>> { static SET:OnceLock<Mutex<HashSet<String>>>=OnceLock::new(); SET.get_or_init(||Mutex::new(HashSet::new())) }

fn release_request_id(request_id: &str, claim: &Value) -> String {
    use sha2::{Digest, Sha256};
    let intent = json!([request_id, claim["occupancy_id"], claim["occupancy_generation"]]);
    let digest = Sha256::digest(intent.to_string().as_bytes());
    format!("release-{}", digest.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

fn release_key(request_id: &str, claim: &Value) -> String {
    format!("release:{}", release_request_id(request_id, claim))
}
pub(crate) struct Admission {
    key:String,
    pub record:Launch,
    // Captured before launch_lock. Releases must never reacquire the
    // messaging store slot while holding that later lock.
    api_context: Option<(Api, String)>,
}
impl Drop for Admission { fn drop(&mut self) { flights().lock().unwrap_or_else(|p|p.into_inner()).remove(&self.key); } }

/// Owns a successful occupancy CAS until the process it admitted has been
/// staged and spawned.  Dropping an uncommitted guard compensates the central
/// claim; callers only disarm it after the post-CAS work succeeds.  The
/// release carries the occupancy identity, so a late retry cannot close a
/// newer incarnation that reused the same uid.
pub(crate) struct ClaimGuard {
    state: Arc<Mutex<DaemonState>>,
    uid: String,
    request_id: String,
    claim: Value,
    reason: String,
    admission: Option<Admission>,
    committed: bool,
    api_context: Option<(Api, String)>,
    initializing: bool,
}

impl ClaimGuard {
    pub(crate) fn continuous(state: &Arc<Mutex<DaemonState>>, claim: Value,
                             uid: &str, request_id: &str, reason: &str) -> Self {
        Self { state: Arc::clone(state), uid: uid.into(), request_id: request_id.into(),
            claim, reason: reason.into(), admission: None, committed: false, api_context: api(state).ok(), initializing: false }
    }

    pub(crate) fn member(state: &Arc<Mutex<DaemonState>>, mut admission: Admission,
                         claim: Value) -> Self {
        admission.record.claim = Some(claim.clone());
        let uid = admission.record.uid.clone();
        let request_id = admission.record.request_id.clone();
        let api_context = admission.api_context.clone();
        Self { state: Arc::clone(state), uid, request_id, claim,
            reason: "spawn_failed".into(), admission: Some(admission), committed: false, api_context, initializing: true }
    }

    /// Called at the raw spawn boundary while holding the per-UID launch lock.
    pub(crate) fn before_spawn(&self) -> Result<bool> {
        let Some(admission) = &self.admission else { return Ok(true); };
        admission.before_spawn(&self.state)
    }

    pub(crate) fn uid(&self) -> &str { &self.uid }
    pub(crate) fn request_id(&self) -> &str { &self.request_id }
    pub(crate) fn claim_value(&self) -> &Value { &self.claim }
    pub(crate) fn set_reason(&mut self, reason: &str) { self.reason = reason.to_owned(); }
    pub(crate) fn finish_initialization(&mut self) { self.initializing=false; }
    fn cleanup_identity(&self) -> (String,u64) {
        if let Some(admission)=&self.admission {
            return (admission.record.request_id.clone(),admission.record.launch_generation);
        }
        let s=self.state.lock().unwrap_or_else(|p|p.into_inner());
        s.occupancy_launches.values().find(|r|r.uid==self.uid && r.kind!="release"
            && r.params["_occupancy_request_id"]==self.request_id)
            .map(|r|(r.request_id.clone(),r.launch_generation))
            .unwrap_or_else(||(self.request_id.clone(),self.claim["occupancy_generation"].as_u64().unwrap_or(0)))
    }
    pub(crate) fn deferred(&self) -> Value {
        self.admission.as_ref().and_then(|a| {
            self.state.lock().unwrap_or_else(|p| p.into_inner())
                .occupancy_launches.get(&a.record.uid).cloned()
        }).map(|r| r.public(crate::agent_state::unix_now())).unwrap_or_else(|| json!({"launched":false}))
    }

    /// Mark the claim committed after the process/batch has succeeded.  For a
    /// queued launch this also transitions the durable record to `running` and
    /// refuses to overwrite a concurrent cancellation.
    pub(crate) fn commit(&mut self, mut result: Value) -> Result<bool> {
        if self.committed { return Ok(true); }
        if let Some(admission) = &self.admission {
            // Completion happens in the raw funnel, before MCP decoration.
            // Keep the replay response useful without re-running the spawn.
            result["launched"] = json!(true);
            result["request_id"] = json!(self.request_id);
            result["member"] = self.claim.clone();
            result["worktree_path"] = json!(self.state.lock().unwrap_or_else(|p| p.into_inner())
                .occupancy_launches.get(&self.uid).and_then(|r|r.worktree_path.clone()));
            match admission.finish_spawned(&self.state, result) {
                Ok(true) => (),
                Ok(false) => return Ok(false),
                Err(error) => {
                    // If stopping the process failed, retain its central row.
                    // Releasing it would leave an executing, seatless main.
                    let retained = self.state.lock().unwrap_or_else(|p|p.into_inner()).sessions.contains_key(&self.uid);
                    if retained {
                        let (request,generation)=self.cleanup_identity();
                        let _=record_cleanup(&self.state,&self.uid,&request,generation,Some(&self.claim),&error.1,false);
                        self.committed = true;
                        self.initializing = false;
                    }
                    return Err(error);
                }
            }
        }
        self.committed = true;
        Ok(true)
    }

    fn release_claim(&self) -> Result<bool> {
        let (api, daemon) = self.api_context.as_ref()
            .ok_or((ErrorCode::Internal, "occupancy release is waiting for API identity".into()))?;
        let body = json!({"actor":{"pid":"owner","name":"Owner"},"daemon_id":daemon,
            "session_uid":self.uid,"occupancy_id":self.claim["occupancy_id"],
            "occupancy_generation":self.claim["occupancy_generation"],
            "reason":self.reason,"request_id":release_request_id(&self.request_id, &self.claim)});
        let reply = api.post("/org/occupancy/release", &body)?;
        Ok(reply.is_object())
    }

    fn compensate(&mut self) {
        if self.committed && !self.initializing { return; }
        let lock=launch_lock(&self.state,&self.uid);
        let _launch=lock.lock().unwrap_or_else(|p|p.into_inner());
        let (request,generation)=self.cleanup_identity();
        if let Err((_,message))=stop_spawned(&self.state,&self.uid) {
            eprintln!("cm occupancy {}: {message}",self.uid);
            let _=record_cleanup(&self.state,&self.uid,&request,generation,Some(&self.claim),&message,false);
            self.committed=true;
            self.initializing=false;
            return;
        }
        let _=record_cleanup(&self.state,&self.uid,&request,generation,Some(&self.claim),&self.reason,true);
        // A drop cannot return an error.  Try several times synchronously and
        // leave the queued record's release_pending bit for `tick` to retry.
        for _ in 0..3 {
            match self.release_claim() {
                Ok(true) => {
                    let _=acknowledge_release(&self.state,&self.uid,&self.claim);
                    break;
                }
                Ok(false) | Err(_) => std::thread::yield_now(),
            }
        }
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) { self.compensate(); }
}

impl Admission {
    pub(crate) fn before_spawn(&self, state: &Arc<Mutex<DaemonState>>) -> Result<bool> {
        let allowed = {
            let s = state.lock().unwrap_or_else(|p| p.into_inner());
            s.occupancy_launches.get(&self.record.uid).is_some_and(|r|
                r.launch_generation==self.record.launch_generation && r.state == "admitting" && crate::agent_state::unix_now() < r.deadline)
        };
        if !allowed { self.fail(state, "cancelled before spawn or admission deadline elapsed")?; }
        Ok(allowed)
    }

    pub(crate) fn deferred(&self, state: &Arc<Mutex<DaemonState>>) -> Value {
        state.lock().unwrap_or_else(|p| p.into_inner()).occupancy_launches.get(&self.record.uid)
            .unwrap_or(&self.record).public(crate::agent_state::unix_now())
    }

    /// The caller holds launch_lock from before_spawn through this method.
    /// Finish failures stop the actual process before any release is attempted.
    pub(crate) fn finish_spawned(&self, state: &Arc<Mutex<DaemonState>>, result: Value) -> Result<bool> {
        let finished = self.finish(state, result);
        if !matches!(finished, Ok(true)) {
            stop_spawned(state, &self.record.uid)?;
            let _=record_cleanup(state,&self.record.uid,&self.record.request_id,self.record.launch_generation,self.record.claim.as_ref(),
                "spawn completion was cancelled, expired or could not be persisted",true);
            let _=self.release(state);
        }
        finished
    }

    pub fn finish(&self,state:&Arc<Mutex<DaemonState>>, result:Value) -> Result<bool> {
        let expired;
        {
            let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
            let Some(r)=s.occupancy_launches.get_mut(&self.record.uid) else { return Ok(false); };
            if r.launch_generation!=self.record.launch_generation {return Ok(false);}
            if r.state=="cancelled" { return Ok(false); }
            expired = crate::agent_state::unix_now()>=r.deadline;
            if expired {
                r.state="failed".into(); r.reason="cancelled: admission deadline elapsed".into();
                r.release_pending=r.claim.as_ref().is_some_and(|c| c["occupancy_id"].is_number());
            } else {
                r.state="running".into(); r.result=Some(result); r.reason="admitted and launched".into(); r.cleanup_pending=false;
            }
        }
        persist(state)?;
        Ok(!expired)
    }
    pub fn fail(&self,state:&Arc<Mutex<DaemonState>>, reason:&str) -> Result<()> {
        {
            let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
            let r=s.occupancy_launches.get_mut(&self.record.uid).unwrap();
            if r.launch_generation!=self.record.launch_generation {return Ok(());}
            if r.state=="cancelled" { return Ok(()); }
            r.state="failed".into();r.reason=reason.into();
            r.result=None;
            r.release_pending=r.claim.as_ref().is_some_and(|c| c["occupancy_id"].is_number());
        }
        persist(state)?;
        let _ = self.release(state);
        Ok(())
    }

    pub fn release(&self,state:&Arc<Mutex<DaemonState>>) -> Result<bool> {
        let claim=self.record.claim.clone().unwrap_or_default();
        // Observation-only standby launches never own a central claim.
        if !claim["occupancy_id"].is_number() { return Ok(false); }
        let (api,daemon)=self.api_context.as_ref()
            .ok_or((ErrorCode::Internal, "occupancy release is waiting for API identity".into()))?;
        let body=json!({"actor":{"pid":"owner","name":"Owner"},"daemon_id":daemon,
            "session_uid":self.record.uid,"occupancy_id":claim["occupancy_id"],
            "occupancy_generation":claim["occupancy_generation"],
            "reason":self.record.reason,"request_id":release_request_id(&self.record.request_id, &claim)});
        let reply=api.post("/org/occupancy/release",&body)?;
        let released=reply["released"].as_bool().unwrap_or(false);
        if released || reply.is_object() {
            acknowledge_release(state,&self.record.uid,&claim)?;
        }
        Ok(released)
    }
    pub fn admitting(&self,state:&Arc<Mutex<DaemonState>>, claim:Option<Value>) -> Result<bool> {
        {
            let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
            let r=s.occupancy_launches.get_mut(&self.record.uid).unwrap();
            if r.launch_generation!=self.record.launch_generation {return Ok(false);}
            if r.state=="cancelled" || crate::agent_state::unix_now()>=r.deadline {return Ok(false)};
            r.state="admitting".into();r.reason="main admitted; preparing the process".into();
            if claim.is_some(){r.claim=claim;}
        }
        persist(state)?;
        Ok(true)
    }
}

pub(crate) enum Begin { Run(Admission), Existing(Value) }

pub(crate) fn begin(state:&Arc<Mutex<DaemonState>>, uid:&str, request_id:&str,
    kind:&str, params:&Value, caller:Option<&str>) -> Result<Begin> {
    load(state)?;
    let api_context = api(state).ok();
    let now=crate::agent_state::unix_now();
    let record={
        let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
        let prior=s.occupancy_launches.values().find(|r|r.request_id == request_id && r.caller_uid.as_deref() == caller).cloned();
        if let Some(prior)=&prior {
            if prior.kind != kind || prior.params != *params {
                return Err((ErrorCode::Conflict,"occupancy request_id names another launch".into()));
            }
            if prior.state == "running" { return Ok(Begin::Existing(prior.result.clone().unwrap_or_else(||json!({"session_uid":prior.uid})))); }
            let compensated = prior.state == "failed" && prior.claim.as_ref().is_some_and(|c| c["occupancy_id"].is_number())
                && !prior.release_pending && now < prior.deadline;
            if prior.kind=="member" && (s.sessions.contains_key(&prior.uid) || (!compensated
                && (s.exited_tombstone(&prior.uid).is_some()
                || s.workspaces.values().any(|w|w.sessions.iter().any(|e|e.uid==prior.uid))))) {
                return Ok(Begin::Existing(prior.result.clone().unwrap_or_else(||json!({"session_uid":prior.uid,"launched":true,
                    "replayed":true,"warning":"the admitted session already exists; inspect it before sending more work"}))));
            }
            if !matches!(prior.state.as_str(),"standby"|"admitting") && !compensated {return Ok(Begin::Existing(prior.public(now)))};
        }
        let mut record=prior.unwrap_or_else(||Launch {uid:uid.into(),request_id:request_id.into(),caller_uid:caller.map(str::to_owned),
            kind:kind.into(),params:params.clone(),created_at:now,deadline:now+TIMEOUT_SECS,state:"standby".into(),reason:REASON.into(),claim:None,claim_request:None,result:None,worktree_path:None,release_pending:false,cleanup_pending:false,launch_generation:0});
        let key=format!("{}:{}",s.messaging_root.display(),record.uid);
        if !flights().lock().unwrap_or_else(|p|p.into_inner()).insert(key.clone()) {
            return Ok(Begin::Existing(record.public(now)));
        }
        record.launch_generation=record.launch_generation.checked_add(1)
            .ok_or((ErrorCode::Conflict,"occupancy launch generation exhausted".into()))?;
        s.occupancy_launches.insert(record.uid.clone(),record.clone());
        (record,key)
    };
    let admission=Admission {record:record.0,key:record.1,api_context};
    persist(state)?;
    Ok(Begin::Run(admission))
}

pub(crate) fn api(state:&Arc<Mutex<DaemonState>>) -> Result<(Api,String)> {
    let (handle,url,token)={let s=state.lock().unwrap_or_else(|p|p.into_inner());(s.messaging.clone(),s.config.api_url.clone(),s.config.api_token.clone())};
    let slot=handle.lock().unwrap_or_else(|p|p.into_inner());
    let daemon=slot.as_ref().ok_or((ErrorCode::Internal,"occupancy needs this host's messaging identity".into()))?.daemon_id.clone();
    Ok((Api::from_config(&url,&token)?,daemon))
}

pub(crate) fn claim_continuous(state:&Arc<Mutex<DaemonState>>, continuous_id:&str,
    session_uid:&str, workspace_id:&str, request_id:&str, reason:&str) -> Result<Option<Value>> {
    if !admission_enabled(state) || !crate::items::org::cache_loaded()
        || !crate::capabilities::advertised().iter().any(|c| c == crate::capabilities::OCCUPANCY_V1)
    { return Ok(None); }
    let (api,daemon)=api(state)?;
    let body=json!({"actor":{"pid":"owner","name":"Owner"},"member":null,
        "daemon_id":daemon,"continuous_id":continuous_id,"session_uid":session_uid,
        "workspace_id":workspace_id,"reason":reason,"request_id":request_id,"replace":true});
    Ok(Some(api.post("/org/occupancy/claim",&body)?))
}

pub(crate) fn absorb(state:&mut DaemonState, rows:&Value) -> bool {
    let Some(rows)=rows.as_object() else{return false};
    let mut changed=false;
    for (uid,row) in rows {
        let Some(session)=state.sessions.get_mut(uid) else{continue};
        for key in ["member_id","acting_as","occupancy_id","occupancy_generation"] {
            if let Some(value)=row.get(key) {
                if session.org.as_ref().and_then(|o|o.get(key)) != Some(value) {
                    cm_holder_proto::org::set(&mut session.org,key,value.clone());changed=true;
                }
            }
        }
        if let Some(notice)=row.get("notice").and_then(Value::as_str) {
            if session.org.as_ref().and_then(|o|o.get("occupancy_notice")).and_then(Value::as_str) != Some(notice) {
                cm_holder_proto::org::set(&mut session.org,"occupancy_notice",json!(notice));
                eprintln!("cm occupancy {uid}: {notice}");
                changed=true;
            }
        }
    }
    changed
}

pub(crate) fn observed_org(state:&Arc<Mutex<DaemonState>>,uid:&str,engine:&str,workspace:&str,
    org:Option<OrgObject>) -> Result<Option<OrgObject>> {
    if !crate::capabilities::advertised().iter().any(|c| c == crate::capabilities::OCCUPANCY_V1) {
        return Ok(org);
    }
    if !matches!(engine,"claude"|"claude-code"|"codex") {return Ok(org)};
    let member=org.as_ref().and_then(|o|o.get("member_id")).cloned();
    let role=org.as_ref().and_then(|o|o.get("acting_as")).cloned();
    if member.is_none() && crate::assistants::main_member(uid).is_none() {return Ok(org)};
    let (api,daemon)=api(state)?;
    let reply=api.post("/org/occupancy/observe",&json!({"daemon_id":daemon,"sessions":[{
        "session_uid":uid,"engine":engine,"workspace_id":workspace,"member_id":member,"acting_as":role,"reviving":true
    }]}));
    let reply=match reply {
        Ok(reply)=>reply,
        Err((ErrorCode::NotFound,_))=>return Ok(org), // an old hub retains legacy behavior
        Err(error) if role.as_ref().and_then(Value::as_str) == Some("assistant")
            || role.as_ref().and_then(Value::as_str) == Some("worker")=> {
            eprintln!("cm occupancy {uid}: assistant row will reconcile on heartbeat: {}",error.1);
            return Ok(org);
        }
        Err(error)=>return Err(error),
    };
    let row=&reply["occupancies"][uid];
    let mut org=org;
    for key in ["member_id","acting_as","occupancy_id","occupancy_generation","notice"] {
        if let Some(value)=row.get(key) {
            if key=="notice" && org.as_ref().and_then(|o|o.get("occupancy_notice")) != Some(value) {
                cm_holder_proto::org::set(&mut org,"occupancy_notice_pending",json!(true));
            }
            cm_holder_proto::org::set(&mut org,if key=="notice" {"occupancy_notice"} else {key},value.clone());
        }
    }
    Ok(org)
}

pub(crate) enum Observation { Ready(Option<OrgObject>,Option<Admission>), Deferred(Value) }

pub(crate) fn observe_or_defer(state:&Arc<Mutex<DaemonState>>,uid:&str,engine:&str,workspace:&str,
    org:Option<OrgObject>,kind:&str,params:&Value)->Result<Observation> {
    load(state)?;
    let who=caller();
    let prior={state.lock().unwrap_or_else(|p|p.into_inner()).occupancy_launches.get(uid).cloned()
        .filter(|r|r.kind==kind && matches!(r.state.as_str(),"standby"|"admitting"))};
    let mut guard=if let Some(prior)=prior {
        match begin(state,uid,&prior.request_id,kind,params,prior.caller_uid.as_deref())? {
            Begin::Run(guard)=>Some(guard),Begin::Existing(value)=>return Ok(Observation::Deferred(value)),
        }
    }else{None};
    match observed_org(state,uid,engine,workspace,org) {
        Ok(org)=>{
            if let Some(g)=&guard {
                if !g.admitting(state,None)? {
                    return Ok(Observation::Deferred(state.lock().unwrap_or_else(|p|p.into_inner()).occupancy_launches[uid].public(crate::agent_state::unix_now())));
                }
            }
            Ok(Observation::Ready(org,guard))
        }
        Err((code,message)) if code==ErrorCode::Internal=>{
            if guard.is_none() {
                // A later revive of the same uid is a separate launch intent.
                // Retried queued intents retain their original key and params.
                let key=format!("{kind}:{uid}:{}",crate::agent_state::unix_now());
                guard=match begin(state,uid,&key,kind,params,who.as_deref())? {
                    Begin::Run(guard)=>Some(guard),Begin::Existing(value)=>return Ok(Observation::Deferred(value)),
                };
            }
            let guard=guard.unwrap();
            {
                let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
                let record=s.occupancy_launches.get_mut(uid).unwrap();
                record.reason=format!("{REASON}: {message}");
            }
            persist(state)?;
            let value=state.lock().unwrap_or_else(|p|p.into_inner()).occupancy_launches[uid].public(crate::agent_state::unix_now());
            drop(guard);
            Ok(Observation::Deferred(value))
        }
        Err(error)=>Err(error),
    }
}

pub(crate) struct MemberPlan {
    pub claim_guard:ClaimGuard,
    pub org:OrgObject,
    pub workspace_id:String,
    pub worktree_path:PathBuf,
}
pub(crate) enum MemberAdmission { Ready(MemberPlan), Deferred(Value) }

pub(crate) fn member_plan(state:&Arc<Mutex<DaemonState>>, params:&Value, caller_uid:&str)->Result<MemberAdmission> {
    use crate::control::protocol::{Caller,Request};
    load(state)?;
    if !admission_enabled(state) || !crate::capabilities::advertised().iter().any(|c| c == crate::capabilities::OCCUPANCY_V1) {
        return Err((ErrorCode::Conflict, "member main admission requires a host advertising occupancy_v1 (brain and holder)".into()));
    }
    let mut canonical=params.clone();
    canonical.as_object_mut().unwrap().remove("_occupancy_retry_uid");
    canonical.as_object_mut().unwrap().remove("request_id");
    let retry=params["_occupancy_retry_uid"].as_str().map(str::to_owned);
    let uid=retry.clone().unwrap_or_else(crate::control::methods::new_daemon_minted_session_uid);
    let request_id=if let Some(retry)=retry {
        let s=state.lock().unwrap_or_else(|p|p.into_inner());
        let r=s.occupancy_launches.get(&retry).ok_or((ErrorCode::NotFound,"no queued launch".into()))?;
        if r.caller_uid.as_deref()!=Some(caller_uid) {return Err((ErrorCode::Unauthorized,"standby launch belongs to another launcher".into()));}
        r.request_id.clone()
    } else {params["request_id"].as_str().filter(|s|!s.is_empty()).unwrap_or(&uid).to_owned()};
    let admission=match begin(state,&uid,&request_id,"member",&canonical,Some(caller_uid))? {
        Begin::Existing(value)=>return Ok(MemberAdmission::Deferred(value)),Begin::Run(guard)=>guard,
    };
    let uid=&admission.record.uid;
    let req=Request{id:String::new(),caller:Caller::session(caller_uid),method:"mcp_start_session".into(),params:json!({})};
    let ctx=crate::items::rpc::Ctx::capture(state,&req)?;
    let member_ref=canonical["member"].as_str().unwrap_or_default();
    let encoded=member_ref.bytes().map(|b|if b.is_ascii_alphanumeric()||b"-_/~.".contains(&b){(b as char).to_string()}else{format!("%{b:02X}")}).collect::<String>();
    let prepared=(||->Result<(Value,String,PathBuf)> {
        let detail=ctx.api.get(&format!("/org/members/{encoded}"),&[])?;
        let member=&detail["member"];
        let member_id=member["id"].as_str().ok_or((ErrorCode::InvalidParams,"member lookup returned no identity".into()))?;
        // A member main uses that member's checkout on this host. It never
        // borrows the manager's home. A home or existing member stream works.
        let (mut workspace_id,mut path)={
            let s=state.lock().unwrap_or_else(|p|p.into_inner());
            let home=&member["home_workspace"];
            let home_here=home["daemon_id"].as_str()==Some(&ctx.daemon_id);
            let home_pair=home_here.then(||Some((home["workspace_id"].as_str()?.to_owned(),PathBuf::from(home["path"].as_str()?)))).flatten();
            home_pair.or_else(||s.workspaces.values().find_map(|ws| {
                let org=ws.org.as_ref()?;
                (org.get("office_of").or_else(||org.get("stream_of")).and_then(Value::as_str)==Some(member_id))
                    .then(||ws.worktree_path.clone().map(|path|(ws.id.clone(),path))).flatten()
            })).ok_or_else(||(ErrorCode::Conflict,format!("member '{}' has no home or stream checkout on host '{}'; create its checkout on that host before filling the seat",member_ref,ctx.daemon_id)))?
        };
        let claim={
            let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
            let r=s.occupancy_launches.get_mut(uid).unwrap();
            if let (Some(claim),Some(stored_path))=(r.claim_request.as_ref().or(r.claim.as_ref()),&r.worktree_path) {
                workspace_id=claim["workspace_id"].as_str().unwrap_or_default().into();
                path=stored_path.clone();
            } else {r.worktree_path=Some(path.clone());}
            r.claim_request.get_or_insert_with(||json!({"member":member_ref,"daemon_id":ctx.daemon_id,
                "session_uid":uid,"workspace_id":workspace_id,"expected_generation":member["occupancy_generation"],
                "reason":"fill member main","request_id":request_id})).clone()
        };
        persist(state)?;
        let mut body=claim;
        body["actor"]=ctx.actor();
        let claimed=ctx.api.post("/org/occupancy/claim",&body)?;
        Ok((claimed,workspace_id,path))
    })();
    match prepared {
        Ok((claimed,workspace_id,worktree_path))=>{
            {
                let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
                if let Some(r)=s.occupancy_launches.get_mut(uid) { r.claim=Some(claimed.clone()); }
            }
            // Own compensation immediately after CAS, including persistence
            // failure and cancellation while the API request was in flight.
            let claim_guard=ClaimGuard::member(state,admission,claimed.clone());
            persist(state)?;
            if !claim_guard.admission.as_ref().unwrap().admitting(state,Some(claimed.clone()))? {
                return Ok(MemberAdmission::Deferred(claim_guard.deferred()));
            }
            let mut org=OrgObject::new();
            for key in ["member_id","acting_as","occupancy_id","occupancy_generation"] {org.insert(key.into(),claimed[key].clone());}
            {
                let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
                s.workspaces.entry(workspace_id.clone()).or_insert_with(||crate::manifest::ManifestWorkspace{
                    id:workspace_id.clone(),worktree_path:Some(worktree_path.clone()),..Default::default()
                });
            }
            Ok(MemberAdmission::Ready(MemberPlan{claim_guard,org,workspace_id,worktree_path}))
        }
        Err((ErrorCode::Internal,message))=>{
            state.lock().unwrap_or_else(|p|p.into_inner()).occupancy_launches.get_mut(uid).unwrap().reason=format!("{REASON}: {message}");
            persist(state)?;
            Ok(MemberAdmission::Deferred(state.lock().unwrap_or_else(|p|p.into_inner()).occupancy_launches[uid].public(crate::agent_state::unix_now())))
        }
        Err((_,message))=>{
            admission.fail(state,&message)?;
            Ok(MemberAdmission::Deferred(state.lock().unwrap_or_else(|p|p.into_inner()).occupancy_launches[uid].public(crate::agent_state::unix_now())))
        }
    }
}

pub(crate) fn tick(state:&Arc<Mutex<DaemonState>>) {
    if let Err((_,message))=load(state){eprintln!("cm occupancy queue: {message}");return;}
    let api_context=api(state).ok(); // capture store slot before any launch lock
    let cleanup:Vec<Launch>={let s=state.lock().unwrap_or_else(|p|p.into_inner());
        s.occupancy_launches.values().filter(|r|r.cleanup_pending).cloned().collect()};
    for record in cleanup {
        let lock=launch_lock(state,&record.uid);
        let Ok(_launch)=lock.try_lock() else {continue};
        if !state.lock().unwrap_or_else(|p|p.into_inner()).sessions.contains_key(&record.uid) {
            let _=record_cleanup(state,&record.uid,&record.request_id,record.launch_generation,record.claim.as_ref(),"retained process exit confirmed",true);
        }
    }
    let now=crate::agent_state::unix_now();
    let candidates:Vec<String>={let s=state.lock().unwrap_or_else(|p|p.into_inner());
        s.occupancy_launches.values().filter(|r|matches!(r.state.as_str(),"standby"|"admitting"))
            .map(|r|r.uid.clone()).collect()};
    let mut pending=Vec::new();
    for uid in candidates {
        let lock=launch_lock(state,&uid);
        // A spawn owns completion/expiry until it has either persisted or
        // stopped its process. Do not stall the heartbeat behind that work.
        let Ok(_launch)=lock.try_lock() else {continue};
        let expired={
            let mut s=state.lock().unwrap_or_else(|p|p.into_inner());
            let Some(r)=s.occupancy_launches.get_mut(&uid) else {continue};
            if !matches!(r.state.as_str(),"standby"|"admitting") {continue;}
            if now>=r.deadline {
                r.state="failed".into();
                r.reason="cancelled: timed out waiting for the API to admit the main session".into();
                r.release_pending=r.claim.as_ref().is_some_and(|c|c["occupancy_id"].is_number());
                true
            } else {pending.push(r.clone());false}
        };
        if expired {let _=persist(state);}
    }
    for record in pending {
        let _scope=caller_scope(record.caller_uid.as_deref());
        if let Err((code,message))=crate::control::methods::retry_occupancy_launch(state,&record) {
            if code != ErrorCode::Internal {
                if let Some(r)=state.lock().unwrap_or_else(|p|p.into_inner()).occupancy_launches.get_mut(&record.uid) {
                    r.state="failed".into();r.reason=message;
                }
                let _=persist(state);
            }
        }
    }
    let releases:Vec<Launch>={let s=state.lock().unwrap_or_else(|p|p.into_inner());s.occupancy_launches.values().filter(|r|r.release_pending).cloned().collect()};
    for record in releases {
        let lock=launch_lock(state,&record.uid);
        let Ok(_launch)=lock.try_lock() else {continue};
        let admission=Admission{record,key:"release-retry".into(),api_context:api_context.clone()};let _=admission.release(state);
    }
    // Refresh age/reason for connected viewers even while the hub stays down.
    let _=persist(state);
}
