import type { ExchangeAccountConfig } from '@tealstreet/cli-core';
import type { ClientOrderLookup } from '@tealstreet/safe-cex/src/exchanges/clientOrderId';
import type { ExchangeName, Order, Ticker } from '@tealstreet/safe-cex/src/types';

import { afterEach, beforeEach, expect, it, vi } from 'vitest';
import { BaseExchange } from '@tealstreet/safe-cex/src/exchanges/base';
import { RustEngineExchange } from '@tealstreet/safe-cex/src/exchanges/rust/rust.exchange';
import { FrameStore } from '@tealstreet/safe-cex/src/store/frameStore';
import { nativeFixture } from '@tealstreet/safe-cex/src/__tests__/cutover/nativeFixture';
import { adoptEngineCapabilities } from '@tealstreet/safe-cex/src/__tests__/fixtures/engineCapabilities';
import { LOADED_FLAG } from '@tealstreet/safe-cex-wasm/wire';
import { OrderSide, OrderStatus, OrderType } from '@tealstreet/safe-cex/src/types';
import { ChaserOrderInstance } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderInstance';
import { chaserOrderManagerInstance as chasers } from '@tealstreet/safe-cex/src/webworker/chaserOrder/ChaserOrderManager';
import { TwapInstance } from '@tealstreet/safe-cex/src/webworker/twap/TwapInstance';
import { twapManager } from '@tealstreet/safe-cex/src/webworker/twap/TwapManager';
import { ExchangeManager } from './exchange-manager';
import { setupExchangeListeners } from './exchange-listeners';
import { createStandalonePlatformAdapter } from './platform-adapter';
import { getStorageOwner, selectStorageOwner } from './storage-context';

vi.mock('../../../packages/safe-cex/src/health/ExchangeHealthMonitor', () => ({
  ExchangeHealthMonitor: class {
    dispose() {}
  },
}));

const account: ExchangeAccountConfig = { name: 'Main', exchange: 'bitget', apiKey: 'fixture', apiSecret: 'fixture' };
const options = { symbol: 'FILUSDT', size: 1, side: OrderSide.Buy, maxAttempts: 10, delay: 1000 };
const ticker = (bid: number): Ticker => ({
  id: 'FILUSDT',
  symbol: 'FILUSDT',
  bid,
  ask: bid + 0.001,
  last: bid,
  mark: bid,
  index: bid,
  percentage: 0,
  openInterest: 0,
  fundingRate: 0,
  fundingTime: 0,
  volume: 0,
  quoteVolume: 0,
});
const order = (id = 'A-order', price = 5): Order => ({
  id,
  symbol: 'FILUSDT',
  type: OrderType.Limit,
  status: OrderStatus.Open,
  side: OrderSide.Buy,
  price,
  amount: 1,
  filled: 0,
  remaining: 1,
  reduceOnly: false,
  lastUpdate: 0,
});
const deferred = <T>() => {
  let resolve!: (value: T) => void;
  let reject!: (error: Error) => void;
  const promise = new Promise<T>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
};
const exchange = (name: ExchangeName) => {
  const store = new FrameStore();
  store.apply(
    nativeFixture(
      {
        markets: [
          {
            reduceOnlyMarket: false,
            id: 'FILUSDT',
            symbol: 'FILUSDT',
            base: 'FIL',
            quote: 'USDT',
            active: true,
            precision: { price: 0.001, amount: 1 },
            limits: { amount: { min: 1, max: 10000 }, leverage: { min: 1, max: 100 } },
          },
        ],
        tickers: [ticker(5)],
      },
      store.markets.map((row) => row.symbol),
    ),
  );
  const result = new BaseExchange(name, { key: 'fixture', secret: 'fixture' }, store);
  vi.spyOn(result, 'placeOrder').mockResolvedValueOnce(['A-order']).mockResolvedValue(['A-replacement']);
  vi.spyOn(result, 'cancelOrders').mockResolvedValue();
  return result;
};

