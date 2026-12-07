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
  const configText=enabled=>`api_url = ""\napi_token = ""\nmcp_server_path = ${JSON.stringify(process.env.CM_AGY_MCP_SERVER||path.join(repo,'mcp_server/server.py'))}\nmcp_proxy = false\n[scheduler]\nenabled = false\n[antigravity]\nenabled = ${enabled}\nbinary = ${JSON.stringify(process.env.CM_AGY_BINARY)}\n`;
  fs.writeFileSync(config,configText(false));
  const daemonEnv={...base,
    GEMINI_API_KEY:'fake-offline-key',GOOGLE_GEMINI_BASE_URL:'http://127.0.0.1:'+port,
    AGY_CLI_DISABLE_AUTO_UPDATE:'true',CM_OPERATOR_TOKEN:operator.token_id,
    CM_DAEMON_SOCKET:socketPath,CM_TUI_SOCKET:socketPath,CM_DAEMON_CONFIG:config};
  if(process.env.CM_AGY_GATE_SO){
    daemonEnv.LD_PRELOAD=process.env.CM_AGY_GATE_SO;
    daemonEnv.CM_AGY_TEST_PTY_GATE=evidence;
  }
  if(process.env.CM_AGY_OSC_GATE_SO){
    daemonEnv.LD_PRELOAD=process.env.CM_AGY_OSC_GATE_SO;
    daemonEnv.CM_AGY_OSC_GATE=evidence;
  }
  const split=Boolean(process.env.CM_AGY_HOLDER_BINARY);
  let daemon=split
    ? launch(process.env.CM_AGY_HOLDER_BINARY,['--brain',process.env.CM_AGY_CM_BINARY],daemonEnv,'daemon.log')
    : launch(process.env.CM_AGY_CM_BINARY,[],daemonEnv,'daemon.log');
  await until(()=>fs.existsSync(socketPath),'scratch daemon socket');
  // Bootstrap a caller without a planning API, DB or pre-existing sessions.
  await ok('start_session',{uid:'ts-aa-1',label:'smoke caller',session_type:'bash',argv:['/bin/sleep','240'],working_dir:work,worktree_path:work,workspace_id:'ws-smoke'});
  const caller={session_uid:'ts-aa-1'};
  const disabled=await rpc('mcp_start_session',{type:'antigravity',label:'disabled'},caller);
  check('host switch refuses spawn',()=>{assert.equal(disabled.ok,false);assert.match(disabled.error.message,/antigravity is disabled/);});
  fs.writeFileSync(config,configText(true));await ok('daemon.reload_config',{});
  const sessions=[];
  const initialPrompt='CALLMCP: call CM ping once and print the result';
  for(const label of ['agy one','agy two']){
    const launched=await ok('mcp_start_session',{type:'antigravity',label,prompt:initialPrompt},caller);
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
  if(process.env.CM_AGY_OSC_GATE_SO){
    assert.ok(split, 'OSC restart boundary requires holder/brain split');
    const before=(await ok('list_sessions',{})).find(s=>s.session_uid===interrupted.session_uid);
    const oldHealth=await ok('daemon.health',{});
    const identity=await ok('session.antigravity_restart_preflight',{uid:interrupted.session_uid});
    const startTicks=fs.readFileSync('/proc/'+identity.pid+'/stat','utf8').split(') ').slice(1).join(') ').split(' ')[19];
    const ptyPath=path.join(evidence,interrupted.session_uid+'.pty');
    const captureOffset=fs.statSync(ptyPath).size;
    const eventPath=path.join(home,'.cm/notifications',hash(interrupted.session_uid),hash('monitor:'+interruptMonitor.monitor_id)+'.json');
    assert.equal(before.agent_state.state,'working');
    fs.writeFileSync(path.join(evidence,'osc-arm'),'armed');
    const key=await ok('send_key',{session_uids:interrupted.session_uid,key:'escape'});
    assert.equal(key.sent,1);
    const held=await until(()=>{try{return fs.readFileSync(path.join(evidence,'osc-held'),'utf8').trim();}catch{return false;}},'idle OSC prefix held in old brain',30);
    await until(()=>fs.readFileSync(ptyPath).subarray(captureOffset).includes(Buffer.from('\x1b]7501;state=id')),'prefix delivered to old fanout',20);
    await wait(500);
    const heldState=(await ok('list_sessions',{})).find(s=>s.session_uid===interrupted.session_uid).agent_state;
    check('idle OSC prefix is held while the turn remains working',()=>{
      assert.equal(heldState.state,'working');assert.equal(heldState.turn_seq,before.agent_state.turn_seq);
      assert.ok(!fs.existsSync(eventPath));
    });
    const restart=await ok('daemon.restart',{binary_path:process.env.CM_AGY_CM_BINARY});
    assert.equal(restart.accepted,true);
    const next=await until(async()=>{try{const h=await ok('daemon.health',{});return h.split&&h.holder_epoch===oldHealth.holder_epoch+1&&h;}catch{return false;}},'OSC boundary new brain',90);
    const adopted=(await ok('list_sessions',{})).find(s=>s.session_uid===interrupted.session_uid);
    const adoptedIdentity=await ok('session.antigravity_restart_preflight',{uid:interrupted.session_uid});
    const adoptedStartTicks=fs.readFileSync('/proc/'+adoptedIdentity.pid+'/stat','utf8').split(') ').slice(1).join(') ').split(' ')[19];
    check('split idle prefix and live identity survive brain swap',()=>{
      assert.notEqual(next.brain_pid,oldHealth.brain_pid);assert.equal(adoptedIdentity.pid,identity.pid);assert.equal(adoptedStartTicks,startTicks);
      assert.equal(adopted.transcript_id,interrupted.transcript_id);assert.equal(adopted.workspace_id,interrupted.workspace_id);
      assert.equal(adopted.worktree_path,work);
      assert.equal(adopted.agent_state.state,'working');assert.equal(adopted.agent_state.turn_seq,before.agent_state.turn_seq);
      assert.ok(!fs.existsSync(eventPath));
    });
    fs.writeFileSync(path.join(evidence,'osc-release'),'release');
    const idle=await until(async()=>{const row=(await ok('list_sessions',{})).find(s=>s.session_uid===interrupted.session_uid);return row?.agent_state?.state==='idle'&&row.agent_state;},'adopted split idle edge',30);
    check('split idle closes interrupted turn without another prompt or Stop hook',()=>{
      assert.equal(idle.turn_seq,before.agent_state.turn_seq);assert.equal(idle.last_turn.status,'interrupted');
    });
    const event=await until(()=>{try{const e=JSON.parse(fs.readFileSync(eventPath));return e.status==='observed'&&e;}catch{return false;}},'split idle monitor observed',65);
    check('pre-armed monitor fires once after split idle',()=>{
      assert.equal(event.recipient,interrupted.session_uid);
      assert.equal(fs.readFileSync(interrupted.transcript_path,'utf8').split(event.marker).length-1,1);
    });
    fs.writeFileSync(path.join(evidence,'split-idle-restart.json'),JSON.stringify({holder_pid:daemon.pid,old_brain_pid:oldHealth.brain_pid,new_brain_pid:next.brain_pid,old_epoch:oldHealth.holder_epoch,new_epoch:next.holder_epoch,uid:interrupted.session_uid,conversation:interrupted.transcript_id,workspace:interrupted.workspace_id,worktree:work,agy_pid:identity.pid,agy_start_ticks:startTicks,monitor_id:interruptMonitor.monitor_id,held_pty:held,before:before.agent_state,held:heldState,adopted:adopted.agent_state,idle,event},null,2));
    return;
  }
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
  if(split){
    // The interrupt response confirms only that the stop note was queued.
    // Wait until it actually reaches this conversation before sampling the
    // state to be carried across deploy; it can arrive several seconds later.
    await until(()=>{try{return fs.readFileSync(rows[0].transcript_path,'utf8').includes('[cm] Stop: stop delayed work.');}catch{return false;}},'queued stop note delivered before split',60);
    // Monitors are armed before the brain deploy and live in the session's
    // own MCP context. The holder and agy processes must survive unchanged.
    const healthy=await ok('daemon.health',{});
    assert.equal(healthy.split,true);
    const holderPid=daemon.pid, oldBrain=healthy.brain_pid, epoch=healthy.holder_epoch;
    const before=[];
    for(const row of rows){
      let lastSeq=null, stableSince=0;
      const prior=await until(async()=>{
        const r=(await ok('list_sessions',{})).find(s=>s.session_uid===row.session_uid);
        if(r?.agent_state?.state!=='idle'||r.agent_state.detail?.input_pending){lastSeq=null;stableSince=0;return false;}
        if(r.agent_state.turn_seq!==lastSeq){lastSeq=r.agent_state.turn_seq;stableSince=Date.now();return false;}
        return Date.now()-stableSince>=2500&&r;
      },'stable idle before split restart',60);
      const identity=await ok('session.antigravity_restart_preflight',{uid:row.session_uid});
      const stat=fs.readFileSync('/proc/'+identity.pid+'/stat','utf8').split(') ').slice(1).join(') ').split(' ');
      before.push({row,identity,start:stat[19],state:prior.agent_state});
    }
    const splitWatchCode=`import asyncio, json, sys
from mcp_server import async_monitor
async def main():
    result=async_monitor.register_monitor([sys.argv[1]], until="turn_end", timeout_s=120)
    print(json.dumps(result), flush=True)
    await asyncio.sleep(135)
asyncio.run(main())`;
    const watchers=[], wakeReceipts=[], monitorReceipts=[];
    const receipt=e=>({id:e.id,source:e.source,status:e.status,recipient:e.recipient,
      binding:e.binding,created_at:e.created_at,updated_at:e.updated_at,marker_occurrences:1});
    for(const entry of before){
      const child=spawn('python3',['-u','-c',splitWatchCode,entry.row.session_uid],{
        env:{...base,CM_TUI_SESSION_ID:entry.row.session_uid,CM_DAEMON_SOCKET:socketPath,CM_TUI_SOCKET:socketPath},
        stdio:['ignore','pipe','pipe'],detached:true});
      children.push(child);let out='',err='';child.stdout.on('data',b=>out+=b);child.stderr.on('data',b=>err+=b);
      const registration=await until(()=>{if(child.exitCode!==null)throw Error('split monitor failed: '+err);try{return JSON.parse(out.trim());}catch{return false;}},'split monitor registered',20);
      watchers.push(registration.monitor_id);
    }
    const deliveryCase=process.env.CM_AGY_DELIVERY_CASE||'baseline';
    const boundary={mode:deliveryCase,holder_pid:holderPid,old_brain_pid:oldBrain,old_epoch:epoch,
      monitor_ids:watchers,before:before.map(({row,identity,start,state})=>({uid:row.session_uid,conversation:row.transcript_id,pid:identity.pid,incarnation:identity.incarnation,start_ticks:start,agent_state:state})),
      after:[],events:[],timestamps:{}};
    const writeBoundary=()=>fs.writeFileSync(path.join(evidence,'delivery-boundary.json'),JSON.stringify(boundary,null,2));
    let note=null, queueHold=null, queuedPath=null, uncertainPath=null, queuedMarker=null, uncertainMarker=null, nativePath=null, nativeProcess=null;
    if(deliveryCase==='native'){
      assert.ok(process.env.CM_AGY_MCP_SERVER, 'native boundary requires the isolated instrumented MCP overlay');
      const row=rows[0], id='split-native-inflight', marker='[cm-native-boundary]';
      const publish='import sys; from mcp_server.notifications import Queue; Queue(sys.argv[1]).publish(sys.argv[2], "test", sys.argv[3], sys.argv[4])';
      execFileSync('python3',['-c',publish,row.session_uid,id,marker+' wake',marker],{env:base,cwd:repo});
      nativePath=path.join(home,'.cm/notifications',hash(row.session_uid),hash(id)+'.json');
      await until(()=>fs.existsSync(path.join(evidence,'native-route-held')),'native route held',45);
      const event=JSON.parse(fs.readFileSync(nativePath));
      const pid=Number(fs.readFileSync(path.join(evidence,'native-agentapi-pid'),'utf8'));
      const stat=fs.readFileSync('/proc/'+pid+'/stat','utf8').split(') ').slice(1).join(') ').split(' ');
      nativeProcess={pid,start_ticks:stat[19]};
      const beforeOccurrences=fs.readFileSync(row.transcript_path,'utf8').split(marker).length-1;
      check('native wake held after authenticated route lookup',()=>{
        assert.equal(event.status,'submitting');assert.equal(event.binding.conversation_id,row.transcript_id);
        assert.ok(['T','t'].includes(stat[0]));assert.equal(beforeOccurrences,0);
      });
      boundary.events.push({phase:'native-after-route',event,process:nativeProcess,before_occurrences:beforeOccurrences});writeBoundary();
    }
    if(deliveryCase==='queued'||deliveryCase==='mid'){
      const row=rows[0], dir=path.join(home,'.cm/notifications',hash(row.session_uid));
      queueHold=path.join(dir,'hold'); fs.writeFileSync(queueHold,JSON.stringify({until:Date.now()/1000+180}));
      const qid='split-held-'+deliveryCase, uid='split-uncertain-'+deliveryCase;
      queuedMarker='[cm-split-held '+deliveryCase+']'; uncertainMarker='[cm-split-uncertain '+deliveryCase+']';
      const priorPath=path.join(dir,hash('offline-wake-'+row.session_uid)+'.json');
      const inject=`import json,sys
from mcp_server.notifications import Queue
q=Queue(sys.argv[1]); prior=json.load(open(sys.argv[2]))
q.publish(sys.argv[3],"test",sys.argv[4]+" wake",sys.argv[4])
q.publish(sys.argv[5],"test",sys.argv[6]+" wake",sys.argv[6])
q.change(sys.argv[5],{"pending"},status="uncertain",binding=prior["binding"],error="SyntheticLostReceipt")`;
      execFileSync('python3',['-c',inject,row.session_uid,priorPath,qid,queuedMarker,uid,uncertainMarker],{env:base,cwd:repo});
      queuedPath=path.join(dir,hash(qid)+'.json');uncertainPath=path.join(dir,hash(uid)+'.json');
      const held=JSON.parse(fs.readFileSync(queuedPath)), uncertain=JSON.parse(fs.readFileSync(uncertainPath));
      check('held wake is pending and ambiguous wake is uncertain before deploy',()=>{assert.equal(held.status,'pending');assert.equal(uncertain.status,'uncertain');});
      boundary.events.push({phase:'before-deploy',held,uncertain});
      note=deliveryCase==='mid'?'SPLIT-MID-SUBMISSION-NOTE':'SPLIT-QUEUED-NOTE';
      if(deliveryCase==='queued'){
        const key=await ok('send_key',{session_uids:row.session_uid,key:'left'});
        assert.equal(key.sent,1);
      }
      boundary.timestamps.input_accepted=Date.now();
      boundary.input_receipt=await ok('send_input',{session_uid:row.session_uid,text:note});
      assert.equal(boundary.input_receipt.ok,true);
      if(deliveryCase==='mid'){
        await until(()=>fs.existsSync(path.join(evidence,'body-written')),'PTY body written before Enter',30);
        check('mid-submission gate holds body before Enter',()=>assert.equal(fs.readFileSync(row.transcript_path,'utf8').includes(note),false));
        boundary.timestamps.body_written=Date.now();
      } else {
        check('queued note is not yet in transcript',()=>assert.equal(fs.readFileSync(row.transcript_path,'utf8').includes(note),false));
      }
      writeBoundary();
    }
    const restart=await ok('daemon.restart',{binary_path:process.env.CM_AGY_CM_BINARY});
    boundary.timestamps.restart_accepted=Date.now();
    if(deliveryCase==='mid')fs.writeFileSync(path.join(evidence,'release'),'continue');
    writeBoundary();
    check('split brain restart accepted',()=>assert.equal(restart.accepted,true));
    const next=await until(async()=>{try{const h=await ok('daemon.health',{});return h.split&&h.holder_epoch===epoch+1&&h;}catch{return false;}},'split new brain generation',90);
    check('holder survives while brain process changes',()=>{
      assert.equal(daemon.pid,holderPid);assert.ok(fs.existsSync('/proc/'+holderPid));
      assert.notEqual(next.brain_pid,oldBrain);
    });
    if(nativePath){
      boundary.new_brain_pid=next.brain_pid;boundary.new_epoch=next.holder_epoch;
      const stat=fs.readFileSync('/proc/'+nativeProcess.pid+'/stat','utf8').split(') ').slice(1).join(') ').split(' ');
      check('same stopped agentapi helper spans the brain restart',()=>{
        assert.equal(stat[19],nativeProcess.start_ticks);assert.ok(['T','t'].includes(stat[0]));
      });
      const preReleaseRows=await ok('list_sessions',{});
      const preRelease=before.map(({row,state})=>{
        const got=preReleaseRows.find(s=>s.session_uid===row.session_uid);
        return {uid:row.session_uid,before_turn_seq:state.turn_seq,after_turn_seq:got?.agent_state?.turn_seq};
      });
      boundary.events.push({phase:'native-before-release',sessions:preRelease});writeBoundary();
      check('brain restart adds no turns before native helper release',()=>{
        for(const item of preRelease)assert.equal(item.after_turn_seq,item.before_turn_seq,JSON.stringify(item));
      });
      fs.writeFileSync(path.join(evidence,'native-release'),'continue');
      const event=await until(()=>{try{const e=JSON.parse(fs.readFileSync(nativePath));return e.status==='uncertain'&&e;}catch{return false;}},'ambiguous native wake retained',80);
      await until(()=>fs.existsSync(path.join(evidence,'native-agentapi-accepted')),'agentapi succeeded before lost acknowledgement',30);
      const marker='[cm-native-boundary]';
      await until(()=>fs.readFileSync(rows[0].transcript_path,'utf8').includes(marker),'native boundary marker in transcript',60);
      await wait(3000);
      const settled=JSON.parse(fs.readFileSync(nativePath));
      const occurrences=fs.readFileSync(rows[0].transcript_path,'utf8').split(marker).length-1;
      const calls=fs.readFileSync(path.join(evidence,'native-calls'),'utf8').trim().split('\n').length;
      check('ambiguous native wake stays uncertain with no replay across restart',()=>{
        assert.equal(settled.status,'uncertain');assert.equal(calls,1);assert.equal(occurrences,1);
      });
      boundary.events.push({phase:'native-settled',event,settled,calls,occurrences});writeBoundary();
    }
    if(note){
      boundary.timestamps.new_brain=Date.now();boundary.new_brain_pid=next.brain_pid;boundary.new_epoch=next.holder_epoch;
      boundary.events.push({phase:'after-deploy',held:JSON.parse(fs.readFileSync(queuedPath)),uncertain:JSON.parse(fs.readFileSync(uncertainPath))});
      writeBoundary();
      try{fs.unlinkSync(queueHold);}catch(error){if(error.code!=='ENOENT')throw error;}
      const held=await until(()=>{try{const e=JSON.parse(fs.readFileSync(queuedPath));return e.status==='observed'&&e;}catch{return false;}},'held wake after deploy',80);
      await until(()=>{try{return fs.readFileSync(rows[0].transcript_path,'utf8').includes(note);}catch{return false;}},'boundary note delivered',80);
      await wait(3000);
      const text=fs.readFileSync(rows[0].transcript_path,'utf8');
      const uncertain=JSON.parse(fs.readFileSync(uncertainPath));
      check('queued note and held wake delivered once; uncertain wake not replayed',()=>{
        assert.equal(text.split(note).length-1,1);assert.equal(text.split(queuedMarker).length-1,1);
        assert.equal(text.includes(uncertainMarker),false);assert.equal(uncertain.status,'uncertain');
      });
      boundary.events.push({phase:'settled',held,uncertain,note_occurrences:text.split(note).length-1,
        held_occurrences:text.split(queuedMarker).length-1,uncertain_occurrences:text.split(uncertainMarker).length-1});
      writeBoundary();
    }
    for(let i=0;i<before.length;i++){
      const {row,identity,start,state}=before[i];
      const found=await until(async()=>{const s=(await ok('list_sessions',{})).find(s=>s.session_uid===row.session_uid);return s?.agent_state?.state==='idle'&&!s.agent_state.detail?.input_pending&&s;},'post-deploy stable session '+row.session_uid,60);
      const current=await ok('session.antigravity_restart_preflight',{uid:row.session_uid});
      const stat=fs.readFileSync('/proc/'+current.pid+'/stat','utf8').split(') ').slice(1).join(') ').split(' ');
      if(note){boundary.after.push({uid:row.session_uid,conversation:found.transcript_id,pid:current.pid,incarnation:current.incarnation,start_ticks:stat[19],agent_state:found.agent_state});writeBoundary();}
      check('split adoption preserves process, binding and workspace '+row.session_uid,()=>{
        assert.equal(current.pid,identity.pid);assert.equal(current.incarnation,identity.incarnation);assert.equal(stat[19],start);
        assert.equal(found.transcript_id,row.transcript_id);assert.equal(found.workspace_id,row.workspace_id);assert.equal(found.worktree_path,work);
        assert.equal(found.agent_state.state,'idle');assert.equal(found.agent_state.source,state.source);
        if(note||(nativePath&&i===0))assert.ok(found.agent_state.turn_seq>=state.turn_seq);
        else assert.equal(found.agent_state.turn_seq,state.turn_seq);
      });
      const id='after-split-'+row.session_uid, marker='[cm-after-split '+row.session_uid+']';
      execFileSync('python3',['-c','import sys; from mcp_server.notifications import Queue; Queue(sys.argv[1]).publish(sys.argv[2], "test", sys.argv[3], sys.argv[4])',row.session_uid,id,marker+' wake',marker],{env:base,cwd:repo});
      const eventPath=path.join(home,'.cm/notifications',hash(row.session_uid),hash(id)+'.json');
      const event=await until(()=>{try{const e=JSON.parse(fs.readFileSync(eventPath));return e.status==='observed'&&e;}catch{return false;}},'post-split wake '+row.session_uid,65);
      check('post-split wake observed once in same conversation '+row.session_uid,()=>{
        const text=fs.readFileSync(row.transcript_path,'utf8');assert.equal(event.binding.conversation_id,row.transcript_id);
        assert.equal(text.split(marker).length-1,1);assert.equal(text.split('[cm-offline '+row.session_uid+']').length-1,1);
        assert.equal(text.split(initialPrompt).length-1,1);
      });
      wakeReceipts.push(receipt(event));
      // The wake may itself satisfy the pre-armed monitor: its receipt must be
      // retained and observed by the same caller after adoption.
      const watchPath=path.join(home,'.cm/notifications',hash(row.session_uid),hash('monitor:'+watchers[i])+'.json');
      const fired=await until(()=>{try{const e=JSON.parse(fs.readFileSync(watchPath));return e.status==='observed'&&e;}catch{return false;}},'pre-restart monitor fires '+row.session_uid,90);
      check('pre-restart monitor fires once after adoption '+row.session_uid,()=>assert.equal(fs.readFileSync(row.transcript_path,'utf8').split(fired.marker).length-1,1));
      monitorReceipts.push(receipt(fired));
      const prompt='POST-SPLIT-INPUT-'+row.session_uid;
      await ok('send_input',{session_uid:row.session_uid,text:prompt});
      await until(()=>{try{return fs.readFileSync(row.transcript_path,'utf8').includes(prompt);}catch{return false;}},'post-split input '+row.session_uid,60);
      check('post-split input reaches original conversation once '+row.session_uid,()=>assert.equal(fs.readFileSync(row.transcript_path,'utf8').split(prompt).length-1,1));
    }
    fs.writeFileSync(path.join(evidence,'split-restart.json'),JSON.stringify({mode:'holder-brain-deploy',holder_pid:holderPid,old_brain_pid:oldBrain,new_brain_pid:next.brain_pid,old_epoch:epoch,new_epoch:next.holder_epoch,monitors:watchers,wake_receipts:wakeReceipts,monitor_receipts:monitorReceipts,sessions:before.map(({row,identity,start,state})=>({uid:row.session_uid,conversation:row.transcript_id,workspace:row.workspace_id,worktree:work,pid:identity.pid,incarnation:identity.incarnation,start_ticks:start,prior_agent_state:state}))},null,2));
    return;
  }
  if(process.env.CM_AGY_AUTO_RESTORE==='1'){
    const manifestPath=path.join(home,'.cm/daemon-sessions.json');
    const manifest=JSON.parse(fs.readFileSync(manifestPath,'utf8'));
    const workspace=manifest.workspaces[rows[0].workspace_id];
    check('active manifest contains both original bound sessions',()=>{
      assert.equal(workspace.worktree_path,work);
      for(const row of rows){const entry=workspace.sessions.find(e=>e.uid===row.session_uid);
        assert.ok(entry);assert.equal(entry.transcript_id,row.transcript_id);assert.equal(entry.last_exit??null,null);}
    });
    const oldPid=daemon.pid;
    const oldOwned=ownedProcesses([daemon]);
    const oldAgents=[];
    for(const row of rows){
      const identity=await ok('session.antigravity_restart_preflight',{uid:row.session_uid});
      const stat=fs.readFileSync('/proc/'+identity.pid+'/stat','utf8').split(') ').slice(1).join(') ').split(' ');
      oldAgents.push({...identity,start_ticks:stat[19]});
    }
    daemon.kill('SIGTERM');
    await until(()=>daemon.exitCode!==null || daemon.signalCode!==null,'active old brain exit',30);
    // Model a hard host stop safely: terminate only process groups captured as
    // descendants of this scratch daemon and verify their kernel birth times.
    await stopProcesses([daemon],oldOwned,detail=>{throw Error('old scratch processes: '+detail);});
    daemon=launch(process.env.CM_AGY_CM_BINARY,[],daemonEnv,'auto-daemon-restarted.log');
    await until(async()=>{try{const r=await rpc('list_sessions',{});return r.ok&&rows.every(row=>r.result.some(x=>x.session_uid===row.session_uid));}catch{return false;}},'automatic startup restore of both sessions',100);
    check('automatic startup used a new brain process',()=>assert.notEqual(daemon.pid,oldPid));
    const restoredRows=await ok('list_sessions',{});
    const newAgents=[];
    for(const [index,row] of rows.entries()){
      const got=restoredRows.find(s=>s.session_uid===row.session_uid);
      const identity=await ok('session.antigravity_restart_preflight',{uid:row.session_uid});
      const stat=fs.readFileSync('/proc/'+identity.pid+'/stat','utf8').split(') ').slice(1).join(') ').split(' ');
      newAgents.push({...identity,start_ticks:stat[19]});
      check('automatic startup restored original uid, conversation and workspace '+row.session_uid,()=>{
        assert.equal(got.transcript_id,row.transcript_id);assert.equal(got.transcript_path,row.transcript_path);
        assert.equal(got.workspace_id,row.workspace_id);assert.equal(got.worktree_path,work);
        assert.ok(identity.pid!==oldAgents[index].pid || stat[19]!==oldAgents[index].start_ticks);
      });
      const id='auto-restored-'+row.session_uid, marker='[cm-auto-restored '+row.session_uid+']';
      execFileSync('python3',['-c','import sys; from mcp_server.notifications import Queue; Queue(sys.argv[1]).publish(sys.argv[2], "test", sys.argv[3], sys.argv[4])',row.session_uid,id,marker+' wake',marker],{env:base,cwd:repo});
      const eventPath=path.join(home,'.cm/notifications',hash(row.session_uid),hash(id)+'.json');
      const event=await until(()=>{try{const e=JSON.parse(fs.readFileSync(eventPath));return e.status==='observed'&&e;}catch{return false;}},'wake after startup restore '+row.session_uid,65);
      check('automatic restore wake bound and observed once '+row.session_uid,()=>{
        const text=fs.readFileSync(row.transcript_path,'utf8');assert.equal(event.binding.conversation_id,row.transcript_id);
        assert.equal(text.split(marker).length-1,1);assert.equal(text.split('[cm-offline '+row.session_uid+']').length-1,1);
        assert.equal(text.split(initialPrompt).length-1,1);
      });
      const prompt='AUTO-RESTORE-INPUT-'+row.session_uid;
      await ok('send_input',{session_uid:row.session_uid,text:prompt});
      await until(()=>{try{return fs.readFileSync(row.transcript_path,'utf8').includes(prompt);}catch{return false;}},'input after startup restore '+row.session_uid,60);
      check('automatic restore input reaches original conversation once '+row.session_uid,()=>assert.equal(fs.readFileSync(row.transcript_path,'utf8').split(prompt).length-1,1));
    }
    fs.writeFileSync(path.join(evidence,'auto-restore.json'),JSON.stringify({mode:'monolith-hard-stop-automatic-startup-restore',old_brain_pid:oldPid,new_brain_pid:daemon.pid,old_agents:oldAgents,new_agents:newAgents,worktree:work,sessions:rows.map(r=>({uid:r.session_uid,conversation:r.transcript_id,workspace:r.workspace_id}))},null,2));
    return;
  }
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
  // Stop the two agents, shut down the actual scratch brain, start a new
  // daemon process with the same private HOME, and revive from its durable
  // archive. This exercises hard respawn rather than holder adoption.
  for(const row of rows){
    const identity=await ok('session.antigravity_restart_preflight',{uid:row.session_uid});
    await until(async()=>{
      const r=await rpc('kill_session',{session_uid:row.session_uid,antigravity_restart:identity});
      if(r.ok)return true;
      if(r.error?.code==='conflict' && /accepted input still being delivered/.test(r.error.message))return false;
      throw Error(JSON.stringify(r));
    },'quiescent kill before brain restart',40);
    await until(async()=>!(await ok('list_sessions',{})).some(s=>s.session_uid===row.session_uid),'agent exited before brain restart');
  }
  const oldPid=daemon.pid;
  daemon.kill('SIGTERM');
  await until(()=>daemon.exitCode!==null || daemon.signalCode!==null,'old scratch brain exit',30);
  // Old socket path may survive a non-holder stop; wait for new server by
  // retrying RPC instead of treating a filesystem entry as readiness.
  daemon=launch(process.env.CM_AGY_CM_BINARY,[],daemonEnv,'daemon-restarted.log');
  await until(async()=>{try{return (await rpc('daemon.health',{})).ok;}catch{return false;}},'new scratch brain ready',40);
  check('scratch brain hard respawned as new process',()=>assert.notEqual(daemon.pid,oldPid));
  const absent=rows[0].transcript_path+'.smoke-held';
  fs.renameSync(rows[0].transcript_path,absent);
  try {
    const missing=await rpc('session.revive',{uid:rows[0].session_uid});
    check('post-restart missing transcript refuses revival',()=>{assert.equal(missing.ok,false);assert.match(missing.error.message,/transcript.*missing/i);});
  } finally { fs.renameSync(absent,rows[0].transcript_path); }
  const database=path.join(home,'.gemini/antigravity-cli/conversations',rows[0].transcript_id+'.db');
  const heldDatabase=database+'.smoke-held';
  fs.renameSync(database,heldDatabase);
  try {
    const missing=await rpc('session.revive',{uid:rows[0].session_uid});
    check('post-restart missing conversation database refuses revival',()=>{assert.equal(missing.ok,false);assert.match(missing.error.message,/database.*missing/i);});
  } finally { fs.renameSync(heldDatabase,database); }
  const wrongWorktree=path.join(scratch,'wrong-workspace');
  const mismatch=await rpc('session.revive',{uid:rows[0].session_uid,worktree_path:wrongWorktree});
  check('post-restart mismatched workspace refuses before creation',()=>{assert.equal(mismatch.ok,false);assert.equal(fs.existsSync(wrongWorktree),false);});
  for(const row of rows){
    await ok('session.revive',{uid:row.session_uid});
    const got=(await ok('list_sessions',{})).find(s=>s.session_uid===row.session_uid);
    check('brain restart retains uid, conversation and workspace '+row.session_uid,()=>{
      assert.equal(got.transcript_id,row.transcript_id);
      assert.equal(got.transcript_path,row.transcript_path);
      assert.equal(got.workspace_id,row.workspace_id);
      assert.equal(got.worktree_path,work);
    });
    const id='after-brain-'+row.session_uid, marker='[cm-after-brain '+row.session_uid+']';
    execFileSync('python3',['-c','import sys; from mcp_server.notifications import Queue; Queue(sys.argv[1]).publish(sys.argv[2], "test", sys.argv[3], sys.argv[4])',
      row.session_uid,id,marker+' wake',marker],{env:base,cwd:repo});
    const eventPath=path.join(home,'.cm/notifications',hash(row.session_uid),hash(id)+'.json');
    const event=await until(()=>{try{const e=JSON.parse(fs.readFileSync(eventPath));return e.status==='observed'&&e;}catch{return false;}},'wake after brain restart '+row.session_uid,65);
    check('post-brain wake bound and observed once '+row.session_uid,()=>{
      assert.equal(event.binding.conversation_id,row.transcript_id);
      const text=fs.readFileSync(row.transcript_path,'utf8');
      assert.equal(text.split(marker).length-1,1);
      assert.equal(text.split('[cm-offline '+row.session_uid+']').length-1,1);
      assert.equal(text.split(initialPrompt).length-1,1);
    });
    const prompt='POST-BRAIN-INPUT-'+row.session_uid;
    await ok('send_input',{session_uid:row.session_uid,text:prompt});
    await until(()=>{try{return fs.readFileSync(row.transcript_path,'utf8').includes(prompt);}catch{return false;}},'input after brain restart '+row.session_uid,50);
    check('post-brain input reaches original conversation once '+row.session_uid,()=>{
      assert.equal(fs.readFileSync(row.transcript_path,'utf8').split(prompt).length-1,1);
    });
  }
  fs.writeFileSync(path.join(evidence,'brain-restart.json'),JSON.stringify({mode:'hard-respawn-and-revive',old_pid:oldPid,new_pid:daemon.pid,worktree:work,sessions:rows.map(r=>({uid:r.session_uid,conversation:r.transcript_id,transcript:r.transcript_path,workspace:r.workspace_id}))},null,2));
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
