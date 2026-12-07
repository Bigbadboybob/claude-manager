// Lease-only, credential-free fake Claude PTY on the real split daemon.
const fs=require('node:fs'), path=require('node:path'), net=require('node:net'), {spawn}=require('node:child_process'), assert=require('node:assert/strict');
const {ownedProcesses,stopProcesses,removeScratch}=require('../../../scripts/antigravity/smoke-cleanup.cjs');
const engine=process.env.CM_PLAIN_ENGINE||'claude-code', mode=process.env.CM_PLAIN_MODE||'queued';
const fault=process.env.CM_PLAIN_FAULT||'';
const crash=process.env.CM_PLAIN_CRASH==='1';
const monitorFault=process.env.CM_PLAIN_MONITOR_FAULT==='1';
const forceTest=process.env.CM_PLAIN_FORCE_TEST==='1';
const forceInside=process.env.CM_PLAIN_FORCE_INSIDE==='1';
const quietTest=process.env.CM_PLAIN_QUIET==='1';
const stallJob=process.env.CM_PLAIN_STALL_JOB==='1';
const unreceipted=process.env.CM_PLAIN_UNRECEIPTED==='1';
const slowPreflight=Number(process.env.CM_PLAIN_SLOW_PREFLIGHT_MS||0);
const maxWakeMs=Number(process.env.CM_PLAIN_MAX_WAKE_MS||0);
const model=engine==='codex'?'gpt-6.1-sol':'claude-opus-4-6';
const root=process.cwd(), ev=process.env.CM_AGY_EVIDENCE, tmp=fs.mkdtempSync(path.join(process.env.XDG_RUNTIME_DIR,'plain-'));
const home=path.join(tmp,'home'), work=path.join(tmp,'work');fs.mkdirSync(path.join(home,'.cm'),{recursive:true});fs.mkdirSync(work);
const sock=path.join(home,'.cm/daemon.sock'), token='fake-operator', records=path.join(ev,'fake-submissions.jsonl');
const base={HOME:home,PATH:process.env.PATH,LANG:'C.UTF-8',TERM:'xterm-256color',XDG_RUNTIME_DIR:process.env.XDG_RUNTIME_DIR,TMPDIR:process.env.TMPDIR,CM_DAEMON_SOCKET:sock,CM_TUI_SOCKET:sock,CM_OPERATOR_TOKEN:token};
if(quietTest)base.CM_FAKE_QUIET='1';
if(monitorFault)base.CM_PLAIN_MONITOR_FAULT='1';
if((mode==='mid'||forceTest)&&!forceInside) { base.LD_PRELOAD=process.env.CM_PLAIN_GATE_SO; base.CM_AGY_TEST_PTY_GATE=ev; if(fault) base.CM_PLAIN_FAULT=fault; if(forceTest)base.CM_PLAIN_FORCE_TEST='1'; }
if(forceInside)base.CM_TEST_INPUT_GATE=ev;
const preflightServer=slowPreflight?path.join(tmp,'slow-selftest.py'):path.join(root,'mcp_server/server.py');
if(slowPreflight)fs.writeFileSync(preflightServer,`import os, time\nif os.path.exists(${JSON.stringify(path.join(ev,'slow-preflight'))}): time.sleep(${slowPreflight/1000})\n`);
fs.writeFileSync(path.join(home,'.cm/daemon.toml'),`api_url = ""\napi_token = ""\nmcp_server_path = ${JSON.stringify(preflightServer)}\nmcp_proxy = false\n[scheduler]\nenabled = false\n`);
const log=fs.openSync(path.join(ev,'daemon.log'),'w');const holder=spawn(process.env.CM_AGY_HOLDER_BINARY,['--brain',process.env.CM_AGY_CM_BINARY],{env:base,stdio:['ignore',log,log],detached:true});fs.closeSync(log);
const wait=ms=>new Promise(r=>setTimeout(r,ms));
let sender=null;
async function until(f,label,seconds=60){const deadline=Date.now()+seconds*1000;while(Date.now()<deadline){try{const v=await f();if(v)return v;}catch{}await wait(50)}throw Error('timed out: '+label)}
let serial=0;
function rpc(method,params={}){return new Promise((resolve,reject)=>{const s=net.connect(sock),b=Buffer.from(JSON.stringify({id:'plain-'+(++serial),caller:{token_id:token},method,params})),h=Buffer.alloc(4);h.writeUInt32BE(b.length);let input=Buffer.alloc(0);const t=setTimeout(()=>{s.destroy();reject(Error('rpc timeout '+method));},30000);s.on('error',e=>{clearTimeout(t);reject(e)});s.on('data',chunk=>{input=Buffer.concat([input,chunk]);if(input.length>=4&&input.length>=4+input.readUInt32BE()){clearTimeout(t);const r=JSON.parse(input.subarray(4,4+input.readUInt32BE()));s.destroy();resolve(r);}});s.write(Buffer.concat([h,b]));});}
async function ok(m,p){const r=await rpc(m,p);assert.equal(r.ok,true,JSON.stringify(r));return r.result;}
(async()=>{
 await until(async()=>(await rpc('daemon.health')).ok,'brain ready');
 const before=await ok('daemon.health');assert.equal(before.split,true);
 const start=await ok('start_session',{uid:'ts-fade-1',label:'fake '+engine,session_type:unreceipted?'bash':engine,...(unreceipted?{}:{model,effort:'high'}),argv:[process.env.CM_AGY_PYTHON,path.join(root,'tests/fixtures/input-restart/fake-pty-agent.py'),records],working_dir:work,worktree_path:work,workspace_id:'ws-fake'});
 await until(()=>fs.existsSync(records+'.pid'),'fake PTY ready');
 const pid=Number(fs.readFileSync(records+'.pid','utf8'));
 if(mode==='queued'){const key=await ok('send_key',{session_uids:'ts-fade-1',key:'left'});assert.equal(key.sent,1);}
 const note=mode==='mid'?'SPLIT-MID-SUBMISSION-NOTE':'PLAIN-QUEUED-NOTE', t0=Date.now();
 if(unreceipted){
   const input=await rpc('send_input',{session_uid:'ts-fade-1',text:note});assert.equal(input.ok,false,JSON.stringify(input));
   await until(()=>fs.existsSync(path.join(ev,'body-written')),'unreceipted write held',10);
   const live=await ok('daemon.health');assert.ok(live.restart_writer.state.active.some(w=>w.uid==='ts-fade-1'&&w.kind==='pty_job'&&w.delivery_id===null),JSON.stringify(live.restart_writer));
   const first=await ok('daemon.restart',{binary_path:process.env.CM_AGY_CM_BINARY});assert.equal(first.accepted,true);
   const timeout=await until(async()=>{const h=await ok('daemon.health');return !h.restarting&&h.restart_writer.state.last_timeout.some(w=>w.uid==='ts-fade-1'&&w.kind==='pty_job')&&h;},'unreceipted writer freeze refused',35);
   const forced=await until(async()=>{const r=await rpc('daemon.restart',{binary_path:process.env.CM_AGY_CM_BINARY,force:true});if(r.ok)return r.result;if(!JSON.stringify(r).includes('restart_in_progress'))throw Error(JSON.stringify(r));return false;},'force admission after abort',20);assert.equal(forced.accepted,true);assert.equal(forced.writers_at_acceptance_informational,true);
   const next=await until(async()=>{const r=await rpc('daemon.health');return r.ok&&r.result.holder_epoch===before.holder_epoch+1&&r.result;},'forced new brain',60);
   const report=next.restart_writer.last_forced;assert.equal(report.holder_epoch,next.holder_epoch);assert.equal(report.attempt_id,forced.attempt_id);assert.equal(report.outcome,'uncertain');assert.ok(report.writers.some(w=>w.uid==='ts-fade-1'&&w.kind==='pty_job'&&w.delivery_id===null&&w.path),JSON.stringify(report));
   assert.ok(forced.writers_at_acceptance.some(w=>w.uid==='ts-fade-1'&&w.kind==='pty_job'));
   fs.writeFileSync(path.join(ev,'unreceipted-force.json'),JSON.stringify({input,first,timeout,forced,next,holder:holder.pid,fake_pid:pid},null,2));
   console.log('PASS unreceipted late PTY job blocks normal freeze; force reports and crosses it');return;
 }
 let accepted;
 if(crash||monitorFault){
   const out=fs.openSync(path.join(ev,'sender.log'),'w');
   sender=spawn(process.env.CM_AGY_PYTHON,[path.join(root,'tests/fixtures/input-restart/sender-monitor.py'),'ts-fade-1',note,ev],{cwd:root,env:{...base,CM_TUI_SESSION_ID:'ts-fade-1',PYTHONPATH:root},stdio:['ignore',out,out],detached:true});fs.closeSync(out);
   accepted=await until(()=>JSON.parse(fs.readFileSync(path.join(ev,'sender-accepted.json'),'utf8')),'sender auto-monitor registration',30);
   assert.ok(accepted.monitor.monitor_id,JSON.stringify(accepted));
 } else accepted=await ok('send_input',{session_uid:'ts-fade-1',text:note});
 assert.ok(accepted.delivery_id,JSON.stringify(accepted));const t1=Date.now();
 if(mode==='mid')await until(()=>fs.existsSync(path.join(ev,'body-written')),'body paused before Enter',30);
 if(forceTest&&!forceInside)await until(()=>fs.existsSync(path.join(ev,'worker-held')),'worker held before PTY write',30);
 const bodyAt=Date.now();
 if(stallJob){
   const receipt=await until(async()=>{const r=await ok('session.input_receipt',{session_uid:'ts-fade-1',delivery_id:accepted.delivery_id});return r.status==='uncertain'&&r;},'timed-out PTY job uncertainty',25);
   const args={session_uid:'ts-fade-1',delivery_id:accepted.delivery_id,expected_pid:receipt.pid,expected_incarnation:receipt.incarnation,inspected:true};
   const refused=await rpc('session.resolve_input_receipt',args);assert.equal(refused.ok,false);assert.match(JSON.stringify(refused),/PTY writer is still active/);
   fs.writeFileSync(path.join(ev,'release'),'continue');
   const resolved=await until(async()=>{const r=await rpc('session.resolve_input_receipt',args);return r.ok&&r.result;},'resolve after worker exits',15);
   assert.equal(resolved.status,'resolved');
   fs.writeFileSync(path.join(ev,'late-job-receipt.json'),JSON.stringify({accepted,receipt,refused,resolved},null,2));
   console.log('PASS unresolved while late PTY worker is active; resolution succeeds only after worker exits');return;
 }
 const control=process.env.CM_PLAIN_CONTROL==='1';
 if(slowPreflight)fs.writeFileSync(path.join(ev,'slow-preflight'),'1');
 const restart=control?{control:true}:crash?(process.kill(before.brain_pid,'SIGKILL'),{crash:'SIGKILL'}):await ok('daemon.restart',{binary_path:process.env.CM_AGY_CM_BINARY});const t2=Date.now();
 if(!control&&!crash)assert.equal(restart.accepted,true);
 let duringRestart=null;
 if(mode==='mid' && !control && !crash){
   // The deploy thread intentionally waits 300 ms after its RPC response
   // before entering quiescence. Keep the body gate closed past that point.
   await wait(700);
   const key=await rpc('send_key',{session_uids:'ts-fade-1',key:'left'});
   const input=await rpc('send_input',{session_uid:'ts-fade-1',text:'MUST-NOT-BE-ACCEPTED'});
   const interrupt=await rpc('session.interrupt',{session_uid:'ts-fade-1',request_id:'restart-interrupt-fixture',note:'stop'});
   for (const result of [key,input,interrupt]) {
     assert.equal(result.ok,false,JSON.stringify(result));assert.equal(result.error.code,'conflict');assert.match(result.error.message,/restart in progress; retry/);
   }
   duringRestart={key,input,interrupt};
 }
 let timeoutHealth=null, forceRestart=null;
 if(forceTest||forceInside){
   timeoutHealth=await until(async()=>{const h=await ok('daemon.health');return !h.restarting&&h.restart_input?.last_timeout_sessions?.includes('ts-fade-1')&&h;},'drain timeout reported by daemon.health',35);
   forceRestart=await ok('daemon.restart',{binary_path:process.env.CM_AGY_CM_BINARY,force:true});
   assert.equal(forceRestart.accepted,true);
 }
 if(mode==='mid'&&!forceTest&&!forceInside)fs.writeFileSync(path.join(ev,'release'),'continue');
 let earlyMonitor=null, startupInput=null;
 if(crash&&slowPreflight&&maxWakeMs){
   earlyMonitor=await until(()=>JSON.parse(fs.readFileSync(path.join(ev,'sender-monitor-result.json'),'utf8')),'early sender monitor',90);
   startupInput=await rpc('send_input',{session_uid:'ts-fade-1',text:'MUST-NOT-BE-ACCEPTED'});
   assert.equal(startupInput.ok,false,JSON.stringify(startupInput));
   assert.equal(startupInput.error.code,'conflict');assert.match(startupInput.error.message,/startup in progress/);
 }
 const h=control?before:await until(async()=>{const r=await rpc('daemon.health');return r.ok&&r.result.holder_epoch===before.holder_epoch+1&&r.result;},'new brain',90);
 if(!control){assert.notEqual(h.brain_pid,before.brain_pid);process.kill(holder.pid,0);process.kill(pid,0);}
 const initial={writerForceReport:h.restart_writer?.last_forced,old_brain:before.brain_pid,new_brain:h.brain_pid,holder:holder.pid,fake_pid:pid,start,accepted,restart,duringRestart,timeoutHealth,forceRestart,times:{send_started:t0,send_accepted:t1,restart_accepted:t2,body_written:mode==='mid'?bodyAt:null},uid:'ts-fade-1',note,engine,mode};
 fs.writeFileSync(path.join(ev,'plain-receipt.json'),JSON.stringify(initial,null,2));
 if(forceTest||forceInside){
   if(forceInside) {
     assert.equal(h.restart_writer.last_forced?.holder_epoch,h.holder_epoch);
     assert.equal(h.restart_writer.last_forced?.attempt_id,forceRestart.attempt_id);
     assert.equal(h.restart_writer.last_forced?.outcome,'uncertain');
     assert.equal(forceRestart.writers_at_acceptance_informational,true);
     assert.ok(h.restart_writer.last_forced?.writers.some(w=>w.uid==='ts-fade-1' && w.delivery_id===accepted.delivery_id && w.path && w.kind && Number.isFinite(w.age_ms)),JSON.stringify(h.restart_writer));
     assert.ok(forceRestart.writers_at_acceptance.some(w=>w.uid==='ts-fade-1' && w.delivery_id===accepted.delivery_id),JSON.stringify(forceRestart));
   }
   const receipt=await ok('session.input_receipt',{session_uid:'ts-fade-1',delivery_id:accepted.delivery_id});
   assert.equal(receipt.status,'uncertain');
   assert.equal(fs.existsSync(records),false,'forced restart must not submit or replay body');
   fs.writeFileSync(path.join(ev,'force-receipt.json'),JSON.stringify({...initial,receipt},null,2));
   console.log('PASS timeout visible in health; forced restart retains uncertainty without replay');return;
 }
 if(fault||crash){
   await wait(4000);
   const chunks=fs.readFileSync(records+'.bytes.jsonl','utf8').trim().split('\n').filter(Boolean).map(JSON.parse);
   const bytes=Buffer.concat(chunks.map(x=>Buffer.from(x.hex,'hex')));
   const lines=fs.existsSync(records)?fs.readFileSync(records,'utf8').trim().split('\n').filter(Boolean).map(JSON.parse):[];
   assert.equal(lines.filter(x=>x.body.includes(note)).length,0,JSON.stringify(lines));
   assert.equal(bytes.includes(Buffer.from('\x1b[13u')),false,'injected failure must prevent Enter');
   assert.equal(bytes.includes(Buffer.from(note)),fault==='enter'||crash);
   const receipt=await ok('session.input_receipt',{session_uid:'ts-fade-1',delivery_id:accepted.delivery_id});
   assert.equal(receipt.status,'uncertain',JSON.stringify(receipt));
   let secondRestart=null;
   if(fault&&!control){
     const accepted2=await ok('daemon.restart',{binary_path:process.env.CM_AGY_CM_BINARY});
     assert.equal(accepted2.accepted,true);
     const health2=await until(async()=>{const r=await rpc('daemon.health');return r.ok&&r.result.holder_epoch===h.holder_epoch+1&&r.result;},'second brain restart',90);
     const receipt2=await ok('session.input_receipt',{session_uid:'ts-fade-1',delivery_id:accepted.delivery_id});
     assert.equal(receipt2.status,'uncertain');await wait(2000);
     assert.deepEqual(fs.readFileSync(records+'.bytes.jsonl','utf8').trim().split('\n').filter(Boolean).map(JSON.parse),chunks,'no new PTY bytes after second restart');
     secondRestart={accepted:accepted2,brain:health2.brain_pid,receipt:receipt2};
   }
   const listing=await ok('list_sessions',{}),row=listing.find(x=>x.session_uid==='ts-fade-1');
   assert.ok(row.uncertain_inputs.items.some(x=>x.id===accepted.delivery_id&&x.status==='uncertain'));
   let resolution=null;
   if(fault&&!control){
     const args={session_uid:'ts-fade-1',delivery_id:accepted.delivery_id,expected_pid:receipt.pid,expected_incarnation:receipt.incarnation,inspected:true};
     const refused=await rpc('session.resolve_input_receipt',{...args,expected_pid:receipt.pid+1});assert.equal(refused.ok,false);
     const resolved=await ok('session.resolve_input_receipt',args);assert.equal(resolved.status,'resolved');
     const after=(await ok('list_sessions',{})).find(x=>x.session_uid==='ts-fade-1');
     assert.equal(after.uncertain_inputs.items.some(x=>x.id===accepted.delivery_id),false);
     resolution={refused,resolved};
   }
   let monitor=null;
   if(crash||monitorFault){monitor=earlyMonitor||await until(()=>JSON.parse(fs.readFileSync(path.join(ev,'sender-monitor-result.json'),'utf8')),'sender monitor uncertainty',90);assert.equal(monitor.result.input_delivery.id,accepted.delivery_id);assert.equal(monitor.result.input_delivery.status,'uncertain');assert.equal(monitor.event.id,'monitor:'+accepted.monitor.monitor_id);if(monitorFault){assert.equal(monitor.event.status,'observed');assert.deepEqual(monitor.native_events,['monitor:'+accepted.monitor.monitor_id]);}console.log('uncertain wake publication latency_ms='+(monitor.observed_at_ms-t2));}
   fs.writeFileSync(path.join(ev,'fault-receipt.json'),JSON.stringify({...initial,fault,crash,chunks,submissions:lines,receipt,secondRestart,listing:row,resolution,monitor,startupInput},null,2));
   if(crash&&maxWakeMs)assert.ok(monitor.observed_at_ms-t2<=maxWakeMs,`wake publication took ${monitor.observed_at_ms-t2}ms (limit ${maxWakeMs}ms)`);
   console.log('OBSERVED '+(crash?'brain crash':fault)+': uncertain receipt retained; no replay observed');return;
 }
 const submitted=await until(()=>{try{const lines=fs.readFileSync(records,'utf8').trim().split('\n').filter(Boolean).map(JSON.parse);return lines.filter(x=>x.body.includes(note));}catch{return false}},'fake Claude submission',30);
 if(quietTest){
   await wait(12000);
   const chunks=fs.readFileSync(records+'.bytes.jsonl','utf8').trim().split('\n').filter(Boolean).map(JSON.parse);
   const bytes=Buffer.concat(chunks.map(x=>Buffer.from(x.hex,'hex')));
   const enters=bytes.toString('latin1').split('\x1b[13u').length-1;
   assert.equal(enters,1,`quiet PTY received ${enters} Enter sequences`);
   fs.writeFileSync(path.join(ev,'quiet-receipt.json'),JSON.stringify({...initial,chunks,enters},null,2));
   console.log('PASS quiet PTY received one Enter without retry');return;
 }
 await wait(3000);const lines=fs.readFileSync(records,'utf8').trim().split('\n').filter(Boolean).map(JSON.parse), matches=lines.filter(x=>x.body.includes(note));
 assert.equal(matches.length,1,JSON.stringify(matches));assert.equal(matches[0].pid,pid);
 const receipt=await until(async()=>{const r=await ok('session.input_receipt',{session_uid:'ts-fade-1',delivery_id:accepted.delivery_id});return r.status==='written'&&r;},'PTY write receipt',20);
 fs.writeFileSync(path.join(ev,'plain-receipt.json'),JSON.stringify({...initial,submissions:lines,receipt},null,2));
 console.log('PASS fake '+engine+' '+mode+' note submitted once; gap_ms='+(t2-t1));
})().catch(e=>{console.error(e.stack);process.exitCode=1;}).finally(async()=>{const roots=[holder,...(sender?[sender]:[])];const owned=ownedProcesses(roots);await stopProcesses(roots,owned,console.error);await removeScratch(tmp,console.error);});
