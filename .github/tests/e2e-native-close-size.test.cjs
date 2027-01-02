const assert = require('node:assert/strict');
const { readFileSync } = require('node:fs');
const { stripTypeScriptTypes } = require('node:module');
const { resolve } = require('node:path');
const test = require('node:test');
const { runInNewContext } = require('node:vm');

const source = stripTypeScriptTypes(readFileSync(resolve(__dirname, '../../apps/web/cypress/e2e/spec.cy.ts'), 'utf8'));
const declaration = (name) => {
  const start = source.indexOf(`const ${name} =`);
  assert.ok(start >= 0, `locate ${name}`);
  const end = source.indexOf('\n};', start);
  assert.ok(end > start, `locate the end of ${name}`);
  return source.slice(start, end + 3);
};
const sizeHelper = declaration('nativeCloseSize');
const position = (contractsNative) => ({
  symbol: 'BTCUSDT',
  side: 'long',
  contracts: 4,
  notional: 60000,
  extra: { contractsNative },
  market: { contractSize: 0.01, isInverse: false, precision: { amount: 1 } },
});
const exchange = (contractsNative) => ({ store: { positions: [position(contractsNative)] } });
const nativeSize = (exch) =>
  runInNewContext(`${sizeHelper}; nativeCloseSize(exch, 'BTCUSDT', 'long')`, {
    exch,
    adjust: (amount) => Math.floor(amount),
  });

test('close size is the exact native value, independent of derived size, precision and market metadata', () => {
  const exch = exchange(1.375);
  assert.equal(nativeSize(exch), 1.375);
  exch.store.positions[0].market.isInverse = true;
  assert.equal(nativeSize(exch), 1.375);
  delete exch.store.positions[0].market;
  assert.equal(nativeSize(exch), 1.375);
});

test('unknown or invalid native sizes refuse even when base and notional sizes are available', () => {
  for (const value of [undefined, null, 0, -1, NaN, Infinity, -Infinity, '2', '']) {
    assert.equal(nativeSize(exchange(value)), undefined, `native size ${String(value)}`);
  }
  assert.equal(nativeSize({ store: { positions: [] } }), undefined);
  assert.equal(nativeSize({ store: {} }), undefined);
  const otherSide = exchange(2);
  otherSide.store.positions[0].side = 'short';
  assert.equal(nativeSize(otherSide), undefined);
});

function runClose(name, contractsNative, options = {}) {
  const orders = [];
  const logs = [];
  const pending = [];
  const exch = exchange(contractsNative);
  exch.placeOrder = async (order) => {
    options.events?.push('submit');
    orders.push(order);
    return ['synthetic-order'];
  };
  exch.cancelOrders = async (batch) => orders.push(...batch);
  const accountName = 'synthetic-account';
  const getStores = () => {
    const current = win.__getStoreSnapshot();
    if (!current) return current;
    const stores = Object.fromEntries(
      Object.entries(current).map(([name, data]) => [
        name,
        {
          orders: data.orders,
          positions: data.positions,
          displayedPositions: options.displayed ?? [],
          loaded: { orders: true, positions: true, positionsComplete: true, ...options.loaded },
        },
      ]),
    );
    exch.store = stores[accountName];
    return stores;
  };
  if (options.prepare) exch.setMaxSlippage = options.prepare;
  const eac = { getExchanges: () => options.exchanges ?? new Map([[accountName, exch]]), getStores };
  const win = {
    exchangeAccountController: options.noController ? undefined : eac,
    __getStoreSnapshot:
      options.snapshot || (() => ({ [accountName]: { orders: [], positions: [position(contractsNative)] } })),
  };
  // Cypress inserts commands scheduled by a callback ahead of the rest
  // of the queue. Drain them in that order so retries precede convergence.
  const enqueue = (callback) => {
    pending.push(callback);
  };
  async function drain() {
    while (pending.length) {
      const next = pending.shift();
      const rest = pending.splice(0);
      await next(win);
      pending.push(...rest);
    }
  }
  const cy = {
    log() {},
    wait() {},
    window: () => ({ then: enqueue, should: enqueue }),
    wrap: (value) => Promise.resolve(value),
    task: (_name, message) =>
      enqueue(() => {
        logs.push(message);
        if (message.includes('[flatten:foreign]')) options.events?.push('audit');
      }),
    then: (_options, callback) => {
      let value;
      enqueue(async () => {
        value = await callback();
      });
      return { then: (next) => enqueue(() => next(value)) };
    },
  };
  const guard = source.slice(
    source.indexOf('const allowForeignFlatten ='),
    source.indexOf('const closeAllPositionsViaController ='),
  );
  const helpers = name.startsWith('flatten')
    ? source.slice(
        source.indexOf('const closeAllPositionsViaController ='),
        source.indexOf('const getOpenOrderAmountFromStore ='),
      ) + declaration('flattenOrders')
    : declaration(name);
  runInNewContext(`${sizeHelper}; ${guard}; ${helpers}; ${name}('long');`, {
    actionWaitTime: 0,
    slowUpdateExtraWaitTime: 0,
    recoverHostedOpenOrdersForE2E() {},
    recoverHostedSymbolPositionsForE2E() {},
    expect: (actual) => ({ to: { eq: (expected) => assert.equal(actual, expected) } }),
    Cypress: { env: () => options.maintenance },
    getAccount: () => ({ name: accountName }),
    cy,
    symbol: 'BTCUSDT',
    exchangeConfig: { exchange: 'paradex' },
    getParadexExchangeForE2E: () => ({ accountName, eac, exch }),
    PositionSide: { Long: 'long' },
    OrderSide: { Buy: 'buy', Sell: 'sell' },
    OrderTimeInForce: { ImmediateOrCancel: 'ImmediateOrCancel' },
    adjust: (amount) => Math.floor(amount),
  });
  return { done: drain(), orders, logs };
}

