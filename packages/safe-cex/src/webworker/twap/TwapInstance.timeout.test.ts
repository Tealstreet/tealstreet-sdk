import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import { TwapInstance } from './TwapInstance';
import { TwapOptions } from './TwapOptions';
import { OrderSide, OrderStatus, OrderType, Market } from '../../types';
import { Exchange } from '../../exchanges/base';
import { chaserOrderManagerInstance } from '../chaserOrder/ChaserOrderManager';
import type { ChaserOrderInstance } from '../chaserOrder/ChaserOrderInstance';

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
      observationIds: { orders: 0, positions: 0 },
      subscribeAccountObservations: vi.fn(() => vi.fn()),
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

  it('does not send a Phemex market remainder while the chase placement is pending', async () => {
    const exchange = makeExchange();
    Object.assign(exchange, { name: 'phemex' });
    const refusal = Object.assign(new Error('Phemex trading is busy'), {
      causeCode: 'PHEMEX_TRADING_CAPACITY', kind: 'rateLimited', outcome: 'notSent',
    });
    let rejectPlacement!: (error: Error) => void;
    vi.mocked(exchange.placeOrder).mockImplementationOnce(
      () => new Promise<string[]>((_, reject) => { rejectPlacement = reject; }),
    );
    const twap = new TwapInstance(exchange, makeWorker(), baseOptions({ timeoutPct: 50 }), vi.fn());
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(60_000);
    rejectPlacement(refusal);
    await vi.advanceTimersByTimeAsync(0);
    expect(exchange.placeOrder).toHaveBeenCalledTimes(1);
    expect(marketCalls(exchange)).toHaveLength(0);
    twap.terminate();
  });

  it.each(['refused', 'unconfirmed'])('skips the market remainder when a resting Phemex order’s cancel is %s', async (outcome) => {
    const exchange = makeExchange();
    Object.assign(exchange, { name: 'phemex' });
    vi.mocked(exchange.placeOrder).mockResolvedValueOnce(['resting']);
    exchange.store.orders.push({
      id: 'resting', symbol: 'BTCUSDT', status: OrderStatus.Open, filled: 0, amount: 0.2, price: 49995,
    } as never);
    if (outcome === 'refused') {
      vi.mocked(exchange.cancelOrders).mockRejectedValueOnce(Object.assign(new Error('Phemex trading is busy'), {
        causeCode: 'PHEMEX_TRADING_CAPACITY', kind: 'rateLimited', outcome: 'notSent',
      }));
    }
    const twap = new TwapInstance(exchange, makeWorker(), baseOptions({ timeoutPct: 50 }), vi.fn());
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(0);
    expect(lastChaser()?.currentOrderIds).toEqual(['resting']);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(exchange.cancelOrders).toHaveBeenCalledTimes(1);
    expect(marketCalls(exchange)).toHaveLength(0);
    await twap.terminate();
  });

  it.each([0.05, undefined])('requires cumulative fills after a status-only Phemex cancel (history fill %s)', async (cumulativeFilled) => {
    const exchange = makeExchange();
    const resting = {
      id: 'resting', clientOrderId: 'chase', symbol: 'BTCUSDT', status: OrderStatus.Open, filled: 0, amount: 0.2, price: 49995,
    };
    const cancel = vi.fn(async () => {
      exchange.store.orders[0] = { ...resting, status: OrderStatus.Canceled } as never;
      return [];
    });
    const findOrderByClientOrderId = vi.fn().mockResolvedValue({
      found: true,
      order: { ...resting, status: OrderStatus.Canceled, filled: cumulativeFilled ?? 0.03 },
      cumulativeFilled,
    });
    Object.assign(exchange, {
      name: 'phemex',
      cancelOrders: cancel,
      cancelOrdersWithFinalFills: cancel,
      findOrderByClientOrderId,
      mintClientOrderId: () => 'chase',
    });
    vi.mocked(exchange.placeOrder).mockResolvedValueOnce(['resting']);
    exchange.store.orders.push(resting as never);
    const twap = new TwapInstance(exchange, makeWorker(), baseOptions({ timeoutPct: 50 }), vi.fn());
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(0);
    expect(lastChaser()?.currentOrderIds).toEqual(['resting']);
    expect(cancel).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(cancel).toHaveBeenCalledTimes(1);
    const remainder = marketCalls(exchange);
    expect(remainder).toHaveLength(cumulativeFilled === undefined ? 0 : 1);
    if (cumulativeFilled !== undefined) expect(remainder[0].amount).toBeCloseTo(0.15);
    expect(findOrderByClientOrderId).toHaveBeenCalledWith('BTCUSDT', 'chase');
    await twap.terminate();
  });

  it('sends the full remainder after Phemex cancels a late placement with explicit zero fills and no store row', async () => {
    const exchange = makeExchange();
    const cancel = vi.fn().mockResolvedValue([{ id: 'late', filled: 0 }]);
    Object.assign(exchange, { name: 'phemex', cancelOrders: cancel, cancelOrdersWithFinalFills: cancel });
    const placement = Promise.withResolvers<string[]>();
    vi.mocked(exchange.placeOrder).mockReturnValueOnce(placement.promise);
    const twap = new TwapInstance(exchange, makeWorker(), baseOptions({ timeoutPct: 50 }), vi.fn());
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(marketCalls(exchange)).toHaveLength(0);
    placement.resolve(['late']);
    await vi.advanceTimersByTimeAsync(0);
    expect(cancel).toHaveBeenCalledExactlyOnceWith([{ id: 'late', symbol: 'BTCUSDT' }]);
    expect(exchange.store.orders).toHaveLength(0);
    expect(marketCalls(exchange)).toHaveLength(1);
    expect(marketCalls(exchange)[0].amount).toBeCloseTo(0.2);
    await twap.terminate();
  });

  it.each(['rejected', 'placed', 'terminated'] as const)('handles the market remainder after a late Phemex %s placement', async (outcome) => {
    const exchange = makeExchange();
    Object.assign(exchange, { name: 'phemex' });
    const placement = Promise.withResolvers<string[]>();
    vi.mocked(exchange.placeOrder).mockReturnValueOnce(placement.promise);
    const cancel = Promise.withResolvers<{ id: string; filled: number }[]>();
    const cancelOrdersWithFinalFills = vi.fn().mockReturnValueOnce(cancel.promise);
    Object.assign(exchange, { cancelOrdersWithFinalFills });
    const twap = new TwapInstance(exchange, makeWorker(), baseOptions({ timeoutPct: 50 }), vi.fn());
    await twap.placeOrder(0.2);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(marketCalls(exchange)).toHaveLength(0);
    if (outcome === 'rejected') {
      placement.reject(Object.assign(new Error('Post only rejected'), { outcome: 'rejected', causeCode: 'POST_ONLY_WOULD_TAKE' }));
    } else {
      placement.resolve(['late']);
      await vi.advanceTimersByTimeAsync(0);
      expect(cancelOrdersWithFinalFills).toHaveBeenCalledTimes(1);
      expect(marketCalls(exchange)).toHaveLength(0);
      if (outcome === 'terminated') await twap.terminate();
      cancel.resolve([{ id: 'late', filled: 0.05 }]);
    }
    await vi.advanceTimersByTimeAsync(0);
    expect(marketCalls(exchange)).toHaveLength(outcome === 'terminated' ? 0 : 1);
    if (outcome !== 'terminated') {
      expect(marketCalls(exchange)[0].amount).toBeCloseTo(outcome === 'placed' ? 0.15 : 0.2);
    }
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
