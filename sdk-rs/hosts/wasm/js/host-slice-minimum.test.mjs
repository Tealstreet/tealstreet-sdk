import assert from 'node:assert/strict';
import test from 'node:test';
import { EngineHost } from './host.mjs';

const rig = (methods) => {
  const engine = { command: () => '[]', ...methods };
  const transport = { now: () => 5, setTimeout: () => 1, clearTimeout() {}, request() {} };
  return new EngineHost(engine, transport, {});
};

test('the slice minimum passes the order kind through and names the numbers and their unit', () => {
  const seen = [];
  const host = rig({
    sliceMinimum: (...args) => (seen.push(args), { BTCUSDT: new Float64Array([0.001, 0.05, 0]), OKX: new Float64Array([1, 1, 1]) }[args[0]]),
  });
  assert.deepEqual(host.sliceMinimum('BTCUSDT'), { step: 0.001, minimum: 0.05, contracts: false });
  assert.deepEqual(host.sliceMinimum('OKX'), { step: 1, minimum: 1, contracts: true });
  assert.equal(host.sliceMinimum('NOPE', { market: false, reduceOnly: true, slices: 3 }), undefined);
  assert.deepEqual(seen, [
    ['BTCUSDT', true, false, 1],
    ['OKX', true, false, 1],
    ['NOPE', false, true, 3],
  ]);
});

test('an older or disposed engine has no slice minimum', () => {
  assert.equal(rig({}).sliceMinimum('BTCUSDT'), undefined);
  const disposed = rig({ sliceMinimum: () => new Float64Array([1, 1]) });
  disposed.dispose();
  assert.equal(disposed.sliceMinimum('BTCUSDT'), undefined);
});