test('cleanup logs a refusal and sends no close order when native size is unknown', async () => {
  const result = runClose('closeAllPositionsViaController', undefined);
  await result.done;
  assert.equal(result.orders.length, 0);
  assert.ok(result.logs.some((line) => /skipped.*native.*(?:unknown|unavailable|invalid)/i.test(line)));
});

test('cleanup sends the exact native size when known', async () => {
  const result = runClose('closeAllPositionsViaController', 1.375);
  await result.done;
  assert.equal(result.orders.length, 1);
  assert.equal(result.orders[0].amount, 1.375);
  assert.equal(result.orders[0].reduceOnly, true);
});

test('Paradex close fails explicitly before submitting an unknown native size', async () => {
  const result = runClose('closePositionWithMarketOrderForE2E', undefined);
  await assert.rejects(result.done, /native.*(?:unknown|unavailable|invalid)/i);
  assert.equal(result.orders.length, 0);
});

test('Paradex close submits the exact native size when known', async () => {
  const result = runClose('closePositionWithMarketOrderForE2E', 1.375);
  await result.done;
  assert.equal(result.orders.length, 1);
  assert.equal(result.orders[0].amount, 1.375);
  assert.equal(result.orders[0].reduceOnly, true);
});

const snapshot = (overrides = {}) => ({
  'synthetic-account': { orders: [{ status: 'open', symbol: 'BTCUSDT' }], positions: [position(1)], ...overrides },
});

for (const action of ['cancelAllOrdersViaController', 'closeAllPositionsViaController']) {
  test(action + ' checks account, orders and positions before any mutation', async () => {
    for (const state of [
      null,
      {},
      { other: snapshot()['synthetic-account'] },
      { ...snapshot(), other: {} },
      snapshot({ orders: [{ status: 'creating', symbol: 'BTCUSDT' }] }),
      snapshot({ orders: [{ status: 'unknown', symbol: 'OTHER' }] }),
      snapshot({ orders: null }),
      snapshot({ positions: undefined }),
      snapshot({ positions: [{ ...position(1), contracts: null }] }),
      snapshot({ positions: [position(1), { ...position(1), symbol: 'OTHER' }] }),
      snapshot({ orders: [{ status: 'open', symbol: 'OTHER' }] }),
    ]) {
      const result = runClose(action, 1, { snapshot: () => state, maintenance: 'false' });
      await assert.rejects(result.done, /Refusing cleanup/);
      assert.equal(result.orders.length, 0);
    }
  });

  test(action + ' refuses stale or incomplete tables even during maintenance', async () => {
    for (const loaded of [
      { orders: false },
      { positions: false },
      { positionsComplete: undefined },
      { ordersStale: true },
      { positionsStale: true },
    ]) {
      const result = runClose(action, 1, { snapshot, loaded, maintenance: 'true' });
      await assert.rejects(result.done, /stale or incomplete/);
      assert.equal(result.orders.length, 0);
    }
  });

  test(action + ' revalidates a changed account on the next attempt', async () => {
    let state = snapshot();
    const options = { snapshot: () => state };
    const first = runClose(action, 1, options);
    await first.done;
    assert.equal(first.orders.length, 1);
    state = snapshot({ orders: [{ status: 'open', symbol: 'OTHER' }] });
    const retry = runClose(action, 1, options);
    await assert.rejects(retry.done, /Refusing cleanup/);
    assert.equal(retry.orders.length, 0);
  });
}

