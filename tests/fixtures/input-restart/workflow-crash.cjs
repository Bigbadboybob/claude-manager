// Scratch-only split-daemon workflow activation error-handling regression.
const fs = require('node:fs'), path = require('node:path'), net = require('node:net');
const {spawn} = require('node:child_process'), assert = require('node:assert/strict');
const {ownedProcesses, stopProcesses, removeScratch} = require('../../../scripts/antigravity/smoke-cleanup.cjs');
const root = process.cwd(), ev = process.env.CM_AGY_EVIDENCE;
const tmp = fs.mkdtempSync(path.join(process.env.XDG_RUNTIME_DIR, 'workflow-crash-'));
const home = path.join(tmp, 'home'), work = path.join(tmp, 'work');
const bin = path.join(tmp, 'bin'), workflows = path.join(tmp, 'workflows');
for (const dir of [path.join(home, '.cm'), work, bin, workflows]) fs.mkdirSync(dir, {recursive:true});
const sock = path.join(home, '.cm/daemon.sock'), token = 'fake-operator';
const records = path.join(ev, 'workflow-submissions.jsonl');
const quote = s => "'" + s.replaceAll("'", "'\\''") + "'";
fs.writeFileSync(path.join(bin, 'claude'), `#!/bin/sh\nexec ${quote(process.env.CM_AGY_PYTHON)} ${quote(path.join(root, 'tests/fixtures/input-restart/fake-pty-agent.py'))} ${quote(records)}\n`, {mode:0o755});
fs.writeFileSync(path.join(workflows, 'crash.toml'), `name = "crash-fixture"\nrole_order = ["worker"]\n[roles.worker]\nengine = "claude-code"\ncontext = "persistent"\nneeds_mcp = false\nmodel = "claude-opus-4-6"\neffort = "high"\nactivation_prompt = "SPLIT-MID-SUBMISSION-NOTE"\n`);
fs.writeFileSync(path.join(home, '.cm/daemon.toml'), `api_url = ""\napi_token = ""\nmcp_server_path = ${JSON.stringify(path.join(root, 'mcp_server/server.py'))}\nworkflows_dir = ${JSON.stringify(workflows)}\nmcp_proxy = false\n[scheduler]\nenabled = false\n`);
const base = {HOME:home, PATH:bin+':'+process.env.PATH, LANG:'C.UTF-8', TERM:'xterm-256color',
  XDG_RUNTIME_DIR:process.env.XDG_RUNTIME_DIR, TMPDIR:process.env.TMPDIR,
  CM_DAEMON_SOCKET:sock, CM_TUI_SOCKET:sock, CM_OPERATOR_TOKEN:token,
  LD_PRELOAD:process.env.CM_PLAIN_GATE_SO, CM_AGY_TEST_PTY_GATE:ev};
const fd = fs.openSync(path.join(ev, 'daemon.log'), 'w');
const holder = spawn(process.env.CM_AGY_HOLDER_BINARY, ['--brain', process.env.CM_AGY_CM_BINARY],
  {env:base, stdio:['ignore', fd, fd], detached:true});