async function session(name: ExchangeName = 'bitget', a = exchange(name)) {
  selectStorageOwner('deferred-A');
  const b = exchange('bitget');
  vi.mocked(b.placeOrder).mockReset().mockResolvedValue(['B-order']);
  const adapter = createStandalonePlatformAdapter();
  const manager = new ExchangeManager({
    createExchange: vi.fn().mockResolvedValueOnce(a).mockResolvedValueOnce(b),
    startExchange: vi.fn(),
    stopExchange: adapter.stopExchange,
    updateAccount: vi.fn(),
  });
  await manager.enable(account);
  const notices: { owner: string | null; type: string; message: string }[] = [];
  const recordFill = vi.fn();
  const info = vi.fn();
  setupExchangeListeners(
    a,
    {
      adapter: { printSuccess: vi.fn(), printError: vi.fn() },
      logger: { info },
      recordFill,
      isMonitorMode: () => true,
      getCurrentAccountName: () => 'Main',
      getHealthMonitor: () => undefined,
      addWatchMessage: (type, message) => notices.push({ owner: getStorageOwner(), type, message }),
    },
    'Main',
  );
  const old = new ChaserOrderInstance(a, options);
  const start = async () => {
    chasers.add(old);
    await vi.advanceTimersByTimeAsync(0);
  };
  const startResting = async () => {
    await start();
    a.store.apply(
      nativeFixture(
        { orders: [order()] },
        a.store.markets.map((row) => row.symbol),
      ),
    );
    await vi.advanceTimersByTimeAsync(1100);
    a.emitter.emit('update', a.store.data);
    await vi.advanceTimersByTimeAsync(50);
  };
  const switchToB = async () => {
    selectStorageOwner('deferred-B');
    expect(a.isDisposed).toBe(true);
    await manager.enable(account);
    const current = new ChaserOrderInstance(b, options);
    chasers.add(current);
    await vi.advanceTimersByTimeAsync(0);
    expect(chasers.instances).toEqual([current]);
    return current;
  };
  const workingB = () => {
    expect(b.placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ symbol: 'FILUSDT', amount: 1 }));
    expect(b.cancelOrders).not.toHaveBeenCalled();
    expect(chasers.instances).toHaveLength(1);
    expect(chasers.instances[0].exchange).toBe(b);
    expect(chasers.instances[0].isStopped).toBe(false);
    expect(chasers.instances[0].remainingSize).toBe(1);
    expect(notices).toEqual([]);
  };
  return { a, b, manager, old, notices, info, recordFill, start, startResting, switchToB, workingB };
}

beforeEach(() => vi.useFakeTimers());
afterEach(async () => {
  for (const chase of [...chasers.instances]) chasers.cleanupExchange(chase.exchange);
  await vi.runAllTimersAsync();
  vi.useRealTimers();
  vi.restoreAllMocks();
});

it.each([false, true])('seals production retirement-warning delivery to its owner (active=%s)', async (active) => {
  const s = await session();
  const placement = deferred<string[]>();
  vi.mocked(s.a.placeOrder).mockReset().mockReturnValue(placement.promise);
  if (active) await s.start();
  await s.switchToB();
  placement.resolve(['A-late']);
  await vi.advanceTimersByTimeAsync(1100);
  s.a.emitter.emit('exec-log', { message: 'A late command output' });
  s.a.emitter.emit('fill', { orderId: 'A-order', side: OrderSide.Buy, amount: 0.5, symbol: 'FILUSDT', price: 5 });
  expect(s.info).not.toHaveBeenCalled();
  expect(s.recordFill).not.toHaveBeenCalled();
  s.workingB();
  await s.manager.stopAll();
});

it('retains the normal same-owner disposal warning', async () => {
  const s = await session();
  await s.startResting();
  await s.manager.stopAll();
  expect(s.notices).toEqual([
    {
      owner: 'deferred-A',
      type: 'warning',
      message: 'Chaser for FILUSDT was stopped because the exchange connection was disposed',
    },
  ]);
});

