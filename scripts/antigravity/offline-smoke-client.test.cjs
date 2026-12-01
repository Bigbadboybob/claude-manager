const assert = require('node:assert/strict');
const fs = require('node:fs'), net = require('node:net'), vm = require('node:vm');
const test = require('node:test');

const source = fs.readFileSync(require.resolve('./offline-smoke.cjs'),'utf8');
const start = source.indexOf('function client('), end = source.indexOf('\nconst socketPath=',start);
assert.ok(start>=0 && end>start);
// Scale only the RPC deadline. The streaming mode must never arm this timer.
const client = vm.runInNewContext(`(${source.slice(start,end)})`, {
  net,Buffer,sockets:[],Error,clearTimeout,setTimeout:(fn,ms)=>setTimeout(fn,ms===10000?20:ms),
});

test('RPC reads retain a deadline; streaming reads reject on close', async () => {
  const server = net.createServer(()=>{}), peers=[];
  server.on('connection',peer=>peers.push(peer));
  await new Promise(resolve=>server.listen(0,'127.0.0.1',resolve));
  const c = client({host:'127.0.0.1',port:server.address().port});
  try {
    await assert.rejects(c.next(),/socket response timeout/);
    const streaming = assert.rejects(c.next(null),/socket closed/);
    // The old 10-second timer (scaled to 20ms here) must not end this read.
    await new Promise(resolve=>setTimeout(resolve,40));
    c.socket.destroy();
    await streaming;
  } finally {c.socket.destroy();for(const peer of peers)peer.destroy();await new Promise(resolve=>server.close(resolve));}
});
