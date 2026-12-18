import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { loadPlannedStopPolicy } from '../hosts/wasm/js/planned-stop-policy.mjs';
import { initSync } from '../hosts/wasm/pkg/web/bybit/planned_stop_policy.js';

test('the independently loaded wasm exposes the policy and isolates tracker state', async () => {
  const module = readFileSync(new URL('../hosts/wasm/pkg/web/bybit/planned_stop_policy_bg.wasm', import.meta.url));
  initSync({ module });
  const [first, second] = await Promise.all([loadPlannedStopPolicy(), loadPlannedStopPolicy()]);
  try {
    const run = (tracker, command) => JSON.parse(tracker.command(JSON.stringify(command)));
    const key = { account: 'account', symbol: 'BTCUSDT', side: 'long' };

    assert.equal(run(first, { kind: 'attachesStopOnResting', venue: 'bybitinverse', conditional: false }), true);
    assert.equal(run(first, { kind: 'holdDecision', venue: 'bybit', sideOpen: false, mayBeOpening: false, onStopSide: true }), 'hold');
    run(first, { kind: 'latch', key, sendId: 'open-1' });
    assert.equal(run(first, { kind: 'isLatched', key }), true);
    assert.equal(run(second, { kind: 'isLatched', key }), false);
  } finally {
    first.free();
    second.free();
  }
});
