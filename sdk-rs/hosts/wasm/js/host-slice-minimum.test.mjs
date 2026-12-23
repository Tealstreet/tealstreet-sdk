import assert from 'node:assert/strict';
import test from 'node:test';
import { EngineHost } from './host.mjs';

const rig = (methods) => {
  const engine = { command: () => '[]', ...methods };
  const transport = { now: () => 5, setTimeout: () => 1, clearTimeout() {}, request() {} };
  return new EngineHost(engine, transport, {});
};

test('the slice minimum passes the order kind through and names both numbers', () => {
  const seen = [];
  const host = rig({
    sliceMinimum: (...args) => (seen.push(args), args[0] === 'BTCUSDT' ? new Float64Array([0.001, 0.05]) : undefined),
  });
  assert.deepEqual(host.sliceMinimum('BTCUSDT'), { step: 0.001, minimum: 0.05 });
  assert.equal(host.sliceMinimum('NOPE', { market: false, reduceOnly: true, slices: 3 }), undefined);
  assert.deepEqual(seen, [
    ['BTCUSDT', true, false, 1],
    ['NOPE', false, true, 3],
  ]);
});

test('an older or disposed engine has no slice minimum', () => {
  assert.equal(rig({}).sliceMinimum('BTCUSDT'), undefined);
  const disposed = rig({ sliceMinimum: () => new Float64Array([1, 1]) });
  disposed.dispose();
  assert.equal(disposed.sliceMinimum('BTCUSDT'), undefined);
});
