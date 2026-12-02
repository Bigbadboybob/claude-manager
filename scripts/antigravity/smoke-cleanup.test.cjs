const assert = require('node:assert/strict');
const fs = require('node:fs'), os = require('node:os'), path = require('node:path');
const {spawn} = require('node:child_process');
const test = require('node:test');
const {ownedProcesses, stopProcesses, removeScratch} = require('./smoke-cleanup.cjs');

test('cleanup waits for its owned process group', async () => {
  const child = spawn(process.execPath, ['-e', 'setInterval(()=>{},1000)'], {detached:true, stdio:'ignore'});
  await new Promise((resolve,reject) => { child.once('spawn',resolve); child.once('error',reject); });
  const diagnostics = [];
  await stopProcesses([child], ownedProcesses([child]), message => diagnostics.push(message));
  assert.ok(child.exitCode !== null || child.signalCode !== null);
  assert.deepEqual(diagnostics, []);
});

test('cleanup retries ENOTEMPTY and records persistent failures without throwing', async () => {
  const scratch = fs.mkdtempSync(path.join(os.tmpdir(), 'agy-cleanup-'));
  const original = fs.rmSync, diagnostics = [];
  let attempts = 0;
  try {
    fs.rmSync = (...args) => { if(++attempts===1)throw Object.assign(Error('writer race'),{code:'ENOTEMPTY'}); return original(...args); };
    await removeScratch(scratch, message => diagnostics.push(message));
    assert.equal(attempts, 2);
    assert.deepEqual(diagnostics, []);
    fs.rmSync = () => { throw Object.assign(Error('still writing'), {code:'ENOTEMPTY'}); };
    await removeScratch(scratch, message => diagnostics.push(message));
    assert.equal(diagnostics.length, 1);
    assert.match(diagnostics[0], /ENOTEMPTY/);
  } finally { fs.rmSync = original; original(scratch, {recursive:true, force:true}); }
});