it.each(['cancel', 'fills'] as const)('fences active %s success and failure continuations', async (phase) => {
  for (const retire of [false, true]) {
    for (const reject of [false, true]) {
      const s = await session('grvt');
      const cancel = deferred<void>(),
        read = deferred<Map<string, number>>();
      const fills = vi.fn().mockResolvedValue(new Map([['A-order', 0.25]]));
      Object.assign(s.a, { fetchFillsForOrderIds: fills });
      await s.startResting();
      if (phase === 'cancel') vi.mocked(s.a.cancelOrders).mockImplementationOnce(() => cancel.promise);
      else fills.mockImplementationOnce(() => read.promise);
      s.a.store.apply(
        nativeFixture(
          { tickers: [ticker(6)] },
          s.a.store.markets.map((row) => row.symbol),
        ),
      );
      await vi.advanceTimersByTimeAsync(50);
      if (phase === 'cancel') expect(fills).not.toHaveBeenCalled();
      else expect(fills).toHaveBeenCalledExactlyOnceWith(['A-order']);
      const apply = vi.spyOn(s.old, 'setFilledAmount');
      if (retire) await s.switchToB();
      const emit = vi.spyOn(s.a.emitter, 'emit');
      if (phase === 'cancel') {
        if (reject) cancel.reject(new Error('cancel fixture refused'));
        else cancel.resolve();
      } else if (reject) read.reject(new Error('fill fixture refused'));
      else read.resolve(new Map([['A-order', 0.25]]));
      await vi.advanceTimersByTimeAsync(1100);
      if (retire) {
        if (phase === 'cancel') expect(fills).not.toHaveBeenCalled();
        expect(apply).not.toHaveBeenCalled();
        expect(s.a.placeOrder).toHaveBeenCalledTimes(1);
        expect(emit.mock.calls.filter(([op]) => ['error', 'warning', 'chaser:complete'].includes(op))).toEqual([]);
        s.workingB();
      } else if (reject) {
        expect(s.notices.some(({ type }) => type === 'error')).toBe(true);
        expect(s.old.isStopped).toBe(true);
      } else {
        expect(fills).toHaveBeenCalledWith(['A-order']);
        expect(apply).toHaveBeenCalledWith('A-order', 0.25);
        expect(s.a.placeOrder).toHaveBeenNthCalledWith(2, expect.objectContaining({ amount: 0.75, price: 6 }));
      }
      await s.manager.stopAll();
      await vi.runAllTimersAsync();
    }
  }
});

it.each(['retry', 'lookup-delay', 'lookup-reply', 'private-ws'] as const)('pins ownership during %s', async (phase) => {
  for (const retire of [false, true]) {
    const s = await session(phase === 'private-ws' ? 'bybitdemo' : 'bitget');
    const lookupReply = deferred<ClientOrderLookup>();
    const lookup = vi.spyOn(s.a, 'findOrderByClientOrderId').mockResolvedValue({ found: true, order: order() });
    if (phase === 'retry') {
      vi.spyOn(s.a, 'mintClientOrderId').mockReturnValue(undefined);
      vi.mocked(s.a.placeOrder).mockReset().mockResolvedValueOnce([]).mockResolvedValue(['A-order']);
    } else if (phase.startsWith('lookup')) {
      vi.spyOn(s.a, 'mintClientOrderId').mockReturnValue('A-client');
      vi.mocked(s.a.placeOrder).mockReset().mockRejectedValue(new Error('placement timed out'));
      if (phase === 'lookup-reply') lookup.mockImplementationOnce(() => lookupReply.promise);
    }
    await s.start();
    await vi.advanceTimersByTimeAsync(phase === 'lookup-reply' ? 1000 : 50);
    expect(s.a.placeOrder).toHaveBeenCalledTimes(phase === 'private-ws' ? 0 : 1);
    expect(lookup).toHaveBeenCalledTimes(phase === 'lookup-reply' ? 1 : 0);
    if (retire) await s.switchToB();
    if (phase === 'lookup-reply') lookupReply.resolve({ found: true, order: order() });
    if (phase === 'private-ws' && !retire) {
      s.a.store.apply(
        nativeFixture(
          {
            socketHealth: {
              publicInitialized: true,
              publicHealthy: true,
              privateInitialized: true,
              privateHealthy: true,
            },
          },
          s.a.store.markets.map((row) => row.symbol),
        ),
      );
    }
    await vi.advanceTimersByTimeAsync(2100);
    if (retire) {
      expect(s.a.placeOrder).toHaveBeenCalledTimes(phase === 'private-ws' ? 0 : 1);
      expect(lookup).toHaveBeenCalledTimes(phase === 'lookup-reply' ? 1 : 0);
      expect(s.old.currentOrderIds).toEqual([]);
      expect(s.a.emitter.hasListeners('update')).toBe(false);
      s.workingB();
    } else {
      expect(s.a.placeOrder).toHaveBeenCalledTimes(phase === 'retry' ? 2 : 1);
      expect(s.old.currentOrderIds).toEqual(['A-order']);
      expect(s.old.isStopped).toBe(false);
    }
    await s.manager.stopAll();
    await vi.runAllTimersAsync();
  }
});

