//! Process-free standby launches are sidebar metadata, never attach targets.
use super::*;
use serde_json::Value;

impl Workspace {
    pub(crate) fn standby_launch(&self)->Option<&Value> {
        self.org.as_ref()?.get("standby_launch")
    }
}

impl App {
    pub(crate) fn receive_occupancy_launches(&mut self,host:&cm_daemon::host_id::HostId,rows:&[Value]) {
        let focused_ws=self.active_workspace_index().and_then(|wi|self.workspaces.get(wi)).map(|w|w.id.clone());
        let focused_session=match self.cursor {
            Cursor::Session(wi,si)=>self.workspaces.get(wi).and_then(|w|w.sessions.get(si)).map(|s|session_key(&s.host_id,&s.uid)),
            _=>None,
        };
        let ids:HashSet<String>=rows.iter().filter_map(|r|r["uid"].as_str().map(str::to_owned)).collect();
        self.workspaces.retain(|w|w.host_id!=*host || w.standby_launch().is_none_or(|r|r["uid"].as_str().is_some_and(|uid|ids.contains(uid))));
        for row in rows {
            let Some(uid)=row["uid"].as_str() else {continue};
            let id=format!("standby:{}:{uid}",host.as_str());
            let age=row["age_s"].as_f64().unwrap_or(0.0).max(0.0) as u64;
            let name=format!("{} {age}s · {} · {}",row["state"].as_str().unwrap_or("standby"),
                row["reason"].as_str().unwrap_or("waiting for the API"),row["label"].as_str().unwrap_or(uid));
            let org=Some(serde_json::Map::from_iter([("standby_launch".into(),row.clone())]));
            if let Some(ws)=self.workspaces.iter_mut().find(|w|w.id==id) {
                ws.name=name;ws.org=org;ws.is_closed=false;
            }else{
                self.workspaces.push(Workspace{id,name,is_closed:false,is_cloud:false,repo_url:None,worktree_path:None,
                    main_repo_path:None,worker_vm:None,worker_zone:None,host_id:host.clone(),color:None,org,pinned:true,
                    sessions:Vec::new(),tombstones:Vec::new()});
            }
        }
        if let Some(key)=focused_session {
            if let Some((wi,si))=self.workspaces.iter().enumerate().find_map(|(wi,w)|w.sessions.iter().position(|s|s.host_id==key.0 && s.uid==key.1).map(|si|(wi,si))) {
                self.cursor=Cursor::Session(wi,si);
            }
        }else if let Some(id)=focused_ws {
            if let Some(wi)=self.workspaces.iter().position(|w|w.id==id){self.cursor=Cursor::Workspace(wi);}
        }
        self.clamp_cursor();self.needs_redraw=true;
    }

    pub(crate) fn cancel_standby_workspace(&mut self,wi:usize)->bool {
        let Some(ws)=self.workspaces.get(wi) else{return false};
        let Some(uid)=ws.standby_launch().and_then(|r|r["uid"].as_str()).map(str::to_owned) else{return false};
        let host=ws.host_id.clone();let pool=self.host_pool.clone();
        let _=std::thread::Builder::new().name("cancel-standby".into()).spawn(move||{
            let result=(||->anyhow::Result<()> {
                let socket=pool.for_host(&host)?.socket_path().ok_or_else(||anyhow::anyhow!("daemon socket unavailable"))?;
                crate::client_session::rpc_kill_session(&socket,&pool.operator_token_for(&host),&uid)
            })();
            if let Err(error)=result {eprintln!("cm-tui: standby cancellation is unconfirmed: {error}");}
        });
        self.set_status_msg("Standby cancellation requested; waiting for the host");
        true
    }
}
