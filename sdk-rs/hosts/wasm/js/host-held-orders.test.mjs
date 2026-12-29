import assert from 'node:assert/strict';
import test from 'node:test';
import { EngineHost } from './host.mjs';

const rig = (methods) => {
  const engine = { command: () => '[]', ...methods };
  const transport = { now: () => 5, setTimeout: () => 1, clearTimeout() {}, request() {} };
  return new EngineHost(engine, transport, {});
};

test('heldOrders passes the engine names on, the account included', () => {
  assert.equal(rig({ heldOrders: () => 'BTCUSDT,ETHUSDT' }).heldOrders(), 'BTCUSDT,ETHUSDT');
  assert.equal(rig({ heldOrders: () => '' }).heldOrders(), '');
  assert.equal(rig({ heldOrders: () => undefined }).heldOrders(), undefined);
});

test('an older engine, or a disposed one, holds nothing', () => {
  assert.equal(rig({}).heldOrders(), undefined);
  const disposed = rig({ heldOrders: () => 'BTCUSDT' });
  disposed.dispose();
  assert.equal(disposed.heldOrders(), undefined);
});