it.each(['ticker', 'orders'] as const)('drops a queued %s check when its owner retires', async (phase) => {
  for (const retire of [false, true]) {
    const s = await session();
    await s.startResting();
    if (phase === 'ticker') {
      s.a.store.apply(
        nativeFixture(
          { tickers: [{ ...ticker(5), volume: 1 }] },
          s.a.store.markets.map((row) => row.symbol),
        ),
      );
      await vi.advanceTimersByTimeAsync(0);
      s.a.store.apply(
        nativeFixture(
          { tickers: [ticker(6)] },
          s.a.store.markets.map((row) => row.symbol),
        ),
      );
    } else {
      const cancel = deferred<void>();
      vi.mocked(s.a.cancelOrders).mockImplementationOnce(() => cancel.promise);
      s.a.store.apply(
        nativeFixture(
          { tickers: [ticker(6)] },
          s.a.store.markets.map((row) => row.symbol),
        ),
      );
      await vi.advanceTimersByTimeAsync(50);
      expect(s.old.pendingOrdersUpdate).toBe(true);
      s.a.store.apply(
        nativeFixture(
          { orders: [{ ...order(), lastUpdate: 1 }], tickers: [ticker(7)] },
          s.a.store.markets.map((row) => row.symbol),
        ),
      );
      await vi.advanceTimersByTimeAsync(0);
      cancel.resolve();
      await vi.advanceTimersByTimeAsync(0);
      s.a.store.apply(
        nativeFixture(
          { orders: [order('A-replacement', 6)] },
          s.a.store.markets.map((row) => row.symbol),
        ),
      );
      await vi.advanceTimersByTimeAsync(1000);
    }
    const placed = phase === 'ticker' ? 1 : 2;
    expect(s.a.placeOrder).toHaveBeenCalledTimes(placed);
    expect(vi.getTimerCount()).toBeGreaterThan(0);
    if (retire) await s.switchToB();
    const cancels = vi.mocked(s.a.cancelOrders).mock.calls.length;
    await vi.advanceTimersByTimeAsync(1100);
    if (retire) {
      expect(s.a.placeOrder).toHaveBeenCalledTimes(placed);
      expect(s.a.cancelOrders).toHaveBeenCalledTimes(cancels);
      s.workingB();
    } else {
      expect(s.a.placeOrder).toHaveBeenCalledTimes(placed + 1);
      expect(s.a.placeOrder).toHaveBeenLastCalledWith(
        expect.objectContaining({ amount: 1, price: phase === 'ticker' ? 6 : 7 }),
      );
    }
    await s.manager.stopAll();
    await vi.runAllTimersAsync();
  }
});

