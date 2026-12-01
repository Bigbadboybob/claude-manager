const assert = require('node:assert/strict');
const fs = require('node:fs'), path = require('node:path'), net = require('node:net'), vm = require('node:vm');
const {execFileSync} = require('node:child_process');
const repo = path.resolve(__dirname,'../../..');
const source = fs.readFileSync(path.join(repo,'scripts/antigravity/offline-smoke.cjs'),'utf8');
const start = source.indexOf('function client('), end = source.indexOf('\nconst socketPath=',start);
assert.ok(start>=0 && end>start);
// Load the runner's actual framing/client code without starting its Python
// scratch-daemon workflow. The server for this test is Rust's real CM stream.
const client = vm.runInNewContext(`(${source.slice(start,end)})`, {net,Buffer,sockets:[],setTimeout,clearTimeout,Error});
const frame = value => {const body=Buffer.from(JSON.stringify(value)),header=Buffer.alloc(4);header.writeUInt32BE(body.length);return Buffer.concat([header,body]);};
const delay = ms => new Promise(resolve=>setTimeout(resolve,ms));
const marker = 'CM offline smoke complete';
(async()=>{
  const c = client(process.env.CM_AGY_ATTACH_SOCKET);
  let raw=Buffer.alloc(0), wirePty='', captured='', captureError=null;
  c.socket.on('data', chunk=>{
    raw=Buffer.concat([raw,chunk]);
    while(raw.length>=4 && raw.length>=raw.readUInt32BE(0)+4){
      const size=raw.readUInt32BE(0),message=JSON.parse(raw.subarray(4,size+4));raw=raw.subarray(size+4);
      if(message.kind==='data')wirePty+=Buffer.from(message.payload.bytes,'base64').toString('utf8');
    }
  });
  try {
    c.socket.write(frame({id:'attach',caller:{token_id:'offline-test'},method:'attach.open',params:{ticket:process.env.CM_AGY_ATTACH_TICKET,cols:120,rows:40}}));
    assert.equal((await c.next()).ok,true);
    // This is the runner's streaming mode: idle PTY output is allowed for the
    // lifetime of the attach; ordinary RPC calls still use their own deadline.
    (async()=>{while(!c.socket.destroyed){const message=await c.next(null);if(message.kind==='data')captured+=Buffer.from(message.payload.bytes,'base64').toString('utf8');}})().catch(error=>{captureError=error.message;});
    const deadline=Date.now()+15000;
    while(!wirePty.includes(marker) && Date.now()<deadline)await delay(20);
    await delay(50);
    const evidence={rawLate:wirePty.includes(marker),capturedLate:captured.includes(marker),captureError};
    fs.writeFileSync(path.join(process.env.CM_AGY_ATTACH_EVIDENCE,'observed.json'),JSON.stringify(evidence));
    console.log(JSON.stringify(evidence));
    assert.equal(evidence.rawLate,true,'actual CM attach stream failed to deliver late output');
    const pty=path.join(process.env.CM_AGY_ATTACH_EVIDENCE,'wire.pty');fs.writeFileSync(pty,wirePty);
    assert.match(execFileSync(process.execPath,[path.join(repo,'scripts/antigravity/screen.cjs'),pty,'120','40'],{encoding:'utf8'}),new RegExp(marker),'renderer lost actual stream bytes');
    assert.equal(evidence.capturedLate,true,'smoke capture stopped while the CM stream continued');
  } finally { c.socket.destroy(); }
})().catch(error=>{console.error(error.stack);process.exitCode=1;});
