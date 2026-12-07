// Lease-only split-brain fault test; fake PTY and scratch operator identity.
const fs=require('node:fs'), path=require('node:path'), net=require('node:net');
const {spawn}=require('node:child_process'), assert=require('node:assert/strict');
const {ownedProcesses,stopProcesses,removeScratch}=require('../../../scripts/antigravity/smoke-cleanup.cjs');
const ev=process.env.CM_AGY_EVIDENCE, scenario=process.env.CM_FORCE_SCENARIO||'commit';
const root=process.cwd(), tmp=fs.mkdtempSync(path.join(process.env.XDG_RUNTIME_DIR,'force-'));
const home=path.join(tmp,'home'), work=path.join(tmp,'work');
fs.mkdirSync(path.join(home,'.cm'),{recursive:true}); fs.mkdirSync(work);
const sock=path.join(home,'.cm/daemon.sock'), token='fake-operator', records=path.join(ev,'fake.jsonl');
const env={HOME:home,PATH:process.env.PATH,LANG:'C.UTF-8',TERM:'xterm-256color',XDG_RUNTIME_DIR:process.env.XDG_RUNTIME_DIR,TMPDIR:process.env.TMPDIR,CM_DAEMON_SOCKET:sock,CM_TUI_SOCKET:sock,CM_OPERATOR_TOKEN:token,CM_TEST_ATTACH_GATE:ev};
if(scenario==='abort')env.CM_TEST_ABORT_AFTER_CROSS='1';
if(scenario==='crash')env.CM_TEST_AFTER_CROSS_GATE=ev;
if(scenario==='persistfail')env.CM_TEST_OUTCOME_PERSIST_FAILURES='5';
if(scenario==='readretry'||scenario==='readfail'){
 env.CM_TEST_OUTCOME_READ_FAILURES=scenario==='readretry'?'4':'5';
 env.CM_TEST_OUTCOME_READ_RELEASE=path.join(ev,'read-release');
}
fs.writeFileSync(path.join(home,'.cm/daemon.toml'),`api_url = ""\napi_token = ""\nmcp_server_path = ${JSON.stringify(path.join(root,'mcp_server/server.py'))}\nmcp_proxy = false\n[scheduler]\nenabled = false\n`);
const log=fs.openSync(path.join(ev,'daemon.log'),'w');
const holder=spawn(process.env.CM_AGY_INITIAL_BINARY,[],{env,stdio:['ignore',log,log],detached:true});fs.closeSync(log);
const wait=ms=>new Promise(r=>setTimeout(r,ms)); let serial=0, attach=null;
async function until(f,label,seconds=60){const deadline=Date.now()+seconds*1000;while(Date.now()<deadline){try{const v=await f();if(v)return v;}catch{}await wait(50)}throw Error('timed out: '+label)}
function sendFrame(s,o){const b=Buffer.from(JSON.stringify(o)),h=Buffer.alloc(4);h.writeUInt32BE(b.length);s.write(Buffer.concat([h,b]));}
function rpc(method,params={}) {return new Promise((resolve,reject)=>{const s=net.connect(sock);let input=Buffer.alloc(0);const t=setTimeout(()=>{s.destroy();reject(Error('rpc timeout '+method));},45000);s.on('error',e=>{clearTimeout(t);reject(e)});s.on('data',chunk=>{input=Buffer.concat([input,chunk]);if(input.length>=4&&input.length>=4+input.readUInt32BE()){clearTimeout(t);const r=JSON.parse(input.subarray(4,4+input.readUInt32BE()));s.destroy();resolve(r)}});sendFrame(s,{id:'case-'+(++serial),caller:{token_id:token},method,params});});}
async function ok(m,p){const r=await rpc(m,p);assert.equal(r.ok,true,JSON.stringify(r));return r.result;}
function attachOpen(){return new Promise((resolve,reject)=>{const s=net.connect(sock);let input=Buffer.alloc(0);s.on('error',reject);s.on('data',function first(chunk){input=Buffer.concat([input,chunk]);if(input.length<4||input.length<4+input.readUInt32BE())return;const r=JSON.parse(input.subarray(4,4+input.readUInt32BE()));assert.equal(r.ok,true,JSON.stringify(r));s.removeListener('data',first);s.on('data',()=>{});resolve(s);});sendFrame(s,{id:'attach',caller:{token_id:token},method:'attach.direct',params:{uid:'ts-face-1'}});});}
(async()=>{
 await until(async()=>(await rpc('daemon.health')).ok,'brain ready');
 const before=await ok('daemon.health'); assert.equal(before.split,false);
 await ok('start_session',{uid:'ts-face-1',label:'fake shell',session_type:'bash',argv:[process.env.CM_AGY_PYTHON,path.join(root,'tests/fixtures/input-restart/fake-pty-agent.py'),records],working_dir:work,worktree_path:work,workspace_id:'ws-fake'});
 await until(()=>fs.existsSync(records+'.pid'),'PTY ready'); const pid=Number(fs.readFileSync(records+'.pid','utf8'));
 attach=await attachOpen();sendFrame(attach,{id:'attach',kind:'input',payload:{bytes:Buffer.from('TEST-ATTACH-BODY').toString('base64')}});
 await until(()=>fs.existsSync(path.join(ev,'attach-held')),'attach holds writer mutex');
 const key=rpc('send_key',{session_uids:['ts-face-1'],key:'left'}).then(r=>({response:r}),e=>({error:String(e)}));
 await until(async()=>{const h=await ok('daemon.health');return h.restart_writer.state.active.some(w=>w.uid==='ts-face-1'&&w.path==='write_key');},'send_key waiting behind attach');
 const normal=await rpc('daemon.restart',{binary_path:process.env.CM_AGY_CM_BINARY});assert.equal(normal.ok,false,JSON.stringify(normal));
 assert.match(JSON.stringify(normal),/quiescence not reached/);
 const forcedPromise=rpc('daemon.restart',{binary_path:process.env.CM_AGY_CM_BINARY,force:true}).then(r=>({response:r}),e=>({error:String(e)}));
 const after=await until(async()=>{const h=await ok('daemon.health');const r=h.restart_writer?.last_forced;const ready=['readretry','readfail'].includes(scenario)?!!h.restart_writer.outcome_read_error:r?.outcome==='committed';return ready&&h.reexec_generation>before.reexec_generation&&h;},'reexec classified or read error',120);
 let report=after.restart_writer.last_forced;
 assert.ok(report.attempt_id);assert.equal(report.holder_epoch,null);assert.equal(report.crossed,true);
 assert.equal(report.current,!['readretry','readfail'].includes(scenario));
 assert.ok(report.mutations.some(m=>m.uid==='ts-face-1'&&m.method==='send_key'&&m.kind==='mutation'&&Number.isFinite(m.age_ms)),JSON.stringify(report));
 assert.ok(report.writers.some(w=>w.uid==='ts-face-1'&&w.path==='write_and_stamp_operator'),JSON.stringify(report));
 let persistence=null;
 if(scenario==='readretry'){
   assert.equal(report.outcome,'pending');
   persistence=await until(async()=>{const h=await ok('daemon.health');return h.restart_writer.last_forced?.outcome==='committed'&&!h.restart_writer.outcome_read_error&&h;},'startup read recovered with captured attempt',45);
   report=persistence.restart_writer.last_forced;assert.equal(report.current,true);
   await until(()=>JSON.parse(fs.readFileSync(path.join(home,'.cm','restart-writer-report.json'),'utf8')).outcome==='committed','recovered outcome persisted');
 } else if(scenario==='readfail'){
   assert.equal(report.outcome,'pending');
   await until(()=>fs.readFileSync(path.join(ev,'daemon.log'),'utf8').includes('force outcome read failed after retries'),'startup read exhausted',40);
   persistence=await ok('daemon.health');assert.ok(persistence.restart_writer.outcome_read_error);
   assert.equal(persistence.restart_writer.last_forced.outcome,'pending');
   fs.writeFileSync(path.join(ev,'read-release'),'release');
 } else if(scenario==='persistfail'){
   persistence=await until(async()=>{const h=await ok('daemon.health');return h.restart_writer.outcome_persist_error&&h;},'outcome persistence exhausted',40);
   assert.equal(persistence.restart_writer.last_forced.outcome,'committed');assert.equal(persistence.restart_writer.last_forced.current,true);
   assert.equal(JSON.parse(fs.readFileSync(path.join(home,'.cm','restart-writer-report.json'),'utf8')).outcome,'pending');
 } else await until(()=>JSON.parse(fs.readFileSync(path.join(home,'.cm','restart-writer-report.json'),'utf8')).outcome==='committed','outcome persisted');
 const nextPromise=rpc('daemon.restart',{binary_path:process.env.CM_AGY_CM_BINARY}).then(r=>({response:r}),e=>({error:String(e)}));
 const historical=await until(async()=>{const h=await ok('daemon.health');return h.reexec_generation>after.reexec_generation&&h;},'second monolith reexec',120);
 assert.equal(historical.restart_writer.last_forced.attempt_id,report.attempt_id);
 assert.equal(historical.restart_writer.last_forced.outcome,['persistfail','readfail'].includes(scenario)?'uncertain':'committed');assert.equal(historical.restart_writer.last_forced.current,false);
 process.kill(holder.pid,0);process.kill(pid,0);void forcedPromise;void nextPromise;
 const forced={fired:true};
 fs.writeFileSync(path.join(ev,'force-barrier-receipt.json'),JSON.stringify({scenario,before,normal,forced,after,report,historical,persistence,holder_pid:holder.pid,pty_pid:pid},null,2));

 if(attach)attach.destroy();void key;
 console.log('PASS monolith '+scenario+': later B→B '+historical.restart_writer.last_forced.outcome+' and historical');
})().catch(e=>{console.error(e.stack);process.exitCode=1;}).finally(async()=>{if(attach)attach.destroy();const roots=[holder];const owned=ownedProcesses(roots);await stopProcesses(roots,owned,console.error);await removeScratch(tmp,console.error);});