it.each(['direct', 'after STOP', 'after KEEP'] as const)('surfaces a pending Phemex cancel refusal before disconnect (%s)', async (mode) => {
  const s = await session('phemex');
  await s.startResting();
  const cancel = deferred<void>();
  vi.mocked(s.a.cancelOrders).mockReturnValueOnce(cancel.promise);
  const emit = vi.spyOn(s.a.emitter, 'emit');
  s.a.store.apply(nativeFixture(
    { tickers: [ticker(6)] },
    s.a.store.markets.map((row) => row.symbol),
  ));
  await vi.advanceTimersByTimeAsync(50);
  expect(s.a.cancelOrders).toHaveBeenCalledTimes(1);
  if (mode === 'after STOP') chasers.remove(s.old.id);
  if (mode === 'after KEEP') chasers.removeKeepOrder(s.old.id);
  const disconnect = createStandalonePlatformAdapter().stopExchange(s.a);
  await vi.advanceTimersByTimeAsync(0);
  expect(s.a.isDisposed).toBe(false);
  cancel.reject(Object.assign(new Error('Phemex trading is busy'), {
    kind: 'rateLimited', outcome: 'notSent', causeCode: 'PHEMEX_TRADING_CAPACITY',
  }));
  await disconnect;
  expect(s.a.isDisposed).toBe(true);
  expect(s.a.cancelOrders).toHaveBeenCalledTimes(1);
  expect(emit).toHaveBeenCalledWith('warning', expect.stringMatching(/A-order may still be open/));
});

it('lets STOP cancel the resting Phemex order after an ordinary repricing refusal during disconnect', async () => {
  const s = await session('phemex');
  await s.startResting();
  const repricing = deferred<void>();
  const cleanup = deferred<void>();
  vi.mocked(s.a.cancelOrders).mockReturnValueOnce(repricing.promise).mockReturnValueOnce(cleanup.promise);
  s.a.store.apply(nativeFixture({ tickers: [ticker(6)] }, s.a.store.markets.map((row) => row.symbol)));
  await vi.advanceTimersByTimeAsync(50);
  expect(s.a.cancelOrders).toHaveBeenCalledTimes(1);
  chasers.remove(s.old.id);
  const disconnect = createStandalonePlatformAdapter().stopExchange(s.a);
  await vi.advanceTimersByTimeAsync(0);
  expect(s.a.isDisposed).toBe(false);
  repricing.reject(Object.assign(new Error('Cancel was not sent'), { outcome: 'notSent', kind: 'invalidInput' }));
  await vi.advanceTimersByTimeAsync(0);
  expect(s.a.cancelOrders).toHaveBeenCalledTimes(2);
  expect(s.a.isDisposed).toBe(false);
  expect(s.notices).toContainEqual(expect.objectContaining({
    type: 'warning', message: expect.stringContaining('A-order may still be open'),
  }));
  cleanup.resolve();
  await disconnect;
  expect(s.a.isDisposed).toBe(true);
});

it.each([false, true])('finishes canceling a Phemex placement acknowledged during disconnect (partial=%s)', async (partial) => {
  const s = await session('phemex');
  const placement = deferred<string[]>();
  vi.mocked(s.a.placeOrder).mockReset().mockReturnValueOnce(placement.promise);
  await s.start();
  const disconnect = createStandalonePlatformAdapter().stopExchange(s.a);
  await vi.advanceTimersByTimeAsync(0);
  expect(s.a.isDisposed).toBe(false);
  if (partial) {
    placement.reject(Object.assign(new Error('Part of the placement failed'), {
      outcome: 'unknown', partialOrderIds: ['A-first', 'A-second'],
    }));
  } else placement.resolve(['A-first', 'A-second']);
  await disconnect;
  expect(vi.mocked(s.a.cancelOrders).mock.calls.map(([orders]) => orders.map(({ id }) => id)))
    .toEqual([['A-first'], ['A-second']]);
  if (partial) {
    expect(s.notices).toContainEqual(expect.objectContaining({
      type: 'warning', message: expect.stringContaining('orders may still be open'),
    }));
  }
  expect(s.a.isDisposed).toBe(true);
});