fs.closeSync(fd);
const wait = ms => new Promise(r => setTimeout(r, ms));
async function until(f, label, seconds=90) {
  const end = Date.now() + seconds*1000;
  while (Date.now() < end) { try { const value = await f(); if (value) return value; } catch {} await wait(50); }
  throw Error('timed out: '+label);
}
let serial = 0;
function rpc(method, params={}) {
  return new Promise((resolve, reject) => {
    const s=net.connect(sock), body=Buffer.from(JSON.stringify({id:'workflow-'+(++serial), caller:{token_id:token}, method, params})), h=Buffer.alloc(4);
    h.writeUInt32BE(body.length); let data=Buffer.alloc(0);
    const timer=setTimeout(()=>{s.destroy();reject(Error('rpc timeout '+method));}, 30000);
    s.on('error', e=>{clearTimeout(timer);reject(e)});
    s.on('data', chunk=>{data=Buffer.concat([data,chunk]);if(data.length>=4 && data.length>=4+data.readUInt32BE()){
      clearTimeout(timer);const result=JSON.parse(data.subarray(4,4+data.readUInt32BE()));s.destroy();resolve(result);
    }});
    s.write(Buffer.concat([h,body]));
  });
}
async function ok(method, params={}) { const r=await rpc(method,params);assert.equal(r.ok,true,JSON.stringify(r));return r.result; }
(async()=>{
  await until(async()=>(await rpc('daemon.health')).ok, 'brain ready');
  const before=await ok('daemon.health'); assert.equal(before.split,true);
  const started=await ok('start_workflow', {workflow_name:'crash-fixture', goal:'fixture goal', worktree:work, workspace_id:'ws-workflow'});
  const runFile=path.join(home,'.cm/workflow-runs',started.run_id,'state.json');
  await until(()=>fs.existsSync(path.join(ev,'body-written')), 'activation body written before state advance');
  const run=JSON.parse(fs.readFileSync(runFile,'utf8')), pa=run.pending_activation;
  assert.equal(pa.phase,'appended'); assert.ok(pa.input_delivery?.id && pa.input_delivery?.uid, JSON.stringify(pa));
  const receiptBefore=await ok('session.input_receipt', {session_uid:pa.input_delivery.uid, delivery_id:pa.input_delivery.id});
  assert.equal(receiptBefore.status,'submitting');
  const child=Number(fs.readFileSync(records+'.pid','utf8'));
  assert.equal(receiptBefore.pid,child);
  const chunks=await until(()=>{
    const entries=fs.readFileSync(records+'.bytes.jsonl','utf8').trim().split('\n').filter(Boolean).map(JSON.parse);
    return Buffer.concat(entries.map(x=>Buffer.from(x.hex,'hex'))).includes(Buffer.from('SPLIT-MID-SUBMISSION-NOTE')) && entries;
  }, 'PTY bytes recorded');
  const initial=Buffer.concat(chunks.map(x=>Buffer.from(x.hex,'hex')));
  assert.ok(initial.includes(Buffer.from('SPLIT-MID-SUBMISSION-NOTE')));
  assert.equal(initial.includes(Buffer.from('\x1b[13u')),false, 'prompt Enter must not fire before the crash');
  process.kill(before.brain_pid,'SIGKILL');
  const after=await until(async()=>{const r=await rpc('daemon.health');return r.ok && r.result.holder_epoch===before.holder_epoch+1 && r.result;}, 'replacement brain');
  assert.notEqual(after.brain_pid,before.brain_pid); process.kill(holder.pid,0); process.kill(child,0);
  const sessions=await ok('list_sessions');
  const adopted=sessions.find(s=>s.session_uid===pa.input_delivery.uid);
  assert.ok(adopted, 'the replacement brain must adopt the workflow participant');
  assert.equal(adopted.workflow_run_id,started.run_id);
  assert.equal(adopted.workflow_role,'worker');
  assert.equal(adopted.worktree_path,work, 'the workflow drainer must retain its worktree');
  const receipt=await ok('session.input_receipt', {session_uid:pa.input_delivery.uid, delivery_id:pa.input_delivery.id});
  assert.equal(receipt.status,'uncertain');
  await wait(5000);
  const later=fs.readFileSync(records+'.bytes.jsonl','utf8').trim().split('\n').filter(Boolean).map(JSON.parse);
  assert.deepEqual(later, chunks, 'replacement brain must not write the prompt or Enter again');
  assert.equal(fs.existsSync(records),false, 'no submitted prompt');
  const resumed=JSON.parse(fs.readFileSync(runFile,'utf8'));
  assert.equal(resumed.status,'Running'); assert.equal(resumed.paused,false);
  assert.equal(resumed.role_sessions.worker.daemon_session_uid,pa.input_delivery.uid);
  assert.equal(resumed.pending_activation.input_delivery.id,receipt.id);
  fs.writeFileSync(path.join(ev,'workflow-crash-receipt.json'), JSON.stringify({run_id:started.run_id, old_brain:before.brain_pid, new_brain:after.brain_pid, holder:holder.pid, child, adopted, receiptBefore, receipt, initial_chunks:chunks, later_chunks:later, resumed},null,2));
  console.log('PASS workflow activation: brain SIGKILL retains an uncertain receipt without another PTY write');
})().catch(e=>{console.error(e.stack);process.exitCode=1;}).finally(async()=>{
  const roots=[holder], owned=ownedProcesses(roots);
  await stopProcesses(roots,owned,console.error); await removeScratch(tmp,console.error);
});
