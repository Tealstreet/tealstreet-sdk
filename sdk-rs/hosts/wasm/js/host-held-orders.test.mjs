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

test('what is unanswered passes on, and a hold runs its actions on the host clock', () => {
  const calls = [];
  const events = [];
  const engine = {
    command: () => '[]',
    unansweredOrders: () => 'BTCUSDT',
    holdOrders: (...args) => {
      calls.push(args);
      return JSON.stringify([{ op: 'event', level: 'info', code: 'orders.held', message: 'held', fields: {} }]);
    },
  };
  const transport = { now: () => 5, setTimeout: () => 1, clearTimeout() {}, request() {} };
  const host = new EngineHost(engine, transport, { onEvent: (event) => events.push(event.code) });
  assert.equal(host.unansweredOrders(), 'BTCUSDT');
  assert.equal(host.holdOrders('BTCUSDT,ETHUSDT'), true);
  assert.deepEqual(calls, [['BTCUSDT,ETHUSDT', 5]]);
  assert.deepEqual(events, ['orders.held']);
  host.dispose();
  assert.equal(host.unansweredOrders(), undefined);
  assert.equal(host.holdOrders('BTCUSDT'), false);
});

test('an older engine names nothing and takes no hold', () => {
  assert.equal(rig({}).unansweredOrders(), undefined);
  assert.equal(rig({}).holdOrders('BTCUSDT'), false);
});
