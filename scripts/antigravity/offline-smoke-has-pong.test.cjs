// Regression for the real agy MCP result shape. This test evaluates the
// production hasPong function from offline-smoke.cjs, without starting the
// scratch daemon or any child process.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const test = require('node:test');
const vm = require('node:vm');

const source = fs.readFileSync(require.resolve('./offline-smoke.cjs'), 'utf8');
const start = source.indexOf('function hasPong');
const end = source.indexOf('\nlet serial', start);
assert.ok(start >= 0 && end > start, 'offline-smoke hasPong function not found');
const hasPong = vm.runInNewContext(`(${source.slice(start, end)})`);

test('hasPong accepts the exact agy MCP wrapper and keeps uid strict', () => {
  const uid = 'ts-own-session';
  const wrapped = [
    'Created At: 2026-12-01T21:00:00Z',
    'Completed At: 2026-12-01T21:00:01Z',
    JSON.stringify({ pong: true, uid }),
  ].join('\n');
  assert.equal(hasPong(wrapped, uid), true);
  assert.equal(hasPong(wrapped, 'ts-other-session'), false);
  assert.equal(hasPong(wrapped.replace('true', '"true"'), uid), false);
  assert.equal(hasPong(wrapped + '\nnot JSON', uid), false);
  assert.equal(hasPong('unrelated output\n' + wrapped, uid), false);
});

if (process.env.CM_AGY_PONG_RESULTS) test('real pinned agy output uses the smoke hasPong path', () => {
  const results = fs.readFileSync(process.env.CM_AGY_PONG_RESULTS, 'utf8').trim().split('\n').map(JSON.parse);
  assert.ok(JSON.stringify(results).includes('Created At: '), 'real agy wrapper missing');
  assert.ok(JSON.stringify(results).includes('Completed At: '), 'real agy wrapper missing');
  assert.equal(results.some(result => hasPong(result, 'ts-node-stub-1')), true);
  assert.equal(results.some(result => hasPong(result, 'ts-other-session')), false);
});