test('maintenance permits foreign positions only, never another account or unrelated orders', async () => {
  const action = 'cancelAllOrdersViaController';
  const run = (state) => runClose(action, 1, { snapshot: () => state, maintenance: 'true' });
  const allowed = run(snapshot({ positions: [{ ...position(1), symbol: 'OTHER' }] }));
  await allowed.done;
  assert.equal(allowed.orders.length, 1);
  for (const state of [{ ...snapshot(), other: {} }, snapshot({ orders: [{ status: 'open', symbol: 'OTHER' }] })]) {
    const denied = run(state);
    await assert.rejects(denied.done, /Refusing cleanup/);
    assert.equal(denied.orders.length, 0);
  }
});

test('a change during asynchronous close preparation prevents submission', async () => {
  const loaded = {};
  const result = runClose('closeAllPositionsViaController', 1, {
    snapshot,
    loaded,
    prepare: async () => {
      loaded.positionsStale = true;
    },
  });
  await assert.rejects(result.done, /stale or incomplete/);
  assert.equal(result.orders.length, 0);
});

for (const action of ['flattenOrders', 'flattenPositions']) {
  test(action + ' stops when the account changes between retry scheduling and execution', async () => {
    let reads = 0;
    const changedAt = action === 'flattenOrders' ? 3 : 4;
    const result = runClose(action, 1, {
      snapshot: () => (++reads < changedAt ? snapshot() : { other: snapshot()['synthetic-account'] }),
    });
    await assert.rejects(result.done, /Refusing cleanup/);
    assert.equal(reads, changedAt);
    assert.equal(result.orders.length, 1);
  });

  test(action + ' requires a fresh final snapshot even after the retry sees empty tables', async () => {
    let reads = 0;
    const loaded = {};
    const result = runClose(action, 1, {
      loaded,
      snapshot: () => {
        if (++reads === 3) loaded.positions = false;
        return snapshot({ orders: [], positions: [] });
      },
    });
    await assert.rejects(result.done, /stale or incomplete/);
    assert.equal(result.orders.length, 0);
  });
}

test('maintenance logs a foreign close to the task log and uses the exact native size', async () => {
  const events = [];
  const result = runClose('closeAllPositionsViaController', 1, {
    events,
    snapshot: () => snapshot({ orders: [], positions: [{ ...position(2), symbol: 'OTHER' }] }),
    maintenance: 'true',
  });
  await result.done;
  assert.equal(result.orders.length, 1);
  assert.deepEqual(events, ['audit', 'submit']);
  assert.equal(result.orders[0].symbol, 'OTHER');
  assert.equal(result.orders[0].amount, 2);
  assert.ok(result.logs.some((message) => message.includes('[flatten:foreign]') && message.includes('OTHER')));
});

test('missing controllers and mismatched exchanges cannot mutate accounts', async () => {
  for (const action of ['cancelAllOrdersViaController', 'closeAllPositionsViaController']) {
    for (const options of [
      { noController: true },
      { exchanges: new Map() },
      { exchanges: new Map([['synthetic-account', exchange(1)]]) },
    ]) {
      const result = runClose(action, 1, { snapshot, ...options });
      await assert.rejects(result.done, /Cleanup controller unavailable|Refusing cleanup/);
      assert.equal(result.orders.length, 0);
    }
  }
});

test('raw exposure blocks cancellation and convergence even with an empty display', async () => {
  for (const action of ['cancelAllOrdersViaController', 'flattenPositions']) {
    for (const row of [
      { ...position(1), symbol: 'OTHER' },
      { ...position(undefined), contracts: 0, notional: 100 },
      { ...position(1), contracts: 0, notional: 0 },
      { ...position(undefined), contracts: 0, notional: null },
    ]) {
      const result = runClose(action, 1, { snapshot: () => snapshot({ positions: [row] }), displayed: [] });
      await assert.rejects(result.done, /Refusing cleanup/);
      assert.equal(result.orders.length, 0);
    }
  }
});

test('a stale first preparation aborts the whole batch and the in-test Paradex close', async () => {
  for (const action of ['closeAllPositionsViaController', 'closePositionWithMarketOrderForE2E']) {
    const loaded = {};
    let preparations = 0;
    const result = runClose(action, 1, {
      loaded,
      snapshot: () => snapshot({ positions: [position(1), { ...position(1), side: 'short' }] }),
      prepare: async () => {
        preparations++;
        loaded.positionsStale = true;
      },
    });
    await assert.rejects(result.done, /stale or incomplete/);
    assert.equal(preparations, 1);
    assert.equal(result.orders.length, 0);
  }
});
