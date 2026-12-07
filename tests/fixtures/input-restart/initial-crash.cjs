// Scratch-only launch prompt crash regression, using the real MCP sender monitor.
const fs=require('node:fs'), path=require('node:path'), net=require('node:net'), {spawn}=require('node:child_process'), assert=require('node:assert/strict');
const {ownedProcesses,stopProcesses,removeScratch}=require('../../../scripts/antigravity/smoke-cleanup.cjs');
const root=process.cwd(), ev=process.env.CM_AGY_EVIDENCE, tmp=fs.mkdtempSync(path.join(process.env.XDG_RUNTIME_DIR,'init-'));
const home=path.join(tmp,'home'), work=path.join(tmp,'work'), bin=path.join(tmp,'bin');
fs.mkdirSync(path.join(home,'.cm'),{recursive:true});fs.mkdirSync(work);fs.mkdirSync(bin);
const sock=path.join(home,'.cm/daemon.sock'), token='fake-operator', records=path.join(ev,'initial-submissions.jsonl');
const quote=s=>"'"+s.replaceAll("'", "'\\''")+"'";
fs.writeFileSync(path.join(bin,'claude'),`#!/bin/sh\nexec ${quote(process.env.CM_AGY_PYTHON)} ${quote(path.join(root,'tests/fixtures/input-restart/fake-pty-agent.py'))} ${quote(records)}\n`,{mode:0o755});
const base={HOME:home,PATH:bin+':'+process.env.PATH,LANG:'C.UTF-8',TERM:'xterm-256color',XDG_RUNTIME_DIR:process.env.XDG_RUNTIME_DIR,TMPDIR:process.env.TMPDIR,CM_DAEMON_SOCKET:sock,CM_TUI_SOCKET:sock,CM_OPERATOR_TOKEN:token,LD_PRELOAD:process.env.CM_PLAIN_GATE_SO,CM_AGY_TEST_PTY_GATE:ev};
fs.writeFileSync(path.join(home,'.cm/daemon.toml'),`api_url = ""\napi_token = ""\nmcp_server_path = ${JSON.stringify(path.join(root,'mcp_server/server.py'))}\nmcp_proxy = false\n[scheduler]\nenabled = false\n`);
const fd=fs.openSync(path.join(ev,'daemon.log'),'w');const holder=spawn(process.env.CM_AGY_HOLDER_BINARY,['--brain',process.env.CM_AGY_CM_BINARY],{env:base,stdio:['ignore',fd,fd],detached:true});fs.closeSync(fd);
const wait=ms=>new Promise(r=>setTimeout(r,ms));let serial=0,sender=null;
async function until(f,label,seconds=60){const deadline=Date.now()+seconds*1000;while(Date.now()<deadline){try{const v=await f();if(v)return v;}catch{}await wait(50)}throw Error('timed out: '+label)}
function rpc(method,params={}){return new Promise((resolve,reject)=>{const s=net.connect(sock),b=Buffer.from(JSON.stringify({id:'initial-'+(++serial),caller:{token_id:token},method,params})),h=Buffer.alloc(4);h.writeUInt32BE(b.length);let input=Buffer.alloc(0);const t=setTimeout(()=>{s.destroy();reject(Error('rpc timeout '+method));},30000);s.on('error',e=>{clearTimeout(t);reject(e)});s.on('data',chunk=>{input=Buffer.concat([input,chunk]);if(input.length>=4&&input.length>=4+input.readUInt32BE()){clearTimeout(t);const r=JSON.parse(input.subarray(4,4+input.readUInt32BE()));s.destroy();resolve(r);}});s.write(Buffer.concat([h,b]));});}
async function ok(m,p){const r=await rpc(m,p);assert.equal(r.ok,true,JSON.stringify(r));return r.result;}
(async()=>{
 await until(async()=>(await rpc('daemon.health')).ok,'brain ready');const before=await ok('daemon.health');
 await ok('start_session',{uid:'ts-fade-9',label:'scratch sender',session_type:'bash',argv:['/bin/sleep','240'],working_dir:work,worktree_path:work,workspace_id:'ws-fake'});
 const out=fs.openSync(path.join(ev,'sender.log'),'w');
 sender=spawn(process.env.CM_AGY_PYTHON,[path.join(root,'tests/fixtures/input-restart/initial-sender.py'),'SPLIT-MID-SUBMISSION-NOTE',ev],{cwd:root,env:{...base,CM_TUI_SESSION_ID:'ts-fade-9',PYTHONPATH:root},stdio:['ignore',out,out],detached:true});fs.closeSync(out);
 const accepted=await until(()=>JSON.parse(fs.readFileSync(path.join(ev,'initial-accepted.json'),'utf8')),'initial accepted',60);
 assert.ok(accepted.session_uid&&accepted.prompt_delivery?.id&&accepted.monitor?.monitor_id,JSON.stringify(accepted));
 await until(()=>fs.existsSync(path.join(ev,'body-written')),'initial body gate',60);
 const child=Number(fs.readFileSync(records+'.pid','utf8'));process.kill(before.brain_pid,'SIGKILL');
 const after=await until(async()=>{const r=await rpc('daemon.health');return r.ok&&r.result.holder_epoch===before.holder_epoch+1&&r.result;},'new brain',90);
 assert.notEqual(after.brain_pid,before.brain_pid);process.kill(child,0);process.kill(holder.pid,0);
 const receipt=await ok('session.input_receipt',{session_uid:accepted.session_uid,delivery_id:accepted.prompt_delivery.id});assert.equal(receipt.status,'uncertain');
 const rows=await ok('list_sessions',{}),row=rows.find(x=>x.session_uid===accepted.session_uid);assert.ok(row.uncertain_inputs.items.some(x=>x.id===receipt.id));
 const monitor=await until(()=>JSON.parse(fs.readFileSync(path.join(ev,'initial-monitor.json'),'utf8')),'original sender launch monitor',60);
 assert.equal(monitor.result.prompt_delivery.reason,'input_uncertain',JSON.stringify(monitor));
 assert.equal(monitor.result.prompt_delivery.input_delivery.id,receipt.id);
 await wait(3000);assert.equal(fs.existsSync(records),false,'no Enter or replay');
 fs.writeFileSync(path.join(ev,'initial-crash-receipt.json'),JSON.stringify({accepted,old_brain:before.brain_pid,new_brain:after.brain_pid,holder:holder.pid,child,receipt,listing:row,monitor},null,2));
 console.log('PASS initial prompt mid-body crash: original sender monitor and listing report uncertainty; no replay');
})().catch(e=>{console.error(e.stack);process.exitCode=1;}).finally(async()=>{const roots=[holder,...(sender?[sender]:[])];const owned=ownedProcesses(roots);await stopProcesses(roots,owned,console.error);await removeScratch(tmp,console.error);});