it('blocks a market TWAP slice and direct placement while Phemex disable drains a cancel', async () => {
  const a = new RustEngineExchange('phemex', { key: 'fixture', secret: 'fixture' }, exchange('phemex').store);
  const cancel = deferred<string[]>();
  const command = vi.fn(async (input: { op: string }) =>
    input.op.startsWith('cancel') ? cancel.promise : ['A-order']);
  Object.assign(a, { host: { command, flush: vi.fn(), dispose: vi.fn() }, nativeLoaded: LOADED_FLAG.MARKETS });
  vi.spyOn(a, 'syncAccountState').mockImplementation(() => {});
  adoptEngineCapabilities(a);
  const s = await session('phemex', a);
  await s.startResting();
  const twap = new TwapInstance(a, { postMessage: vi.fn() }, {
    accountName: 'Main', activeMarket: a.store.markets[0], size: 2, duration: 0.1,
    ordersCount: 2, side: OrderSide.Buy, chaserDelay: 1000, reduceOnly: false,
    randomnessPercentage: 0, useLimitOrders: false, useChaserOrders: false,
  }, vi.fn());
  twapManager.add(twap);
  await twap.start();
  const disable = s.manager.disable('Main');
  try {
    await vi.advanceTimersByTimeAsync(3200);
    expect(a.isDisposed).toBe(false);
    expect(command.mock.calls.map(([input]) => input.op)).toEqual(['placeOrders', 'placeOrders', 'cancelOrders']);
    await expect(a.placeOrder({ symbol: 'FILUSDT', amount: 1, side: OrderSide.Buy, type: OrderType.Market }))
      .rejects.toMatchObject({ outcome: 'notSent' });
    await expect(a.updateOrder({ order: order(), update: { price: 4 } }))
      .rejects.toMatchObject({ outcome: 'notSent' });
    await expect(s.manager.enable({ ...account, exchange: 'phemex' })).rejects.toThrow('still shutting down');
  } finally {
    cancel.resolve([]);
    await disable;
    await twap.terminate();
  }
  expect(a.isDisposed).toBe(true);
  expect(await s.manager.enable({ ...account, exchange: 'phemex' })).toBe(s.b);
});

it.each(['cleanup', 'late-placement'] as const)('fences the multi-ID %s cancel continuation', async (phase) => {
  for (const retire of [false, true]) {
    const s = await session();
    const placement = deferred<string[]>(),
      cancel = deferred<void>();
    vi.mocked(s.a.placeOrder).mockReset().mockReturnValue(placement.promise);
    vi.mocked(s.a.cancelOrders).mockImplementationOnce(() => cancel.promise);
    await s.start();
    if (phase === 'cleanup') {
      placement.resolve(['A-1', 'A-2']);
      await vi.advanceTimersByTimeAsync(1100);
    }
    chasers.remove(s.old.id);
    if (phase === 'late-placement') placement.resolve(['A-1', 'A-2']);
    await vi.advanceTimersByTimeAsync(0);
    expect(s.a.cancelOrders).toHaveBeenCalledExactlyOnceWith([expect.objectContaining({ id: 'A-1' })]);
    if (retire) await s.switchToB();
    cancel.resolve();
    await vi.advanceTimersByTimeAsync(1100);
    if (retire) {
      expect(s.a.cancelOrders).toHaveBeenCalledTimes(1);
      s.workingB();
    } else {
      expect(s.a.cancelOrders).toHaveBeenCalledTimes(2);
      expect(s.a.cancelOrders).toHaveBeenLastCalledWith([expect.objectContaining({ id: 'A-2' })]);
    }
    await s.manager.stopAll();
    await vi.runAllTimersAsync();
  }
});
