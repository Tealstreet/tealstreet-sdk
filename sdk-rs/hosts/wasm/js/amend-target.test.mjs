import assert from 'node:assert/strict';
import test from 'node:test';
import { amendTargetOf } from './amend-target.mjs';
import { ExchangeError } from './host.mjs';

test('an amend target copies only its closed facts', () => {
  const target = { orderType: 'stop_market', reduceOnly: false, market: 'builderPerp' };
  assert.deepEqual(amendTargetOf({ ...target, symbol: 'BTC-PERP', price: 1 }), target);
  for (const value of [
    undefined, null, [], 'x',
    { ...target, orderType: 'stop' },
    { ...target, reduceOnly: 'false' },
    { ...target, market: 'BTC-PERP' },
  ]) assert.equal(amendTargetOf(value), undefined);
});

test('an exchange error keeps a valid amend target and drops an invalid one', () => {
  const amendTarget = { orderType: 'limit', reduceOnly: true, market: 'perp' };
  assert.deepEqual(new ExchangeError('refused', { amendTarget }).amendTarget, amendTarget);
  assert.equal(new ExchangeError('refused', { amendTarget: { ...amendTarget, market: 'x' } }).amendTarget, undefined);
});
