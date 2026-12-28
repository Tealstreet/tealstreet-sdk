// The spike rule engine over the wasm boundary (TEAL-750): every built module exports it and a rule fires.
import assert from 'node:assert/strict';
import { existsSync, readdirSync } from 'node:fs';
import { createRequire } from 'node:module';
import test from 'node:test';

const node = new URL('../pkg/node/', import.meta.url);
const built = existsSync(node)
  ? [node, ...readdirSync(node, { withFileTypes: true }).filter((e) => e.isDirectory()).map((e) => new URL(`${e.name}/`, node))]
      .map((dir) => new URL('safe_cex_wasm.js', dir).pathname)
      .filter((path) => existsSync(path))
  : [];

test('a rule fires in every built module', { skip: !built.length && 'needs a wasm build' }, () => {
  for (const path of built) {
    const { SpikeEngineHost } = createRequire(import.meta.url)(path);
    assert.equal(typeof SpikeEngineHost, 'function', path);
    const host = new SpikeEngineHost(JSON.stringify({ host: 'test', account: 'Main', accountKey: 'key' }));
    const call = (now, input) => JSON.parse(host.call(JSON.stringify({ now, view: { venue: 'binance' }, call: input })));
    call(0, { op: 'setSettingsCurrent', current: true, revision: 1 });
    call(0, { op: 'setStanding', standing: 'holder', takeover: false });
    const rule = {
      id: 'r1', account: 'Main', accountKey: 'key', symbol: 'BTCUSDT', armed: true, armedAt: 1, updatedAt: 1,
      trigger: { windowMs: 60_000, threshold: { kind: 'absolute', value: 300 }, direction: 'either' },
      repeat: { mode: 'once' },
      actions: [{ kind: 'open', side: 'buy', size: 0.5, execution: { style: 'market' } }],
    };
    assert.deepEqual(call(0, { op: 'configure', rules: [rule], firings: {} }).watchedSymbols, ['BTCUSDT']);
    call(0, { op: 'observe', symbol: 'BTCUSDT', last: 42_400 });
    const { steps } = call(1_000, { op: 'observe', symbol: 'BTCUSDT', last: 42_000 });
    assert.deepEqual(steps.map((step) => step.step), ['record'], path);
    assert.throws(() => host.call('{}'), /missing field/);
    host.free();
  }
});
