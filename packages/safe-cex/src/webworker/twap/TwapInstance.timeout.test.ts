import type { Order, StoreData } from '../../types';
import type { ChaserOrderInstance } from '../chaserOrder/ChaserOrderInstance';

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { Exchange } from '../../exchanges/base';
import { Market, OrderSide, OrderStatus, OrderType } from '../../types';
import { chaserOrderManagerInstance } from '../chaserOrder/ChaserOrderManager';
import { TwapInstance } from './TwapInstance';
import { twapManager } from './TwapManager';
import { TwapStatus } from './TwapStatus';
import { TwapOptions } from './TwapOptions';

const market: Market = {
  reduceOnlyMarket: false,
  id: 'BTCUSDT',
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  active: true,
  precision: { amount: 0.001, price: 0.01 },
  limits: {
    amount: { min: 0.001, max: 1000 },
    leverage: { min: 1, max: 100 },
  },
} satisfies Market;

function makeExchange() {
  const ticker = { symbol: 'BTCUSDT', last: 50000, bid: 49995, ask: 50005 };
  return {
    name: 'mock',
    store: {
      tickers: [ticker],
      tickersBySymbol: { BTCUSDT: ticker },
      orders: [],
      positions: [],
      markets: [market],
      marketsBySymbol: { BTCUSDT: market },
      updateIds: { orders: 0, positions: 0, tickers: 0, balance: 0 },
    },
    emitter: { on: vi.fn(), off: vi.fn(), emit: vi.fn() },
    on: vi.fn(),
    off: vi.fn(),
    placeOrder: vi.fn().mockResolvedValue(['order-mkt']),
    cancelOrders: vi.fn().mockResolvedValue(undefined),
  } as unknown as Exchange;
}

function makeWorker() {
  return { postMessage: vi.fn() } as unknown as Worker;
}

function baseOptions(overrides: Partial<TwapOptions> = {}): TwapOptions {
  return {
    accountName: 'a',
    activeMarket: market,
    size: 1.0,
    duration: 10, // 10 minutes
    ordersCount: 5, // → slice = 2 minutes = 120,000ms
    side: OrderSide.Buy,
    chaserDelay: 1000,
    reduceOnly: false,
    randomnessPercentage: 0,
    useLimitOrders: false,
    useChaserOrders: true,
    ...overrides,
  };
}

function lastChaser(): ChaserOrderInstance | undefined {
  const arr = chaserOrderManagerInstance.instances;
  return arr[arr.length - 1];
}

/** Filter placeOrder calls to just the type=Market ones — the chaser
 *  itself uses type=Limit, which is noise for the fallback assertions. */
function marketCalls(exchange: Exchange) {
  return (exchange.placeOrder as ReturnType<typeof vi.fn>).mock.calls
    .map((c) => c[0])
    .filter((o: { type: string }) => o.type === OrderType.Market);
}

describe('TwapInstance: an order blocked until orders are re-read', () => {
  const blocked = Object.assign(new Error('An earlier order hasn’t been confirmed.'), { causeCode: 'ORDER_FENCED' });
  const errors = (exchange: Exchange) =>
    (exchange.emitter.emit as ReturnType<typeof vi.fn>).mock.calls.filter(([event]) => event === 'error');
  const run = async (failure: Error, callerReportsPlacementFailures: boolean, remainder: boolean) => {
    const exchange = makeExchange();
    Object.assign(exchange, { options: { callerReportsPlacementFailures } });
    (exchange.placeOrder as ReturnType<typeof vi.fn>).mockRejectedValue(failure);
    const twap = new TwapInstance(exchange, makeWorker(), baseOptions({ useChaserOrders: false }), vi.fn());
    if (remainder) await (twap as unknown as { fireMarketRemainder(n: number): Promise<void> }).fireMarketRemainder(1);
    else await twap.start();
    twap.terminate();
    return errors(exchange);
  };

  it.each([true, false])('is reported as an error once (leftover order %s)', async (remainder) => {
    expect(await run(blocked, false, remainder)).toEqual([
      ['error', 'TWAP BTCUSDT order was not sent: An earlier order hasn’t been confirmed.'],
    ]);
  });

  it('is left to a host that reports placements itself, and other failures are not repeated', async () => {
    expect(await run(blocked, true, true)).toEqual([]);
    expect(await run(new Error('Insufficient margin'), false, true)).toEqual([]);
  });
});

