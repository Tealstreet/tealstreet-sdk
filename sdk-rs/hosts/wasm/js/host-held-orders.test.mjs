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
  assert.equal(host.holdOrders('BTCUSDT', 100, 1_000), true);
  assert.deepEqual(calls, [['BTCUSDT', 105, 1_005, 5, '']]);
  assert.deepEqual(events, ['orders.held']);
  host.dispose();
  assert.equal(host.unansweredOrders(), undefined);
  assert.equal(host.holdOrders('BTCUSDT', 0, 0), false);
});

test('unconfirmed orders are told apart by coin and side, from the whole account and from no answer', () => {
  const ask = (named) => rig({ unconfirmedOrders: () => named }).unconfirmedOrders();
  assert.deepEqual(ask('+BTCUSDT,-ETH-PERP,=SOLUSDT'), {
    kind: 'coins',
    coins: [{ symbol: 'BTCUSDT', side: 'buy' }, { symbol: 'ETH-PERP', side: 'sell' }, { symbol: 'SOLUSDT' }],
  });
  assert.deepEqual(ask(''), { kind: 'coins', coins: [] });
  assert.deepEqual(ask('=,+BTCUSDT'), { kind: 'account' });
  assert.deepEqual(ask(undefined), { kind: 'cannotTell' });
  assert.deepEqual(rig({}).unconfirmedOrders(), { kind: 'cannotTell' });
  const disposed = rig({ unconfirmedOrders: () => '+BTCUSDT' });
  disposed.dispose();
  assert.deepEqual(disposed.unconfirmedOrders(), { kind: 'cannotTell' });
});

test('a hold is refused while a group of requests is handed off, and the host says so', () => {
  const host = rig({ holdOrders: () => '[]' });
  assert.equal(host.handingOffHttp, false);
  const { managedHttp } = host;
  host.managedHttp = { groupHandoff: {} };
  assert.equal(host.handingOffHttp, true);
  assert.throws(() => host.holdOrders('BTCUSDT', 0, 0), /handoff/);
  host.managedHttp = managedHttp;
  assert.equal(host.holdOrders('BTCUSDT', 0, 0), true);
});

test('the stops apart from a held order pass on, and an older or disposed engine names none', () => {
  const calls = [];
  const host = rig({
    stopsApart: (symbol) => (symbol === 'BTCUSDT' ? 'one,two' : ''),
    holdOrders: (...args) => {
      calls.push(args);
      return '[]';
    },
  });
  assert.deepEqual(host.stopsApart('BTCUSDT'), ['one', 'two']);
  assert.deepEqual(host.stopsApart('ETHUSDT'), []);
  host.holdOrders('BTCUSDT', 0, 0, ['one', 'two']);
  assert.equal(calls[0][4], 'one,two');
  host.dispose();
  assert.deepEqual(host.stopsApart('BTCUSDT'), []);
  assert.deepEqual(rig({}).stopsApart('BTCUSDT'), []);
});

test('an older engine names nothing and takes no hold', () => {
  assert.equal(rig({}).unansweredOrders(), undefined);
  assert.equal(rig({}).holdOrders('BTCUSDT', 0, 0), false);
});

test('a position read reaches the engine as JSON, and an older or disposed engine takes none', () => {
  const calls = [];
  const positionsRead = (...args) => {
    calls.push(args);
    return true;
  };
  const host = rig({ positionsRead });
  const read = { skipped: [], open: [{ symbol: 'BTCUSDT', side: 'long', contracts: 2 }] };
  assert.equal(host.positionsRead(7, read), true);
  assert.deepEqual(calls, [[7, JSON.stringify(read)]]);
  host.dispose();
  assert.equal(host.positionsRead(7, read), false);
  assert.equal(rig({}).positionsRead(7, read), false);
});

test('a close is sent anyway under its own command, and no other one is', async () => {
  const calls = [];
  const done = (json) => JSON.stringify([{ op: 'done', command: JSON.parse(json).command, result: '[]' }]);
  const engine = {
    closesAnyway: (command) => calls.push(['anyway', command]),
    command: (json) => {
      calls.push(['command', JSON.parse(json).command]);
      return done(json);
    },
  };
  const host = rig(engine);
  const place = { op: 'placeOrders', orders: [] };
  await host.command(place, { anyway: true });
  await host.command(place);
  const [[, first]] = calls;
  assert.deepEqual(calls, [['anyway', first], ['command', first], ['command', first + 1]]);
  assert.equal(host.takesAnyway, true);
  host.dispose();
  assert.equal(host.takesAnyway, false);
  const older = rig({});
  assert.equal(older.takesAnyway, false);
  await assert.rejects(older.command(place, { anyway: true }), { outcome: 'notSent' });
});

test('a Spot sell may be sent anyway only where the engine says so', () => {
  assert.equal(rig({ spotSellsOwnCoins: () => true }).spotSellsOwnCoins(), true);
  assert.equal(rig({ spotSellsOwnCoins: () => false }).spotSellsOwnCoins(), false);
  assert.equal(rig({}).spotSellsOwnCoins(), false);
});
