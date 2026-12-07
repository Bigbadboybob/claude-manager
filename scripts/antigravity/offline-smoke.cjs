// Run only via offline-smoke.sh, on an authorized Python runtime lane.
const fs = require('node:fs'), path = require('node:path'), net = require('node:net'), crypto = require('node:crypto');
const {spawn, execFileSync} = require('node:child_process');
const assert = require('node:assert/strict');
const {ownedProcesses, stopProcesses, removeScratch} = require('./smoke-cleanup.cjs');
const repo = process.cwd();
const scratch = fs.mkdtempSync(path.join(process.env.XDG_RUNTIME_DIR,'smoke-'));
const evidence = process.env.CM_AGY_EVIDENCE;
const home = path.join(scratch,'home'), work = path.join(scratch,'work');
fs.writeFileSync(path.join(scratch,'OWNER.md'),'session: AG-Slice1 runtime\ncreated: 2026-12-01\npurpose: disposable scratch daemon HOME and worktree\nkeep: nothing\ndelete-after: this smoke exits\n');
fs.mkdirSync(path.join(home,'.cm'),{recursive:true});
fs.mkdirSync(path.join(home,'.gemini/antigravity-cli/cache'),{recursive:true});
fs.mkdirSync(work);
execFileSync('git',['init','-q',work]);
fs.writeFileSync(path.join(home,'.gemini/antigravity-cli/settings.json'),JSON.stringify({modelProvider:'gemini'}));
// Fixture applies only to the throwaway fake-key HOME. Production CM never accepts terms.
fs.writeFileSync(path.join(home,'.gemini/antigravity-cli/cache/onboarding.json'),JSON.stringify({onboardingComplete:true,consumerOnboardingComplete:true,enterpriseOnboardingComplete:true}));
const children = [], sockets = [], captures = new Map();
let passed=0, failed=0;
function check(label, fn){ try{fn();passed++;console.log('PASS: '+label);}catch(error){failed++;throw error;} }
const wait = ms => new Promise(r => setTimeout(r,ms));
async function until(fn, label, seconds=75) {
  const deadline=Date.now()+seconds*1000;
  while(Date.now()<deadline){ const value=await fn(); if(value)return value; await wait(100); }
  throw Error('timed out: '+label);
}
function hasPong(value, uid){
  if(typeof value==='string'){
    const text=value.trim();
    try{return hasPong(JSON.parse(text),uid);}catch{}
    // Real agy wraps an MCP result before returning it to the model. The
    // timestamps are presentation-only; parse the JSON body and keep
    // the own-uid comparison strict.
    const wrapped=text.match(/^Created At:[^\r\n]*\r?\nCompleted At:[^\r\n]*\r?\n([\s\S]*)$/);
    if(!wrapped)return false;
    try{return hasPong(JSON.parse(wrapped[1].trim()),uid);}catch{return false;}
  }
  if(!value||typeof value!=='object')return false;
  return (value.pong===true&&value.uid===uid)||Object.values(value).some(v=>hasPong(v,uid));
}
let serial=0;
function frame(value){ const body=Buffer.from(JSON.stringify(value)), header=Buffer.alloc(4);header.writeUInt32BE(body.length);return Buffer.concat([header,body]); }
function client(socketPath){
  const socket=net.connect(socketPath), messages=[], waiting=[];
  sockets.push(socket); let buffer=Buffer.alloc(0), closedError=null;
  socket.on('data',chunk=>{buffer=Buffer.concat([buffer,chunk]);while(buffer.length>=4&&buffer.length>=buffer.readUInt32BE(0)+4){const len=buffer.readUInt32BE(0);const message=JSON.parse(buffer.subarray(4,len+4));buffer=buffer.subarray(len+4);if(waiting.length)waiting.shift().resolve(message);else messages.push(message);}});
  const close=error=>{closedError ||= error;for(const waiter of waiting.splice(0))waiter.reject(closedError);};
  socket.on('error',close);
  socket.on('close',()=>close(Error('socket closed')));
  // RPCs have a deadline. Attach data can be quiet while a model/MCP server
  // starts; null keeps that read pending until a frame or socket close.
  return {socket, next:(timeoutMs=10000)=>messages.length?Promise.resolve(messages.shift()):closedError?Promise.reject(closedError):new Promise((resolve,reject)=>{
    let timer;
    const item={resolve:message=>{clearTimeout(timer);resolve(message);},reject:error=>{clearTimeout(timer);reject(error);}};
    if(timeoutMs!==null)timer=setTimeout(()=>{const at=waiting.indexOf(item);if(at>=0)waiting.splice(at,1);item.reject(Error('socket response timeout'));},timeoutMs);
    waiting.push(item);
  })};
}
const socketPath=path.join(home,'.cm/daemon.sock');
const operator={token_id:'offline-smoke-operator'};
async function rpc(method,params,caller=operator){
  const c=client(socketPath);c.socket.write(frame({id:'smoke-'+(++serial),caller,method,params}));
  try{return await c.next(method === 'session.interrupt' ? 25000 : 10000);}finally{c.socket.destroy();}
}
async function ok(method,params,caller){const response=await rpc(method,params,caller);assert.equal(response.ok,true,JSON.stringify(response));return response.result;}
function launch(program,args,env,log){
  const out=fs.openSync(path.join(evidence,log),'w');
  const child=spawn(program,args,{env,stdio:['ignore',out,out],detached:true});fs.closeSync(out);children.push(child);return child;
}
(async()=>{
  // No inherited credentials, CM identity, IPC variables or Google configuration.
  const base={HOME:home,PATH:process.env.PATH,LANG:'C.UTF-8',TERM:'xterm-256color',
    XDG_RUNTIME_DIR:process.env.XDG_RUNTIME_DIR,TMPDIR:process.env.TMPDIR,
    XDG_CACHE_HOME:process.env.XDG_CACHE_HOME,XDG_CONFIG_HOME:process.env.XDG_CONFIG_HOME,XDG_DATA_HOME:process.env.XDG_DATA_HOME,
    PYTHONPYCACHEPREFIX:process.env.PYTHONPYCACHEPREFIX,
    // Fail external proxy-aware requests locally. The lane supplies any OS
    // egress restriction; this runner needs no namespace privileges.
    HTTP_PROXY:'http://127.0.0.1:9',HTTPS_PROXY:'http://127.0.0.1:9',ALL_PROXY:'http://127.0.0.1:9',
    NO_PROXY:'127.0.0.1,localhost,::1',AGY_SMOKE_EVIDENCE:evidence};
  launch(process.execPath,[path.join(repo,'scripts/antigravity/fake-model.cjs')],base,'fake-model.log');
  const port=await until(()=>{try{return fs.readFileSync(path.join(evidence,'model-port'),'utf8');}catch{return false;}},'fake-model port');
  const config=path.join(home,'.cm/daemon.toml');
  const configText=enabled=>`api_url = ""\napi_token = ""\nmcp_server_path = ${JSON.stringify(path.join(repo,'mcp_server/server.py'))}\nmcp_proxy = false\n[scheduler]\nenabled = false\n[antigravity]\nenabled = ${enabled}\nbinary = ${JSON.stringify(process.env.CM_AGY_BINARY)}\n`;
  fs.writeFileSync(config,configText(false));
  launch(process.env.CM_AGY_CM_BINARY,[],{...base,
    GEMINI_API_KEY:'fake-offline-key',GOOGLE_GEMINI_BASE_URL:'http://127.0.0.1:'+port,
    AGY_CLI_DISABLE_AUTO_UPDATE:'true',CM_OPERATOR_TOKEN:operator.token_id,
    CM_DAEMON_SOCKET:socketPath,CM_TUI_SOCKET:socketPath,CM_DAEMON_CONFIG:config},'daemon.log');
  await until(()=>fs.existsSync(socketPath),'scratch daemon socket');
  // Bootstrap a caller without a planning API, DB or pre-existing sessions.
  await ok('start_session',{uid:'ts-aa-1',label:'smoke caller',session_type:'bash',argv:['/bin/sleep','240'],working_dir:work,worktree_path:work,workspace_id:'ws-smoke'});
  const caller={session_uid:'ts-aa-1'};
  const disabled=await rpc('mcp_start_session',{type:'antigravity',label:'disabled'},caller);
  check('host switch refuses spawn',()=>{assert.equal(disabled.ok,false);assert.match(disabled.error.message,/antigravity is disabled/);});
  fs.writeFileSync(config,configText(true));await ok('daemon.reload_config',{});
  const sessions=[];
  for(const label of ['agy one','agy two']){
    const launched=await ok('mcp_start_session',{type:'antigravity',label,prompt:'CALLMCP: call CM ping once and print the result'},caller);
    sessions.push(launched.session_uid);
    const ticket=await ok('session.attach',{uid:launched.session_uid});
    const c=client(ticket.attach_addr);c.socket.write(frame({id:'attach-'+serial,caller:operator,method:'attach.open',params:{ticket:ticket.attach_ticket,cols:120,rows:40}}));
    const response=await c.next();check('fresh spawn and attach '+launched.session_uid,()=>assert.equal(response.ok,true,JSON.stringify(response)));
    const ptyFile=path.join(evidence,launched.session_uid+'.pty');
    const capture={bytes:0,frames:0,last_frame_utc:null,ended:false,error:null};
    captures.set(launched.session_uid,capture);
    // Drain attach output while agy runs, to verify the same transport the TUI uses.
    (async()=>{while(!c.socket.destroyed){
      const message=await c.next(null);
      capture.frames++;capture.last_frame_utc=new Date().toISOString();
      if(message.kind==='data'){const bytes=Buffer.from(message.payload.bytes,'base64');fs.appendFileSync(ptyFile,bytes);capture.bytes+=bytes.length;}
      if(message.kind==='error')throw Error(JSON.stringify(message.payload));
      if(message.kind==='end'){capture.ended=true;break;}
    }})().catch(error=>{if(!cleaning){capture.error=error.message;console.error('attach capture '+launched.session_uid+': '+error.message);}});
  }
  const rows=await until(async()=>{
    const rows=await ok('list_sessions',{},caller);
    const mine=sessions.map(uid=>rows.find(row=>row.session_uid===uid));
    return mine.every(row=>row&&row.transcript_path)?mine:false;
  },'two hook-bound transcripts');
  check('same-worktree sessions bind different conversations',()=>assert.notEqual(rows[0].transcript_path,rows[1].transcript_path));
  for(const row of rows){
    assert.equal(row.type,'antigravity');
    assert.match(row.transcript_path,/brain\/[0-9a-f-]+\/\.system_generated\/logs\/transcript_full\.jsonl$/);
    await until(()=>{try{return fs.readFileSync(path.join(evidence,'tool-results.jsonl'),'utf8').trim().split('\n').some(line=>hasPong(JSON.parse(line),row.session_uid));}catch{return false;}},'MCP ping uid '+row.session_uid);
    check('real CM MCP ping returns own uid '+row.session_uid,()=>{});
    await until(()=>{try{return fs.readFileSync(row.transcript_path,'utf8').includes('CM offline smoke complete');}catch{return false;}},'completed fake model turn');
    let renderedBytes=-1;
    const rendered=await until(()=>{
      const capture=captures.get(row.session_uid);
      if(capture.error)throw Error('attach capture failed: '+capture.error);
      if(capture.bytes===renderedBytes || !fs.existsSync(path.join(evidence,row.session_uid+'.pty')))return false;
      renderedBytes=capture.bytes;
      const text=execFileSync(process.execPath,[path.join(repo,'scripts/antigravity/screen.cjs'),path.join(evidence,row.session_uid+'.pty'),'120','40'],{encoding:'utf8'});
      return text.includes('CM offline smoke complete')?text:false;
    },'attached terminal reply '+row.session_uid);
    check('attached terminal renders reply '+row.session_uid,()=>assert.match(rendered,/CM offline smoke complete/));fs.writeFileSync(path.join(evidence,row.session_uid+'.screen.txt'),rendered);
    const forged=await rpc('session.agent_report',{session_uid:row.session_uid,kind:'antigravity_hook',event:'Stop',payload:{conversationId:row.transcript_id,transcriptPath:'/tmp/forged.jsonl',workspacePaths:[work]}},{session_uid:row.session_uid});
    check('forged transcript path refused '+row.session_uid,()=>{assert.equal(forged.ok,false);assert.match(forged.error.message,/exact conversation/);});
  }
  // Publish through CM's durable queue in this isolated HOME. The real
  // MCP child must submit through agentapi and observe its inbound marker.
  for(const row of rows){
    const id='offline-wake-'+row.session_uid, marker='[cm-offline '+row.session_uid+']';
    const publish='import sys; from mcp_server.notifications import Queue; Queue(sys.argv[1]).publish(sys.argv[2], "test", sys.argv[3], sys.argv[4])';
    execFileSync('python3',['-c',publish,row.session_uid,id,marker+' wake',marker],{env:base,cwd:repo});
    const hash=x=>crypto.createHash('sha256').update(x).digest('hex');
    const eventPath=path.join(home,'.cm/notifications',hash(row.session_uid),hash(id)+'.json');
    const event=await until(()=>{try{const x=JSON.parse(fs.readFileSync(eventPath));return x.status==='observed'&&x;}catch{return false;}},'native wake observation '+row.session_uid,45);
    check('native wake observed exactly once '+row.session_uid,()=>{
      assert.equal(event.recipient,row.session_uid);
      assert.equal(event.binding.conversation_id,row.transcript_id);
      const text=fs.readFileSync(row.transcript_path,'utf8');
      assert.equal(text.split(marker).length-1,1);
    });
  }
  const people=await ok('messaging.people',{}, {session_uid:rows[0].session_uid});
  const personFor=uid=>people.items.find(p=>p.session_uid===uid)?.id;
  assert.ok(personFor(rows[0].session_uid)); assert.ok(personFor(rows[1].session_uid));
  const hash=x=>crypto.createHash('sha256').update(x).digest('hex');
  async function chatWake(recipient, label){
    const dir=path.join(home,'.cm/notifications',hash(recipient.session_uid));
    const event=await until(()=>{
      try{return fs.readdirSync(dir).filter(n=>n.endsWith('.json')&&n!=='transport.json')
        .map(n=>JSON.parse(fs.readFileSync(path.join(dir,n))))
        .find(e=>e.source==='chat'&&e.status==='observed');}catch{return false;}
    },label,50);
    const text=fs.readFileSync(recipient.transcript_path,'utf8');
    check(label,()=>assert.equal(text.split(event.marker).length-1,1));
  }
  await ok('messaging.send',{dm:personFor(rows[1].session_uid),name:'Smoke-A',body:'idle DM',request_id:'offline-dm-idle'}, {session_uid:rows[0].session_uid});
  await chatWake(rows[1],'idle DM wakes recipient exactly once');
  fs.writeFileSync(path.join(evidence,'delay-next-model'),'yes');
  await ok('send_input',{session_uid:rows[0].session_uid,text:'Busy turn for notification test'},caller);
  await until(()=>fs.existsSync(path.join(evidence,'model-delayed')),'busy fake model');
  await ok('messaging.send',{dm:personFor(rows[0].session_uid),name:'Smoke-B',body:'busy DM',request_id:'offline-dm-busy'}, {session_uid:rows[1].session_uid});
  await chatWake(rows[0],'busy DM wakes recipient exactly once');
  const monitorCode=`import asyncio, json, sys
from mcp_server import async_monitor
async def main():
    result=async_monitor.register_monitor([sys.argv[1]], until="turn_end", timeout_s=60)
    print(json.dumps(result), flush=True)
    await asyncio.sleep(75)
asyncio.run(main())`;
  const monitorChild=spawn('python3',['-u','-c',monitorCode,rows[1].session_uid],{
    env:{...base,CM_TUI_SESSION_ID:rows[1].session_uid,CM_DAEMON_SOCKET:socketPath,CM_TUI_SOCKET:socketPath},
    stdio:['ignore','pipe','ignore'],detached:true});
  children.push(monitorChild);
  let monitorOutput=''; monitorChild.stdout.on('data',chunk=>monitorOutput+=chunk);
  const registered=await until(()=>{try{return JSON.parse(monitorOutput.trim());}catch{return false;}},'monitor registered',15);
  check('turn monitor registers for agy',()=>assert.ok(registered.monitor_id));
  await ok('send_input',{session_uid:rows[1].session_uid,text:'Monitored next turn'},caller);
  const monitorEventPath=path.join(home,'.cm/notifications',hash(rows[1].session_uid),hash('monitor:'+registered.monitor_id)+'.json');
  const monitorEvent=await until(()=>{try{const e=JSON.parse(fs.readFileSync(monitorEventPath));return e.status==='observed'&&e;}catch{return false;}},'monitor notification observed',65);
  check('monitor result wakes its agy caller once',()=>{
    assert.equal(monitorEvent.recipient,rows[1].session_uid);
    assert.equal(fs.readFileSync(rows[1].transcript_path,'utf8').split(monitorEvent.marker).length-1,1);
  });
  // Esc yields OSC idle without a Stop hook. A real turn monitor must observe
  // that boundary; retrying the request must not deliver another Escape.
  const delayFlag=path.join(evidence,'model-delayed');
  try{fs.unlinkSync(delayFlag);}catch{}
  fs.writeFileSync(path.join(evidence,'delay-next-model'),'30000');
  const interrupted=rows[0];
  const interruptWatch=spawn('python3',['-u','-c',monitorCode,interrupted.session_uid],{
    env:{...base,CM_TUI_SESSION_ID:interrupted.session_uid,CM_DAEMON_SOCKET:socketPath,CM_TUI_SOCKET:socketPath},
    stdio:['ignore','pipe','pipe'],detached:true});
  children.push(interruptWatch);
  let watchOutput='', watchError=''; interruptWatch.stdout.on('data',chunk=>watchOutput+=chunk);
  interruptWatch.stderr.on('data',chunk=>watchError+=chunk);
  interruptWatch.on('exit',code=>{if(code)console.error('interrupt monitor exit '+code+': '+watchError);});
  const interruptMonitor=await until(()=>{try{return JSON.parse(watchOutput.trim());}catch{return false;}},'interrupt monitor registered',15);
  await ok('send_input',{session_uid:interrupted.session_uid,text:'Delayed turn to interrupt'},caller);
  await until(()=>fs.existsSync(delayFlag),'interrupt delayed model');
  const interruptRequest={session_uid:interrupted.session_uid,note:'stop delayed work',request_id:'offline-interrupt-once'};
  const interruptResult=await until(async()=>{
    const response=await rpc('session.interrupt',interruptRequest,caller);
    if(response.ok)return response.result;
    if(response.error?.code==='conflict' && /accepted input still being delivered/.test(response.error.message))return false;
    throw Error(JSON.stringify(response));
  },'interrupt waits for accepted input delivery',20);
  const repeatResult=await ok('session.interrupt',interruptRequest,caller);
  check('interrupt retry returns durable receipt',()=>{
    assert.equal(interruptResult.reason,'stop_queued_unconfirmed',JSON.stringify(interruptResult));
    assert.deepEqual(repeatResult,interruptResult);
  });
  const interruptEventPath=path.join(home,'.cm/notifications',hash(interrupted.session_uid),hash('monitor:'+interruptMonitor.monitor_id)+'.json');
  const interruptedEvent=await until(()=>{try{const e=JSON.parse(fs.readFileSync(interruptEventPath));return e.status==='observed'&&e;}catch{return false;}},'interrupted turn monitor observed',65);
  check('Esc idle wakes turn monitor once',()=>{
    assert.equal(interruptedEvent.recipient,interrupted.session_uid);
    assert.equal(fs.readFileSync(interrupted.transcript_path,'utf8').split(interruptedEvent.marker).length-1,1);
  });
  const original=rows[0];
  const restartIdentity=await ok('session.antigravity_restart_preflight',{uid:original.session_uid});
  const stale=await rpc('kill_session',{session_uid:original.session_uid,antigravity_restart:{...restartIdentity,generation:restartIdentity.generation+1}});
  check('stale restart binding refuses before kill',()=>assert.equal(stale.ok,false));
  await until(async()=>{
    const response=await rpc('kill_session',{session_uid:original.session_uid,antigravity_restart:restartIdentity});
    if(response.ok)return true;
    if(response.error?.code==='conflict' && /accepted input still being delivered/.test(response.error.message))return false;
    throw Error(JSON.stringify(response));
  },'restart waits for accepted input delivery',30);
  await until(async()=>!(await ok('list_sessions',{},caller)).some(row=>row.session_uid===original.session_uid),'session exit');
  await ok('session.revive',{uid:original.session_uid});
  const revived=(await ok('list_sessions',{},caller)).find(row=>row.session_uid===original.session_uid);
  check('revive retains exact conversation and workspace',()=>{
    assert.equal(revived.transcript_id,original.transcript_id);
    assert.equal(revived.transcript_path,original.transcript_path);
    assert.equal(revived.workspace_id,original.workspace_id);
  });
  const resumedId='offline-resumed-wake', resumedMarker='[cm-offline resumed]';
  execFileSync('python3',['-c','import sys; from mcp_server.notifications import Queue; Queue(sys.argv[1]).publish(sys.argv[2], "test", sys.argv[3], sys.argv[4])',
    revived.session_uid,resumedId,resumedMarker+' wake',resumedMarker],{env:base,cwd:repo});
  const resumedEvent=path.join(home,'.cm/notifications',hash(revived.session_uid),hash(resumedId)+'.json');
  const observed=await until(()=>{try{const e=JSON.parse(fs.readFileSync(resumedEvent));return e.status==='observed'&&e;}catch{return false;}},'wake after revive',50);
  check('revived consumer wakes the same conversation',()=>assert.equal(observed.binding.conversation_id,original.transcript_id));
  check('revive does not replay a prior wake',()=>{
    const oldMarker='[cm-offline '+original.session_uid+']';
    assert.equal(fs.readFileSync(original.transcript_path,'utf8').split(oldMarker).length-1,1);
  });
  fs.writeFileSync(path.join(evidence,'sessions.json'),JSON.stringify(rows,null,2));
  console.log('PASS: disabled spawn, fresh spawn, attach/render, real CM MCP ping uid, two distinct bound conversations, forged path refusal');
})().catch(error=>{if(!failed)failed++;console.error(error.stack);process.exitCode=1;}).finally(cleanup);
let cleaning;
function cleanup(){ return cleaning ||= teardown(); }
async function teardown(){
  const diagnostic = detail => {
    console.error('cleanup diagnostic: '+detail);
    try{fs.appendFileSync(path.join(evidence,'runtime-diagnostics.log'),'\n=== cleanup diagnostic ===\n'+detail+'\n');}catch{}
  };
  const owned = ownedProcesses(children);
  for(const socket of sockets)socket.destroy();
  // Ask the scratch daemon to close all sessions before its process group exits.
  try{const rows=await ok('list_sessions',{include_shells:true});for(const row of rows)await rpc('kill_session',{session_uid:row.session_uid});}catch{}
  await stopProcesses(children, owned, diagnostic);
  const logs=path.join(home,'.cm/antigravity');
  if(fs.existsSync(logs))for(const uid of fs.readdirSync(logs)){
    if(!/^ts-[a-f0-9]+-[a-f0-9]+$/.test(uid))continue;
    const log=path.join(logs,uid,'cli.log');
    if(fs.existsSync(log))fs.copyFileSync(log,path.join(evidence,uid+'.cli.log'));
  }
  // Keep enough redacted diagnostic evidence to distinguish model transport,
  // trust/UI and MCP launcher failures on a lane retry. Never copy OAuth or
  // CLI-local CSRF values into the one retained runtime log.
  const redact = text => text.replace(/(oauth|csrf|token|api[_-]?key|authorization|secret)[^\n]*/ig,'$1=<redacted>');
  const append = (label, file, max=12000) => { try { const body=fs.readFileSync(file,'utf8'); fs.appendFileSync(path.join(evidence,'runtime-diagnostics.log'),`\n=== ${label} ===\n${redact(body.slice(-max))}\n`); } catch {} };
  append('model requests', path.join(evidence,'model-requests.jsonl'));
  fs.writeFileSync(path.join(evidence,'attach-captures.json'),JSON.stringify(Object.fromEntries(captures),null,2));
  append('attach capture state',path.join(evidence,'attach-captures.json'));
  append('MCP tool results', path.join(evidence,'tool-results.jsonl'),24000);
  append('fake model stdout log', path.join(evidence,'fake-model.log'));
  append('daemon log', path.join(evidence,'daemon.log'));
  for(const file of fs.readdirSync(evidence).filter(name=>/\.pty$/.test(name))) append(`pty ${file}`,path.join(evidence,file),16000);
  for(const uid of fs.existsSync(logs)?fs.readdirSync(logs):[]){ if(/^ts-[a-f0-9]+-[a-f0-9]+$/.test(uid)) append(`agy cli ${uid}`,path.join(logs,uid,'cli.log'),16000); }
  append('mcp launcher',path.join(home,'.cm/mcp/launcher.sh'),16000);
  append('mcp config',path.join(home,'.gemini/config/mcp_config.json'),16000);
  append('hooks config',path.join(home,'.gemini/config/hooks.json'),16000);
  await removeScratch(scratch, diagnostic);
  console.log('SMOKE_PASSED='+passed+'\nSMOKE_FAILED='+failed);
}
for(const [signal,rc] of [['SIGTERM',143],['SIGINT',130]])process.once(signal,()=>{
  failed++;cleanup().finally(()=>process.exit(rc));
});