describe('TwapInstance — twap chase timeout/fail policy', () => {
  beforeEach(() => {
    vi.useFakeTimers();
    // Drain singleton so tests don't bleed
    while (chaserOrderManagerInstance.instances.length > 0) {
      const inst = chaserOrderManagerInstance.instances[0];
      // Forcibly mark complete + remove without async cleanup
      try {
        chaserOrderManagerInstance.removeKeepOrder(inst.id);
      } catch {
        // fall through
      }
      if (chaserOrderManagerInstance.instances.includes(inst)) {
        // Brute-force in case removeKeepOrder didn't catch it
        const idx = chaserOrderManagerInstance.instances.indexOf(inst);
        if (idx >= 0) chaserOrderManagerInstance.instances.splice(idx, 1);
      }
    }
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('does not resend a capacity-refused Phemex split cancel at the deadline', async () => {
    const exchange = makeExchange();
    Object.assign(exchange, { name: 'phemex' });
    Object.assign(exchange.store, {
      observationIds: { orders: 0, positions: 0 },
      subscribeAccountObservations: () => () => {},
    });
    const split = ['first', 'second'].map((id) => ({
      id, symbol: 'BTCUSDT', price: 49995, amount: 0.1, filled: 0, status: OrderStatus.Open,
    }));
    exchange.store.orders.push(...(split as never[]));
    vi.mocked(exchange.placeOrder).mockResolvedValueOnce(['first', 'second']);
    const repricing = Promise.withResolvers<void>();
    const cleanupCancel = Promise.withResolvers<void>();
    vi.mocked(exchange.cancelOrders).mockReturnValueOnce(repricing.promise).mockReturnValueOnce(cleanupCancel.promise);
    const twap = new TwapInstance(exchange, makeWorker(), baseOptions({ timeoutPct: 50 }), vi.fn());
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(1000);
    const update = vi.mocked(exchange.on).mock.calls.find(([name]) => name === 'update')?.[1] as
      (store: Exchange['store']) => Promise<void>;
    await update(exchange.store);
    Object.assign(exchange.store.tickersBySymbol.BTCUSDT, { bid: 49996, ask: 50006 });
    exchange.store.updateIds.orders += 1;
    const repricingUpdate = update(exchange.store);
    await vi.advanceTimersByTimeAsync(0);
    expect(exchange.cancelOrders).toHaveBeenCalledExactlyOnceWith(split);
    await vi.advanceTimersByTimeAsync(59_000);
    repricing.reject(Object.assign(new Error('Phemex trading is busy'), {
      kind: 'rateLimited', outcome: 'notSent', causeCode: 'PHEMEX_TRADING_CAPACITY',
    }));
    await repricingUpdate;
    cleanupCancel.resolve();
    await vi.advanceTimersByTimeAsync(0);

    expect(exchange.cancelOrders).toHaveBeenCalledExactlyOnceWith(split);
    expect(exchange.emitter.emit).toHaveBeenCalledWith('warning', expect.stringMatching(/first, second may still be open/));
    expect(marketCalls(exchange)).toHaveLength(0);
    await twap.terminate();
  });

  it('does not schedule a timeout when timeoutPct is undefined (legacy useChaserOrders path)', async () => {
    const exchange = makeExchange();
    const inst = new TwapInstance(
      exchange,
      makeWorker(),
      baseOptions({ timeoutPct: undefined }),
      vi.fn(),
    );
    await inst.placeOrder(0.2);
    expect(chaserOrderManagerInstance.instances.length).toBe(1);

    // Advance well past any reasonable slice interval
    vi.advanceTimersByTime(5 * 60 * 1000);
    // Chaser still alive (no timeout was scheduled)
    expect(chaserOrderManagerInstance.instances.length).toBe(1);
    // No market fallback — the chaser places its own limits, but no
    // type=Market orders should have been fired.
    expect(marketCalls(exchange)).toHaveLength(0);
  });

  it('schedules a chaser when timeoutPct is set', async () => {
    const exchange = makeExchange();
    const inst = new TwapInstance(
      exchange,
      makeWorker(),
      baseOptions({ timeoutPct: 50, timeoutAction: 'market' }),
      vi.fn(),
    );
    await inst.placeOrder(0.2);
    expect(chaserOrderManagerInstance.instances.length).toBe(1);
  });

  describe('timeoutAction', () => {
    it("`market`: cancels chaser and fires market for the unfilled remainder", async () => {
      const exchange = makeExchange();
      const inst = new TwapInstance(
        exchange,
        makeWorker(),
        baseOptions({ timeoutPct: 50, timeoutAction: 'market' }),
        vi.fn(),
      );
      await inst.placeOrder(0.2);
      const chaser = lastChaser()!;
      expect(chaser).toBeDefined();
      expect(chaser.isStopped).toBe(false);

      // 50% of 120s = 60s
      vi.advanceTimersByTime(60_000);
      // Chaser should be removed from the manager
      expect(chaserOrderManagerInstance.instances).not.toContain(chaser);
      // A market order should have been fired for the full unfilled size
      const mkts = marketCalls(exchange);
      expect(mkts).toHaveLength(1);
      expect(mkts[0].side).toBe(OrderSide.Buy);
      expect(mkts[0].amount).toBe(0.2);
      expect(mkts[0].reduceOnly).toBe(false);
    });

    it("`next`: cancels chaser without firing a market", async () => {
      const exchange = makeExchange();
      const inst = new TwapInstance(
        exchange,
        makeWorker(),
        baseOptions({ timeoutPct: 50, timeoutAction: 'next' }),
        vi.fn(),
      );
      await inst.placeOrder(0.2);
      const chaser = lastChaser()!;

      vi.advanceTimersByTime(60_000);
      expect(chaserOrderManagerInstance.instances).not.toContain(chaser);
      expect(marketCalls(exchange)).toHaveLength(0);
    });

    it("does nothing when the chaser already filled before timeout", async () => {
      const exchange = makeExchange();
      const inst = new TwapInstance(
        exchange,
        makeWorker(),
        baseOptions({ timeoutPct: 50, timeoutAction: 'market' }),
        vi.fn(),
      );
      await inst.placeOrder(0.2);
      const chaser = lastChaser()!;
      // Simulate the chaser fully filling
      chaser.markComplete('Fully filled');
      chaser.subtractFilledSize({
        id: 'x',
        symbol: 'BTCUSDT',
        side: OrderSide.Buy,
        type: OrderType.Limit,
        status: 'closed',
        price: 50000,
        amount: 0.2,
        filled: 0.2,
        remaining: 0,
        reduceOnly: false,
        lastUpdate: 0,
      } as never);

      vi.advanceTimersByTime(60_000);
      expect(marketCalls(exchange)).toHaveLength(0);
    });
  });

  describe('failAction (chaser stopped before timeout with remaining)', () => {
    it("`market`: fires market for the unfilled remainder when timeout finds a stopped+unfilled chaser", async () => {
      const exchange = makeExchange();
      const inst = new TwapInstance(
        exchange,
        makeWorker(),
        baseOptions({
          timeoutPct: 50,
          timeoutAction: 'next', // ensure timeout-action wouldn't otherwise market
          failAction: 'market',
        }),
        vi.fn(),
      );
      await inst.placeOrder(0.2);
      const chaser = lastChaser()!;
      // Simulate chaser failure with remaining size
      chaser.markComplete('Reached maximum number of attempts');
      // remainingSize is still 0.2 because no fills happened

      vi.advanceTimersByTime(60_000);
      const mkts = marketCalls(exchange);
      expect(mkts).toHaveLength(1);
      expect(mkts[0].amount).toBe(0.2);
    });

    it("`next`: skips even when failed", async () => {
      const exchange = makeExchange();
      const inst = new TwapInstance(
        exchange,
        makeWorker(),
        baseOptions({
          timeoutPct: 50,
          timeoutAction: 'market', // would otherwise market
          failAction: 'next',
        }),
        vi.fn(),
      );
      await inst.placeOrder(0.2);
      const chaser = lastChaser()!;
      chaser.markComplete('Reached maximum number of attempts');

      vi.advanceTimersByTime(60_000);
      expect(marketCalls(exchange)).toHaveLength(0);
    });
  });

  describe('terminate cleanup', () => {
    it('cancels pending slice timeouts', async () => {
      const exchange = makeExchange();
      const inst = new TwapInstance(
        exchange,
        makeWorker(),
        baseOptions({ timeoutPct: 50, timeoutAction: 'market' }),
        vi.fn(),
      );
      await inst.placeOrder(0.2);

      await inst.terminate();
      // Even if we advance past the timeout, no market should fire
      // because terminate cleared the slice timer.
      vi.advanceTimersByTime(60_000);
      expect(marketCalls(exchange)).toHaveLength(0);
    });
  });

  describe('reduceOnly threading', () => {
    it('passes reduceOnly through to the fallback market order', async () => {
      const exchange = makeExchange();
      const inst = new TwapInstance(
        exchange,
        makeWorker(),
        baseOptions({
          reduceOnly: true,
          timeoutPct: 50,
          timeoutAction: 'market',
        }),
        vi.fn(),
      );
      await inst.placeOrder(0.2);
      vi.advanceTimersByTime(60_000);
      const mkts = marketCalls(exchange);
      expect(mkts).toHaveLength(1);
      expect(mkts[0].reduceOnly).toBe(true);
    });
  });
});

describe('Phemex CLI chaser settlement', () => {
  const clientOrderId = 'Tealstreet_slice';
  const timeoutMs = 2_000;
  let twap: TwapInstance;
  let exchange: Exchange;

  const venueOrder = (status: OrderStatus, cumulative?: number): Order => ({
    id: 'maker',
    clientOrderId,
    symbol: market.symbol,
    type: OrderType.Limit,
    side: OrderSide.Buy,
    status,
    price: 49995,
    amount: 0.3,
    filled: cumulative ?? 0,
    remaining: 0.3 - (cumulative ?? 0),
    lastUpdate: 0,
    reduceOnly: false,
    ...(cumulative !== undefined && { extra: { filledInPlacementUnits: cumulative } }),
  });

  beforeEach(() => {
    vi.useFakeTimers();
    exchange = Object.assign(makeExchange(), {
      name: 'phemex',
      mintClientOrderId: vi.fn().mockReturnValue(clientOrderId),
      findOrderByClientOrderId: vi.fn().mockResolvedValue({ found: false, definitive: false }),
    });
    Object.assign(exchange.store, { subscribeAccountObservations: vi.fn().mockReturnValue(vi.fn()) });
    vi.mocked(exchange.placeOrder).mockResolvedValueOnce(['maker']);
    twap = new TwapInstance(
      exchange,
      makeWorker(),
      baseOptions({ duration: 1, ordersCount: 3, timeoutPct: 10 }),
      vi.fn(),
    );
  });

  afterEach(async () => {
    await twap.terminate();
    chaserOrderManagerInstance.cleanupExchange(exchange);
    await vi.runAllTimersAsync();
    vi.useRealTimers();
  });

  it.each([true, false])('joins a lost placement before falling back (order found: %s)', async (found) => {
    const placement = Promise.withResolvers<string[]>();
    vi.mocked(exchange.placeOrder).mockReset().mockReturnValueOnce(placement.promise).mockResolvedValue(['market']);
    if (found) {
      vi.mocked(exchange.findOrderByClientOrderId).mockResolvedValueOnce({
        found: true,
        order: venueOrder(OrderStatus.Open),
      });
      vi.mocked(exchange.cancelOrders).mockImplementationOnce(async () => {
        exchange.store.orders.push(venueOrder(OrderStatus.Canceled, 0.05));
      });
    }
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(timeoutMs);
    expect(marketCalls(exchange)).toHaveLength(0);
    placement.reject(Object.assign(new Error('placement reply lost'), { outcome: 'unknown' }));
    await vi.advanceTimersByTimeAsync(5_000);

    expect(exchange.findOrderByClientOrderId).toHaveBeenCalledWith(market.symbol, clientOrderId);
    if (found) {
      expect(exchange.cancelOrders).toHaveBeenCalledTimes(1);
      expect(marketCalls(exchange)).toMatchObject([{ amount: 0.15 }]);
    } else {
      expect(exchange.cancelOrders).not.toHaveBeenCalled();
      expect(marketCalls(exchange)).toHaveLength(0);
      expect(exchange.emitter.emit).toHaveBeenCalledWith('error', expect.stringContaining('may still be open'));
    }
  });

  it('waits out PendingCancel and includes the intervening fills in the reprice', async () => {
    await twap.terminate();
    twap = new TwapInstance(exchange, makeWorker(), baseOptions(), vi.fn());
    await twap.placeOrder(0.3);
    exchange.store.orders.push(venueOrder(OrderStatus.Open));
    vi.mocked(exchange.cancelOrders).mockImplementationOnce(async () => {
      exchange.store.orders.splice(0, 1, venueOrder(OrderStatus.Canceling));
    });
    await vi.advanceTimersByTimeAsync(1_000);
    Object.assign(exchange.store.tickersBySymbol[market.symbol], { bid: 49996 });
    const update = vi.mocked(exchange.on).mock.calls.find(([event]) => event === 'update')?.[1] as (
      data: StoreData,
    ) => Promise<void>;
    const repricing = update(exchange.store as unknown as StoreData);
    await vi.advanceTimersByTimeAsync(0);
    expect(exchange.cancelOrders).toHaveBeenCalledTimes(1);
    expect(exchange.placeOrder).toHaveBeenCalledTimes(1);

    exchange.store.orders.splice(0, 1, venueOrder(OrderStatus.Canceled, 0.07));
    await vi.advanceTimersByTimeAsync(1_250);
    await repricing;
    expect(exchange.placeOrder).toHaveBeenNthCalledWith(
      2,
      expect.objectContaining({ amount: 0.23, type: OrderType.Limit }),
    );
  });

  it.each([false, true])('never resends a cancel whose outcome is unknown, and names its order (STOP: %s)', async (stop) => {
    vi.mocked(exchange.cancelOrders).mockRejectedValue(
      Object.assign(new Error('cancel reply lost'), { outcome: 'unknown' }),
    );
    exchange.store.orders.push(venueOrder(OrderStatus.Open));
    await twap.placeOrder(0.3);
    await vi.advanceTimersByTimeAsync(1_000);
    Object.assign(exchange.store.tickersBySymbol[market.symbol], { bid: 49996 });
    const update = vi.mocked(exchange.on).mock.calls.find(([event]) => event === 'update')?.[1] as (
      data: StoreData,
    ) => Promise<void>;
    void update(exchange.store as unknown as StoreData).catch(() => {});
    await vi.advanceTimersByTimeAsync(0);
    // The cancel has already failed; its fill lookups are still running.
    if (stop) chaserOrderManagerInstance.remove(chaserOrderManagerInstance.instances[0].id);
    await vi.advanceTimersByTimeAsync(20_000);

    expect(exchange.cancelOrders).toHaveBeenCalledTimes(1);
    expect(marketCalls(exchange)).toHaveLength(0);
    const named = vi.mocked(exchange.emitter.emit).mock.calls.filter(
      ([event, message]) => event === 'warning' && /maker may still be open/.test(String(message)),
    );
    expect(named).toHaveLength(1);
  });

  it('reports missing fills, not an open order, when an unanswered cancel took effect', async () => {
    vi.mocked(exchange.cancelOrders).mockImplementation(async () => {
      exchange.store.orders.splice(0, 1, venueOrder(OrderStatus.Canceled));
      throw Object.assign(new Error('cancel reply lost'), { outcome: 'unknown' });
    });
    exchange.store.orders.push(venueOrder(OrderStatus.Open));
    await twap.placeOrder(0.3);
    await vi.advanceTimersByTimeAsync(1_000);
    Object.assign(exchange.store.tickersBySymbol[market.symbol], { bid: 49996 });
    const update = vi.mocked(exchange.on).mock.calls.find(([event]) => event === 'update')?.[1] as (
      data: StoreData,
    ) => Promise<void>;
    void update(exchange.store as unknown as StoreData).catch(() => {});
    await vi.advanceTimersByTimeAsync(20_000);

    expect(marketCalls(exchange)).toHaveLength(0);
    const messages = vi.mocked(exchange.emitter.emit).mock.calls.map(([, message]) => String(message));
    expect(messages.filter((message) => /maker may still be open/.test(message))).toHaveLength(0);
    expect(messages.filter((message) => message.startsWith('Couldn’t confirm the final fills'))).toHaveLength(1);
  });

  it.each([true, false])('does not size from a status-only cancel (final history available: %s)', async (found) => {
    await twap.placeOrder(0.2);
    exchange.store.orders.push(venueOrder(OrderStatus.Open));
    vi.mocked(exchange.cancelOrders).mockImplementationOnce(async () => {
      exchange.store.orders.splice(0, 1, venueOrder(OrderStatus.Canceled));
    });
    if (found) {
      vi.mocked(exchange.findOrderByClientOrderId).mockResolvedValueOnce({
        found: true,
        order: venueOrder(OrderStatus.Canceled, 0.05),
      });
    }
    await vi.advanceTimersByTimeAsync(timeoutMs + 5_000);

    expect(exchange.cancelOrders).toHaveBeenCalledTimes(1);
    expect(marketCalls(exchange)).toMatchObject(found ? [{ amount: 0.15 }] : []);
    if (!found) {
      expect(exchange.emitter.emit).toHaveBeenCalledWith('error', expect.stringContaining('final fills'));
    }
  });

  it('uses the explicit zero-fill cancel of a late rowless placement exactly once', async () => {
    const placement = Promise.withResolvers<string[]>();
    vi.mocked(exchange.placeOrder).mockReset().mockReturnValueOnce(placement.promise).mockResolvedValue(['market']);
    vi.mocked(exchange.cancelOrders).mockImplementationOnce(async () => {
      exchange.store.orders.push(venueOrder(OrderStatus.Canceled, 0));
    });
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(timeoutMs);
    expect(marketCalls(exchange)).toHaveLength(0);
    expect(exchange.store.orders).toHaveLength(0);

    placement.resolve(['maker']);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(exchange.cancelOrders).toHaveBeenCalledTimes(1);
    expect(exchange.findOrderByClientOrderId).not.toHaveBeenCalled();
    expect(marketCalls(exchange)).toMatchObject([{ amount: 0.2 }]);
  });

  it('keeps the final slice stoppable while its timeout is settling', async () => {
    const placement = Promise.withResolvers<string[]>();
    vi.mocked(exchange.placeOrder).mockReset().mockReturnValueOnce(placement.promise).mockResolvedValue(['market']);
    vi.mocked(exchange.cancelOrders).mockImplementationOnce(async () => {
      exchange.store.orders.push(venueOrder(OrderStatus.Canceled, 0));
    });
    await twap.terminate();
    twap = new TwapInstance(
      exchange,
      makeWorker(),
      baseOptions({ size: 0.2, duration: 1, ordersCount: 1, timeoutPct: 10 }),
      vi.fn(),
    );
    twapManager.add(twap);
    await twap.start();
    await vi.advanceTimersByTimeAsync(6_000);
    expect(twapManager.getById(twap.id)).toBe(twap);
    expect(twap.state).toMatchObject({ status: TwapStatus.Running, ordersExecuted: 1 });
    await twap.terminate();
    expect(twap.state.status).toBe(TwapStatus.Completed);

    placement.resolve(['maker']);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(exchange.cancelOrders).toHaveBeenCalledTimes(1);
    expect(marketCalls(exchange)).toHaveLength(0);
    expect(twapManager.getById(twap.id)).toBeUndefined();
  });

  it.each(['before', 'after'] as const)('sends no remainder for a slice refused at the trading cap %s its deadline', async (when) => {
    const placement = Promise.withResolvers<string[]>();
    vi.mocked(exchange.placeOrder).mockReset().mockReturnValueOnce(placement.promise).mockResolvedValue(['market']);
    const refuse = () =>
      placement.reject(
        Object.assign(new Error('Phemex trading is busy'), {
          kind: 'rateLimited',
          outcome: 'notSent',
          causeCode: 'PHEMEX_TRADING_CAPACITY',
        }),
      );
    await twap.placeOrder(0.2);
    if (when === 'before') refuse();
    await vi.advanceTimersByTimeAsync(timeoutMs);
    if (when === 'after') refuse();
    await vi.advanceTimersByTimeAsync(5_000);
    expect(exchange.placeOrder).toHaveBeenCalledTimes(1);
    expect(marketCalls(exchange)).toHaveLength(0);
  });

  it('completes without a remainder when the last fills arrive with the repricing cancel', async () => {
    await twap.placeOrder(0.3);
    exchange.store.orders.push(venueOrder(OrderStatus.Open));
    vi.mocked(exchange.cancelOrders).mockImplementationOnce(async () => {
      exchange.store.orders.splice(0, 1, venueOrder(OrderStatus.Closed, 0.3));
    });
    await vi.advanceTimersByTimeAsync(1_000);
    const chaser = lastChaser()!;
    Object.assign(exchange.store.tickersBySymbol[market.symbol], { bid: 49996 });
    const update = vi.mocked(exchange.on).mock.calls.find(([event]) => event === 'update')?.[1] as (
      data: StoreData,
    ) => Promise<void>;
    await update(exchange.store as unknown as StoreData);
    expect(chaserOrderManagerInstance.instances).not.toContain(chaser);
    await vi.advanceTimersByTimeAsync(timeoutMs);
    expect(exchange.placeOrder).toHaveBeenCalledTimes(1);
    expect(exchange.emitter.emit).toHaveBeenCalledWith('chaser:complete', expect.objectContaining({ filled: 0.3 }));
  });

  it('honors fail market after ordinary post-only rejections', async () => {
    twap.options.timeoutAction = 'next';
    twap.options.failAction = 'market';
    vi.mocked(exchange.placeOrder)
      .mockReset()
      .mockImplementation(async ({ type }) => {
        if (type === OrderType.Market) return ['market'];
        throw Object.assign(new Error('post-only order would have taken liquidity'), { outcome: 'rejected' });
      });
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(timeoutMs);
    expect(exchange.cancelOrders).not.toHaveBeenCalled();
    expect(marketCalls(exchange)).toMatchObject([{ amount: 0.2 }]);
  });

  it('starts cancelling a known maker order before the CLI disposes the exchange', async () => {
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(0);
    chaserOrderManagerInstance.cleanupExchange(exchange);
    expect(exchange.cancelOrders).toHaveBeenCalledTimes(1);
    Object.assign(exchange, { isDisposed: true });
    await vi.advanceTimersByTimeAsync(timeoutMs);
    expect(marketCalls(exchange)).toHaveLength(0);
  });

  it('skips the remainder when a zero-fill cancel conflicts with an observed fill', async () => {
    vi.mocked(exchange.cancelOrders).mockImplementationOnce(async () => {
      exchange.store.orders.push({ ...venueOrder(OrderStatus.Canceled, 0), filled: 0.05 });
    });
    vi.mocked(exchange.findOrderByClientOrderId).mockResolvedValue({
      found: true,
      order: venueOrder(OrderStatus.Canceled, 0),
    });
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(timeoutMs + 5_000);
    expect(marketCalls(exchange)).toHaveLength(0);
    expect(exchange.emitter.emit).toHaveBeenCalledWith('error', expect.stringContaining('final fills'));
  });

  it('completes the TWAP once the final slice has settled its remainder', async () => {
    vi.mocked(exchange.placeOrder).mockReset().mockResolvedValueOnce(['maker']).mockResolvedValue(['market']);
    vi.mocked(exchange.cancelOrders).mockImplementationOnce(async () => {
      exchange.store.orders.push(venueOrder(OrderStatus.Canceled, 0.05));
    });
    await twap.terminate();
    twap = new TwapInstance(
      exchange,
      makeWorker(),
      baseOptions({ size: 0.2, duration: 1, ordersCount: 1, timeoutPct: 10 }),
      vi.fn(),
    );
    twapManager.add(twap);
    await twap.start();
    expect(twap.state.status).toBe(TwapStatus.Running);
    await twap.pause();
    expect(twap.state.status).toBe(TwapStatus.Running);
    await vi.advanceTimersByTimeAsync(10_000);
    expect(marketCalls(exchange)).toMatchObject([{ amount: 0.15 }]);
    expect(twap.state).toMatchObject({ status: TwapStatus.Completed, ordersExecuted: 1 });
    expect(twapManager.getById(twap.id)).toBeUndefined();
  });

  it('chases a size above the maximum whole and settles each split order by its own id', async () => {
    Object.assign(exchange.store, {
      marketsBySymbol: {
        [market.symbol]: { ...market, limits: { ...market.limits, amount: { min: 0.001, max: 0.1 } } },
      },
    });
    const leg = (id: string, status: OrderStatus, cumulative?: number) => ({
      ...venueOrder(status, cumulative),
      id,
      clientOrderId: `leg-${id}`,
      amount: 0.1,
    });
    vi.mocked(exchange.mintClientOrderId!).mockReturnValue(undefined);
    vi.mocked(exchange.placeOrder).mockReset().mockResolvedValueOnce(['a', 'b']).mockResolvedValue(['market']);
    vi.mocked(exchange.findOrderByClientOrderId).mockImplementation(async (_symbol, id) => ({
      found: true,
      order: leg(id.slice(4), OrderStatus.Canceled, id === 'leg-a' ? 0.03 : 0),
    }));
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(0);
    exchange.store.orders.push(leg('a', OrderStatus.Open), leg('b', OrderStatus.Open));
    await vi.advanceTimersByTimeAsync(timeoutMs + 5_000);

    expect(exchange.placeOrder).toHaveBeenNthCalledWith(1, expect.objectContaining({ amount: 0.2 }));
    expect(marketCalls(exchange)).toMatchObject([{ amount: 0.17 }]);
  });

  it('settles from a cancelled, unfilled row that only the lookup reports', async () => {
    vi.mocked(exchange.findOrderByClientOrderId).mockResolvedValue({
      found: false,
      definitive: false,
      ended: venueOrder(OrderStatus.Canceled, 0),
    });
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(timeoutMs + 5_000);
    expect(marketCalls(exchange)).toMatchObject([{ amount: 0.2 }]);
  });

  it('ignores an ended row that belongs to another order', async () => {
    vi.mocked(exchange.findOrderByClientOrderId).mockResolvedValue({
      found: false,
      definitive: false,
      ended: { ...venueOrder(OrderStatus.Canceled, 0), id: 'other' },
    });
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(timeoutMs + 5_000);
    expect(marketCalls(exchange)).toHaveLength(0);
  });

  it('says why a chase below the exchange minimum ends', async () => {
    await twap.placeOrder(0.0004);
    await vi.advanceTimersByTimeAsync(0);
    expect(exchange.placeOrder).not.toHaveBeenCalled();
    expect(exchange.emitter.emit).toHaveBeenCalledWith(
      'warning',
      expect.stringContaining('below the exchange’s minimum order size'),
    );
  });

  it.each([
    ['unknown', { outcome: 'unknown' }],
    ['capacity', { kind: 'rateLimited', outcome: 'notSent', causeCode: 'PHEMEX_TRADING_CAPACITY' }],
  ])('does not call an order open when it ended during a failed cancel (%s)', async (_name, failure) => {
    exchange.store.orders.push(venueOrder(OrderStatus.Open));
    vi.mocked(exchange.cancelOrders).mockImplementationOnce(async () => {
      exchange.store.orders.splice(0, 1, venueOrder(OrderStatus.Canceled, 0.05));
      throw Object.assign(new Error('cancel failed'), failure);
    });
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(timeoutMs + 5_000);
    const messages = vi.mocked(exchange.emitter.emit).mock.calls.map(([, message]) => String(message));
    expect(messages.filter((message) => /may still be open|final fills/.test(message))).toEqual([]);
    expect(marketCalls(exchange)).toMatchObject([{ amount: 0.15 }]);
  });
});
