import { FrameStore } from '../../../safe-cex/src/store/frameStore';
import { nativeFixture } from '../../../safe-cex/src/__tests__/cutover/nativeFixture';
import type { Market, Order, Position } from '@tealstreet/safe-cex/src/types';
import type { CoreAdapter } from './AdapterContext';
import type { HostAccount, HostBindings, HostExchange, HostWriteEvent } from './HostBindings';

import { describe, expect, it, vi } from 'vitest';

import { OrderSide, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';

import { isErrorReported, markErrorReported } from '@tealstreet/safe-cex/src/commandOutcome';

import { ScriptBatchOrderError } from '../index';

import { CORE_WRITE_API_PATHS } from '../runtime/runtimeSurface';
import { createCoreAdapter } from './createCoreAdapter';

/**
 * The body is the thing three hosts used to write for themselves. These tests
 * are what stop it drifting back: they run it over a fake `HostBindings` and
 * assert the behaviours the old copies DISAGREED on — rounding, the reduce-only
 * fallback, the combined-balance default, and the write observer firing on a
 * failure as well as a success.
 */

const market = (over: Partial<Market> = {}): Market =>
  ({
    symbol: 'BTCUSDT',
    precision: { amount: 0.1, price: 0.5 },
    limits: { amount: { min: 0, max: 0 } },
    isSpot: false,
    ...over,
  }) as unknown as Market;

const order = (over: Partial<Order> = {}): Order =>
  ({
    id: 'o1',
    symbol: 'BTCUSDT',
    side: 'sell',
    type: OrderType.Limit,
    status: 'open',
    price: 60_000,
    amount: 1,
    remaining: 1,
    filled: 0,
    reduceOnly: false,
    ...over,
  }) as unknown as Order;

const position = (over: Partial<Position> = {}): Position => ({
  id: `${over.symbol ?? 'BTCUSDT'}-${over.side ?? PositionSide.Long}`,
  symbol: 'BTCUSDT',
  side: PositionSide.Long,
  contracts: 2,
  notional: 120_000,
  entryPrice: 60_000,
  leverage: 1,
  unrealizedPnl: 0,
  liquidationPrice: null,
  ...over,
});

const fixedExchange =
  (exchange: HostExchange): HostBindings['getExchange'] =>
  () =>
    exchange;

interface Fake {
  readonly host: HostBindings;
  readonly placeOrder: ReturnType<typeof vi.fn>;
  readonly cancelOrders: ReturnType<typeof vi.fn>;
  readonly writes: HostWriteEvent[];
}

const fakeHost = (over: Partial<HostBindings> & { exchangeName?: string } = {}): Fake => {
  const placeOrder = vi.fn(async () => ['order-1']);
  const cancelOrders = vi.fn(async () => undefined);
  const writes: HostWriteEvent[] = [];
  const store = {
    markets: [market()],
    tickers: [{ symbol: 'BTCUSDT', mark: 60_000, last: 60_000 }],
    positions: [position()],
    orders: [order()],
    balance: { total: 1000, free: 800, used: 200, upnl: 5 },
  };
  const exchange = { name: (over.exchangeName ?? 'binance') as never, store, placeOrder, cancelOrders };
  const host: HostBindings = {
    getExchange: () => exchange as never,
    getStore: () => store as never,
    readActiveAccount: () => 'main',
    readActiveSymbol: () => 'BTCUSDT',
    readStreamingAccounts: () => ['main'],
    readAllAccounts: () => [{ name: 'main', exchange: 'binance' as never }],
    readOrderbook: () => undefined,
    onWrite: (event) => writes.push(event),
    ...over,
  };
  return { host, placeOrder, cancelOrders, writes };
};

describe('createCoreAdapter', () => {
  it.each([null, NaN, Infinity, -Infinity])('refuses a combined exposure with unknown notional %s', (notional) => {
    const store = new FrameStore();
    const positions: Position[] = JSON.parse(
      JSON.stringify([position({ notional }), position({ side: PositionSide.Short, notional: 250 })]),
    );
    store.apply(
      nativeFixture(
        { positions },
        store.markets.map((row) => row.symbol),
      ),
    );
    const { host } = fakeHost({ getStore: () => store });
    expect(() => createCoreAdapter(host).getCombinedBalance({})).toThrow(/notional.*unknown/i);
  });

  it('keeps complete and empty combined exposures numeric', () => {
    const store = new FrameStore();
    const { host } = fakeHost({ getStore: () => store });
    expect(createCoreAdapter(host).getCombinedBalance({})).toMatchObject({ longExposure: 0, shortExposure: 0 });
    store.apply(
      nativeFixture(
        { positions: [position({ notional: 250 }), position({ notional: 0 })] },
        store.markets.map((row) => row.symbol),
      ),
    );
    expect(createCoreAdapter(host).getCombinedBalance({})).toMatchObject({ longExposure: 250, shortExposure: 0 });
  });
  it('rounds an order size — the thing the CLI never did', () => {
    const { host, placeOrder } = fakeHost();
    return createCoreAdapter(host)
      .placeOrder({ symbol: 'BTCUSDT', side: 'buy', type: OrderType.Market, amount: 1.24 } as never, 'main')
      .then(() => {
        expect(placeOrder).toHaveBeenCalledWith(expect.objectContaining({ amount: 1.2 }));
      });
  });

  it('keeps the raw size of a reduce-only market order that closes a whole leftover under one lot', async () => {
    const store = { markets: [market()], tickers: [], positions: [position({ contracts: 0.04 })], orders: [] };
    const { host, placeOrder } = fakeHost({ getStore: () => store as never });
    await createCoreAdapter(host).placeOrder(
      { symbol: 'BTCUSDT', side: 'sell', type: OrderType.Market, amount: 0.04, reduceOnly: true } as never,
      'main',
    );
    expect(placeOrder).toHaveBeenCalledWith(expect.objectContaining({ amount: 0.04 }));
  });

  it('refuses the same size when it is not reduce-only', async () => {
    const { host } = fakeHost();
    await expect(
      createCoreAdapter(host).placeOrder(
        { symbol: 'BTCUSDT', side: 'sell', type: OrderType.Market, amount: 0.04 } as never,
        'main',
      ),
    ).rejects.toThrow(/below the venue lot step/);
  });

  it('reports a failed write to the observer, not just a successful one', async () => {
    const { host, writes } = fakeHost();
    await expect(
      createCoreAdapter(host).placeOrder(
        { symbol: 'NOPE', side: 'buy', type: OrderType.Market, amount: 1 } as never,
        'main',
      ),
    ).rejects.toThrow(/unknown market/);
    expect(writes).toHaveLength(1);
    expect(writes[0]).toMatchObject({ method: 'placeOrder', ok: false });
    expect(writes[0].error).toMatch(/unknown market/);
  });

  it('says the markets have not loaded, not that the market is unknown, while the list is empty (TEAL-1250)', async () => {
    const { host, placeOrder } = fakeHost();
    const store = host.getStore('main');
    const loading = {
      ...host,
      findMarket: undefined,
      readMarkets: undefined,
      getStore: () => ({ ...store, markets: [] }),
    };
    await expect(
      createCoreAdapter(loading as never).placeOrder(
        { symbol: 'BTCUSDT', side: 'buy', type: OrderType.Market, amount: 1 } as never,
        'main',
      ),
    ).rejects.toThrow('Markets have not loaded yet, so an order on BTCUSDT cannot be checked; try again in a moment');
    expect(placeOrder).not.toHaveBeenCalled();
  });

  describe('partial batch failures', () => {
    const batch = [
      { symbol: 'BTCUSDT', side: OrderSide.Buy, type: OrderType.Market, amount: 1 },
      { symbol: 'BTCUSDT', side: OrderSide.Buy, type: OrderType.Market, amount: 2 },
    ];

    it('retains accepted IDs and the exact outcome in the failed write event', async () => {
      const failure = Object.assign(new Error('second leg response lost'), {
        partialOrderIds: ['accepted-1'],
        outcome: 'unknown',
      });
      const placeOrders = vi.fn().mockRejectedValue(failure);
      const { host, writes } = fakeHost({ getExchange: fixedExchange({ placeOrders }) } as never);
      const success = vi.fn();
      await createCoreAdapter(host)
        .placeOrders(batch, 'main')
        .then(success, () => undefined);

      expect(success).not.toHaveBeenCalled();
      expect(placeOrders).toHaveBeenCalledTimes(1);
      expect(writes).toEqual([
        {
          method: 'placeOrders',
          account: 'main',
          summary: 'placeOrders 2x BTCUSDT',
          ok: false,
          error: 'second leg response lost',
          failure,
          partialOrderIds: ['accepted-1'],
          outcome: 'unknown',
        },
      ]);
      expect(writes[0]).not.toHaveProperty('orderIds');
    });

    it('rejects with a typed partial failure without changing the SDK message', async () => {
      const failure = Object.assign(new Error('second leg rejected'), {
        partialOrderIds: ['accepted-1'],
        outcome: 'rejected',
      });
      const { host } = fakeHost({
        getExchange: fixedExchange({ placeOrders: vi.fn().mockRejectedValue(failure) }),
      } as never);
      const success = vi.fn();
      const caught = await createCoreAdapter(host)
        .placeOrders(batch, 'main')
        .then(success, (error: unknown) => error);

      expect(success).not.toHaveBeenCalled();
      expect(caught).toMatchObject({
        name: 'ScriptBatchOrderError',
        message: 'second leg rejected',
        partialOrderIds: ['accepted-1'],
        outcome: 'rejected',
        cause: failure,
      });
    });

    it('keeps ordinary failures unchanged and never reports them as success', async () => {
      const failure = new Error('batch refused before sending');
      const { host, writes } = fakeHost({
        getExchange: fixedExchange({ placeOrders: vi.fn().mockRejectedValue(failure) } as never),
      });
      await expect(createCoreAdapter(host).placeOrders(batch, 'main')).rejects.toBe(failure);
      expect(writes).toEqual([
        {
          method: 'placeOrders',
          account: 'main',
          summary: 'placeOrders 2x BTCUSDT',
          ok: false,
          error: failure.message,
          failure,
        },
      ]);
    });

    it('retains canonical SDK facts and reporting state without copying arbitrary fields', async () => {
      const fields = {
        partialOrderIds: ['accepted-1'],
        outcome: 'unknown',
        kind: 'network',
        code: 'native-code',
        retryAfterMs: 250,
        command: 'placeOrders',
        commandId: 17,
        receiptKey: 'receipt-17',
        clientOrderIds: ['requested-1'],
        actualClientOrderIds: ['wire-1'],
        failedOrderIndex: 1,
        orderIdentities: [{ symbol: 'BTCUSDT', kind: 'clientOrderId', identity: 'wire-1' }],
        sentSizes: [{ index: 0, symbol: 'BTCUSDT', unit: 'base', entered: 1.24, sent: 1.2 }],
      };
      const failure = Object.freeze(
        Object.assign(new Error('native message'), fields, { privateContext: 'not public' }),
      );
      markErrorReported(failure);
      expect(Object.hasOwn(failure, 'errorReported')).toBe(false);
      const { host } = fakeHost({
        getExchange: fixedExchange({ placeOrders: vi.fn().mockRejectedValue(failure) }),
      } as never);
      const caught = await createCoreAdapter(host)
        .placeOrders(batch, 'main')
        .catch((error: unknown) => error);
      expect(caught).toBeInstanceOf(ScriptBatchOrderError);
      expect(caught).toMatchObject({
        ...fields,
        message: 'native message',
        name: 'ScriptBatchOrderError',
        cause: failure,
      });
      expect(isErrorReported(caught)).toBe(true);
      for (const key of Object.keys(fields)) expect(Object.hasOwn(caught as object, key)).toBe(true);
      expect(caught).not.toHaveProperty('privateContext');
    });

    it.each([undefined, 'notSent', 'rejected', 'unknown'] as const)(
      'copies immutable IDs and preserves the exact optional outcome %s',
      async (outcome) => {
        const ids = ['accepted-1', 'accepted-2'];
        const failure = Object.freeze(
          Object.assign(new Error('native message'), {
            partialOrderIds: ids,
            ...(outcome !== undefined && { outcome }),
            partialOrderCount: 2,
            totalOrderCount: 3,
          }),
        );
        const { host, writes } = fakeHost({
          getExchange: fixedExchange({ placeOrders: vi.fn().mockRejectedValue(failure) }),
        } as never);
        const caught = await createCoreAdapter(host)
          .placeOrders(batch, 'main')
          .catch((error: unknown) => error);
        expect(caught).toBeInstanceOf(ScriptBatchOrderError);
        const partial = caught as ScriptBatchOrderError;
        expect(partial.message).toBe('native message');
        expect(partial.cause).toBe(failure);
        expect(Object.hasOwn(partial, 'partialOrderIds')).toBe(true);
        expect(Object.hasOwn(partial, 'outcome')).toBe(outcome !== undefined);
        expect(Object.hasOwn(writes[0], 'outcome')).toBe(outcome !== undefined);
        expect(partial.outcome).toBe(outcome);
        expect(partial.partialOrderCount).toBe(2);
        expect(partial.totalOrderCount).toBe(3);
        expect(writes[0]).toMatchObject({ ok: false, partialOrderCount: 2, totalOrderCount: 3 });
        expect(writes[0].failure).toBe(failure);
        expect(Object.isFrozen(partial.partialOrderIds)).toBe(true);
        ids.push('not-part-of-this-failure');
        expect(partial.partialOrderIds).toEqual(['accepted-1', 'accepted-2']);
        expect(writes[0].partialOrderIds).toEqual(['accepted-1', 'accepted-2']);
        expect(writes[0]).not.toHaveProperty('orderIds');
        expect(ScriptBatchOrderError.from(partial)).toBe(partial);
      },
    );

    it.each([[], ['accepted-1', 3], Array(1), 'accepted-1'].map((ids) => ({ ids })))(
      'leaves malformed/empty IDs unchanged (%j)',
      async ({ ids }) => {
        const failure = Object.assign(new Error('ordinary failure'), { partialOrderIds: ids, outcome: 'unknown' });
        const { host, writes } = fakeHost({
          getExchange: fixedExchange({ placeOrders: vi.fn().mockRejectedValue(failure) }),
        } as never);
        await expect(createCoreAdapter(host).placeOrders(batch, 'main')).rejects.toBe(failure);
        expect(writes[0]).toMatchObject({ ok: false, error: failure.message });
        expect(writes[0]).not.toHaveProperty('partialOrderIds');
        expect(writes[0]).not.toHaveProperty('orderIds');
      },
    );

    it('preserves a failure whose partial metadata cannot be read', async () => {
      const failure = Object.defineProperty(new Error('native message'), 'partialOrderIds', {
        get() {
          throw new Error('unreadable metadata');
        },
      });
      const { host, writes } = fakeHost({
        getExchange: fixedExchange({ placeOrders: vi.fn().mockRejectedValue(failure) }),
      } as never);
      await expect(createCoreAdapter(host).placeOrders(batch, 'main')).rejects.toBe(failure);
      expect(writes[0]).toMatchObject({ ok: false, error: 'native message' });
    });

    it('omits invalid outcomes and counts instead of inventing facts', async () => {
      const failure = Object.assign(new Error('native message'), {
        partialOrderIds: ['accepted-1'],
        outcome: 'knownPartial',
        partialOrderCount: -1,
        totalOrderCount: 1.5,
      });
      const { host, writes } = fakeHost({
        getExchange: fixedExchange({ placeOrders: vi.fn().mockRejectedValue(failure) }),
      } as never);
      const caught = await createCoreAdapter(host)
        .placeOrders(batch, 'main')
        .catch((error: unknown) => error);
      expect(caught).toBeInstanceOf(ScriptBatchOrderError);
      for (const key of ['outcome', 'partialOrderCount', 'totalOrderCount']) {
        expect(caught).not.toHaveProperty(key);
        expect(writes[0]).not.toHaveProperty(key);
      }
    });

    it('keeps successful batch IDs on the success path only', async () => {
      const { host, writes } = fakeHost({
        getExchange: fixedExchange({ placeOrders: vi.fn().mockResolvedValue(['id-1', 'id-2']) } as never),
      });
      await expect(createCoreAdapter(host).placeOrders(batch, 'main')).resolves.toEqual({ orderIds: ['id-1', 'id-2'] });
      expect(writes[0]).toMatchObject({ ok: true, orderIds: ['id-1', 'id-2'] });
      expect(writes[0]).not.toHaveProperty('partialOrderIds');
      expect(writes[0]).not.toHaveProperty('outcome');
    });

    it('keeps the observer text for a plain failure record while preserving its SDK message on the wrapper', async () => {
      const failure = { message: 'serialized native message', partialOrderIds: ['accepted-1'], outcome: 'rejected' };
      const { host, writes } = fakeHost({
        getExchange: fixedExchange({ placeOrders: vi.fn().mockRejectedValue(failure) }),
      } as never);
      const caught = await createCoreAdapter(host)
        .placeOrders(batch, 'main')
        .catch((error: unknown) => error);
      expect(caught).toMatchObject({ name: 'ScriptBatchOrderError', message: failure.message, cause: failure });
      expect(writes[0]).toMatchObject({ ok: false, error: 'Unknown error', partialOrderIds: ['accepted-1'] });
    });

    it('keeps validation failures local and unwrapped', async () => {
      const placeOrders = vi.fn();
      const { host } = fakeHost({ getExchange: fixedExchange({ placeOrders }) } as never);
      await expect(createCoreAdapter(host).placeOrders([{ ...batch[0], amount: 0.04 }], 'main')).rejects.toMatchObject({
        name: 'ScriptValidationError',
      });
      expect(placeOrders).not.toHaveBeenCalled();
    });
  });

  it('never shows a script a terminal row as resting, nor sends it to cancel', async () => {
    const orders = [
      order({ id: 'gone', status: 'canceled' as never }),
      order({ id: 'done', status: 'closed' as never }),
      order({ id: 'live' }),
    ];
    const { host, cancelOrders } = fakeHost({ getStore: () => ({ orders }) as never });
    const adapter = createCoreAdapter(host);
    expect(adapter.getOrders({ account: 'main' } as never).map((row) => row.id)).toEqual(['live']);
    await adapter.cancelOrders({ ids: ['gone', 'live'] } as never, 'main');
    expect(cancelOrders).toHaveBeenCalledWith([orders[2]]);
  });

  it('cancels exactly the ids named, ignoring the other filter fields', async () => {
    const orders = [order({ id: 'a' }), order({ id: 'b', side: 'buy' }), order({ id: 'c' })];
    const { host, cancelOrders } = fakeHost({
      getStore: () => ({ orders }) as never,
    });
    const result = await createCoreAdapter(host).cancelOrders({ ids: ['a', 'c'], side: 'buy' } as never, 'main');
    expect(result).toEqual({ canceled: 2 });
    expect(cancelOrders).toHaveBeenCalledWith([orders[0], orders[2]]);
  });

  describe.each([
    { side: 'sell', legSide: 'buy' },
    { side: 'buy', legSide: 'sell' },
  ] as const)('a cancel by side beside a waiting $side with a stop and take profit (TEAL-1576)', ({ side, legSide }) => {
    const leg = { side: legSide as never, parentId: 'entry' };
    const entry = order({ id: 'entry', side: side as never });
    const stop = order({ ...leg, id: 'entry__stop_loss', type: OrderType.StopLoss });
    const target = order({ ...leg, id: 'entry__take_profit', type: OrderType.TakeProfit });
    const plain = order({ id: 'plain', side: legSide as never });
    const cancel = async (orders: Order[], filter: object) => {
      const { host, cancelOrders } = fakeHost({ getStore: () => ({ orders }) as never });
      const result = await createCoreAdapter(host).cancelOrders(filter as never, 'main');
      return { result, sent: cancelOrders.mock.calls.flatMap(([rows]: [Order[]]) => rows.map(({ id }) => id)) };
    };

    it('takes the plain order and leaves both, and says how many stayed', async () => {
      const all = [entry, stop, target, plain];
      expect(await cancel(all, { side: legSide })).toEqual({
        result: { canceled: 1, keptAttached: 2 },
        sent: ['plain'],
      });
    });

    it('sends nothing and says so when only they match', async () => {
      expect(await cancel([entry, stop, target], { symbol: 'BTCUSDT', side: legSide })).toEqual({
        result: { canceled: 0, keptAttached: 2 },
        sent: [],
      });
    });

    it('leaves reduce-only ones from a cancel of every reduce-only order', async () => {
      const legs = [stop, target].map((row) => ({ ...row, reduceOnly: true }));
      const close = order({ id: 'close', reduceOnly: true });
      const { result, sent } = await cancel([entry, ...legs, close], { reduceOnly: true });
      expect(result).toEqual({ canceled: 1, keptAttached: 2 });
      expect(sent).toEqual(['close']);
    });

    it('takes them with their entry, by id, and when everything goes', async () => {
      const all = [entry, stop, target, plain];
      const everyId = all.map(({ id }) => id);
      expect((await cancel(all, { reduceOnly: false })).sent).toEqual(everyId);
      expect((await cancel(all, {})).sent).toEqual(everyId);
      expect((await cancel(all, { symbol: 'BTCUSDT' })).sent).toEqual(everyId);
      const named = await cancel(all, { ids: ['entry__stop_loss'], side: legSide });
      expect(named).toEqual({ result: { canceled: 1 }, sent: ['entry__stop_loss'] });
    });
  });

  it('treats an EMPTY account list as no accounts, not as all of them', () => {
    // The three hand-rolled copies disagreed here: mobile read `accounts?.length`
    // and summed every streaming account for `[]`, web and CLI read `accounts ??`
    // and summed none.
    const { host } = fakeHost();
    const adapter = createCoreAdapter(host);
    expect(adapter.getCombinedBalance({ accounts: [] })).toMatchObject({ totalEquity: 0 });
    expect(adapter.getCombinedBalance({}).totalEquity).toBe(1000);
  });

  describe('the demo account beside a real one', () => {
    const REAL = { name: 'main', exchange: 'bybit' as never };
    const DEMO = { name: 'Practice', exchange: 'paper' as never };
    const balances: Record<string, number> = { main: 5_000, Practice: 10_000 };
    const withAccounts = (saved: readonly HostAccount[], streaming = saved.map(({ name }) => name)) =>
      fakeHost({
        readAllAccounts: () => saved,
        readStreamingAccounts: () => streaming,
        getStore: (name) =>
          ({
            markets: [market()],
            tickers: [{ symbol: 'BTCUSDT', mark: 60_000, last: 60_000 }],
            positions: [position({ notional: balances[name] })],
            orders: [],
            balance: { total: balances[name], free: balances[name], used: 0, upnl: balances[name] / 100 },
          }) as never,
      });

    it('sends the same percentage-sized order with the demo on as with it off', async () => {
      const send = async (saved: readonly HostAccount[]) => {
        const { host, placeOrder } = withAccounts(saved);
        const adapter = createCoreAdapter(host);
        const { totalEquity } = await adapter.getCombinedBalance({});
        const amount = (totalEquity * 0.24) / 100;
        await adapter.placeOrder({ symbol: 'BTCUSDT', side: 'buy', type: OrderType.Market, amount } as never, 'main');
        return placeOrder.mock.calls;
      };
      const off = await send([REAL]);
      expect(off).toEqual([[expect.objectContaining({ amount: 12 })]]);
      expect(await send([REAL, DEMO])).toEqual(off);
    });

    it.each([undefined, ['main', 'Practice']])('keeps every demo figure out of the sum of %s', (accounts) => {
      expect(createCoreAdapter(withAccounts([REAL, DEMO]).host).getCombinedBalance({ accounts })).toEqual(
        createCoreAdapter(withAccounts([REAL]).host).getCombinedBalance({}),
      );
    });

    it('does not stand in for a real account that is reconnecting', () => {
      const { host } = withAccounts([REAL, DEMO], ['Practice']);
      expect(createCoreAdapter(host).getCombinedBalance({})).toMatchObject({ totalEquity: 0, longExposure: 0 });
    });

    it('still sums to itself when named, or when it is the only account on', () => {
      expect(
        createCoreAdapter(withAccounts([REAL, DEMO]).host).getCombinedBalance({ accounts: ['Practice'] }),
      ).toMatchObject({ totalEquity: 10_000 });
      const { host } = withAccounts([{ ...REAL, active: false }, DEMO], ['Practice']);
      expect(createCoreAdapter(host).getCombinedBalance({})).toMatchObject({ totalEquity: 10_000 });
    });
  });

  it('throws rather than reporting an empty candle list when the venue has none', async () => {
    const { host } = fakeHost();
    await expect(createCoreAdapter(host).getCandles('BTCUSDT', '1m' as never, { account: 'main' })).rejects.toThrow(
      /does not support OHLCV candles/,
    );
  });

  it('re-resolves an order id against the host store before cancelling', async () => {
    const { host } = fakeHost();
    await expect(createCoreAdapter(host).cancelOrder('missing', { account: 'main' })).rejects.toThrow(
      /no order with id 'missing'/,
    );
  });

  it('edits and cancels the stop of a pair by the id it had before its take profit went', async () => {
    const stop = { ...order(), id: '7', type: OrderType.StopLoss } as never;
    const updateOrder = vi.fn(async () => undefined);
    const cancelOrders = vi.fn(async () => undefined);
    const { host } = fakeHost({
      getExchange: fixedExchange({ name: 'bitget', updateOrder, cancelOrders, store: { orders: [stop] } } as never),
      getStore: () => ({ orders: [stop], markets: [market()] }) as never,
    });
    const adapter = createCoreAdapter(host);
    await adapter.updateOrder('7__stop_loss', { update: { price: 58_000 } } as never, 'main');
    expect(updateOrder.mock.calls[0]).toMatchObject([{ order: { id: '7' }, update: { price: 58_000 } }]);
    await adapter.cancelOrder('7__stop_loss', { account: 'main' });
    expect(cancelOrders).toHaveBeenCalledWith([stop]);
    await expect(adapter.cancelOrder('7__take_profit', { account: 'main' })).rejects.toThrow(/no order with id/);
    expect(await adapter.cancelOrders({ ids: ['7__stop_loss'] } as never, 'main')).toMatchObject({ canceled: 1 });
    expect(await adapter.cancelOrders({ ids: ['7__take_profit'] } as never, 'main')).toEqual({ canceled: 0 });
  });

  it('lets a zero-size stop through as a Full (infinity) TP/SL where supported', async () => {
    const { host, placeOrder } = fakeHost({ exchangeName: 'bybit' });
    await createCoreAdapter(host).placeOrder(
      { symbol: 'BTCUSDT', side: 'sell', type: OrderType.StopLoss, amount: 0, price: 58_000 } as never,
      'main',
    );
    expect(placeOrder.mock.calls[0][0].amount).toBe(0);
  });

  it('refuses a zero-size stop on a venue without infinity stops', async () => {
    // weex reports `supportsInfinityStops: false`; bybit reports true, which is
    // why the venue is named rather than assumed.
    const { host } = fakeHost({ exchangeName: 'weex' });
    await expect(
      createCoreAdapter(host).placeOrder(
        { symbol: 'BTCUSDT', side: 'sell', type: OrderType.StopLoss, amount: 0, price: 58_000 } as never,
        'main',
      ),
    ).rejects.toThrow(/Full \(Infinity\) TP\/SL/);
  });

  it('refuses a zero-size order that is not stop-like, on any venue', async () => {
    const { host } = fakeHost({ exchangeName: 'bybit' });
    await expect(
      createCoreAdapter(host).placeOrder(
        { symbol: 'BTCUSDT', side: 'sell', type: OrderType.Market, amount: 0 } as never,
        'main',
      ),
    ).rejects.toThrow(/below the venue lot step/);
  });

  it('does NOT extend the reduce-only fallback to a reduce-only LIMIT order', async () => {
    // The fallback belongs to closes. A limit order that rounds away is a
    // mistake worth refusing.
    const { host } = fakeHost();
    await expect(
      createCoreAdapter(host).placeOrder(
        {
          symbol: 'BTCUSDT',
          side: 'sell',
          type: OrderType.Limit,
          amount: 0.04,
          price: 60_000,
          reduceOnly: true,
        } as never,
        'main',
      ),
    ).rejects.toThrow(/below the venue lot step/);
  });

  it('rounds an opening size DOWN on hyperliquid spot and perps alike', async () => {
    // TEAL-1400: no opening order goes out larger than entered.
    const spot = fakeHost({ exchangeName: 'hyperliquid', findMarket: () => market({ isSpot: true }) });
    await createCoreAdapter(spot.host).placeOrder(
      { symbol: 'BTCUSDT', side: 'buy', type: OrderType.Limit, amount: 1.29, price: 60_000 } as never,
      'main',
    );
    expect(spot.placeOrder.mock.calls[0][0].amount).toBe(1.2);

    const perp = fakeHost({ exchangeName: 'hyperliquid', findMarket: () => market({ isSpot: false }) });
    await createCoreAdapter(perp.host).placeOrder(
      { symbol: 'BTCUSDT', side: 'buy', type: OrderType.Limit, amount: 1.29, price: 60_000 } as never,
      'main',
    );
    expect(perp.placeOrder.mock.calls[0][0].amount).toBe(1.2);
  });

  it('rounds every price field, not only the order price', async () => {
    const { host, placeOrder } = fakeHost();
    await createCoreAdapter(host).placeOrder(
      {
        symbol: 'BTCUSDT',
        side: 'buy',
        type: OrderType.Limit,
        amount: 1,
        price: 60_000.27,
        stopLoss: 58_000.31,
        takeProfit: 62_000.44,
      } as never,
      'main',
    );
    const sent = placeOrder.mock.calls[0][0];
    expect([sent.price, sent.stopLoss, sent.takeProfit]).toEqual([60_000.5, 58_000.5, 62_000.5]);
  });

  it('rounds a standalone stop trigger, and carries the trigger type through', async () => {
    // `triggerPrice` was absent from PlaceOrderOptions until 1.3.0, so a
    // caller placing a bare stop went around this surface — which is how the
    // CLI's `stop` command sent an unrounded trigger to the venue.
    const { host, placeOrder } = fakeHost();
    await createCoreAdapter(host).placeOrder(
      {
        symbol: 'BTCUSDT',
        side: 'sell',
        type: OrderType.StopLoss,
        amount: 1,
        triggerPrice: 58_000.31,
        triggerType: 'mark_price',
        reduceOnly: true,
      } as never,
      'main',
    );
    const sent = placeOrder.mock.calls[0][0];
    expect(sent.triggerPrice).toBe(58_000.5);
    expect(sent.triggerType).toBe('mark_price');
  });

  describe('a host that declines writes declines ALL of them', () => {
    // Mobile refuses writes as defence-in-depth behind its script bridge. As a
    // declared property rather than hand-written throws, a write method added
    // later cannot silently escape the refusal.
    //
    // The call list is DERIVED from `CORE_WRITE_API_PATHS`, not typed out. The
    // hand-written version enumerated nine methods and missed the tenth —
    // `runCommand`, which is in that list and is the REPL escape hatch, so it
    // executed on a host that had declared itself read-only. A by-hand list
    // reproduces exactly the failure the declared property exists to prevent.
    const invoke: Record<string, (adapter: CoreAdapter) => unknown> = {
      placeOrder: (a) =>
        a.placeOrder({ symbol: 'BTCUSDT', side: 'buy', type: OrderType.Market, amount: 1 } as never, 'main'),
      placeOrders: (a) => a.placeOrders([] as never, 'main'),
      cancelOrder: (a) => a.cancelOrder('o1', { account: 'main' }),
      cancelOrders: (a) => a.cancelOrders({} as never, 'main'),
      updateOrder: (a) => a.updateOrder('o1', { update: { price: 1 } } as never, 'main'),
      amendEntryStop: (a) => a.amendEntryStop('o1', 1, 'main'),
      closePosition: (a) => a.closePosition({ symbol: 'BTCUSDT' } as never, 'main'),
      setLeverage: (a) => a.setLeverage('BTCUSDT', 5, 'main'),
      setPositionMode: (a) => a.setPositionMode('hedged' as never, 'main'),
      setMarginType: (a) => a.setMarginType('BTCUSDT', 'cross' as never, 'main'),
      runCommand: (a) => a.runCommand('buy $1000', { account: 'main', depth: 1 }),
    };

    const writeMethods = CORE_WRITE_API_PATHS.map((path) => path.slice(path.lastIndexOf('.') + 1));

    it('has a case for every write the SDK declares', () => {
      // If this fails, a write path was added and the refusal below never
      // exercised it — add it to `invoke` rather than deleting this.
      expect(Object.keys(invoke).sort()).toEqual([...writeMethods].sort());
    });

    it.each(writeMethods)('refuses %s', async (method) => {
      const { host, placeOrder } = fakeHost({ writesRefusedReason: 'Mobile script runtime is read-only' });
      await expect(Promise.resolve(invoke[method](createCoreAdapter(host)))).rejects.toThrow(/read-only/);
      expect(placeOrder).not.toHaveBeenCalled();
    });
  });

  it('still serves READS when writes are declined', () => {
    const { host } = fakeHost({ writesRefusedReason: 'Mobile script runtime is read-only' });
    const adapter = createCoreAdapter(host);
    expect(adapter.getPositions({ account: 'main' })).toHaveLength(1);
    expect(adapter.getCombinedBalance({}).totalEquity).toBe(1000);
  });

  it('sets margin type with (isolated, symbol) — not the symbol as the boolean', async () => {
    // safe-cex is `changeMarginType(isolated, symbol?)`. Passing `(symbol,
    // marginType)` coerces the symbol truthy and sets isolated on EVERY call,
    // which is what this did while the seam typed the argument as `unknown`.
    const changeMarginType = vi.fn(async () => undefined);
    const { host } = fakeHost({ getExchange: fixedExchange({ name: 'binance', changeMarginType }) as never } as never);

    await createCoreAdapter(host).setMarginType('BTCUSDT', 'cross' as never, 'main');
    expect(changeMarginType).toHaveBeenCalledWith(false, 'BTCUSDT');

    await createCoreAdapter(host).setMarginType('BTCUSDT', 'isolated' as never, 'main');
    expect(changeMarginType).toHaveBeenLastCalledWith(true, 'BTCUSDT');
  });

  it('amends with the field the caller named, and drops an explicit undefined', async () => {
    const updateOrder = vi.fn(async () => undefined);
    const { host } = fakeHost({
      getExchange: fixedExchange({ name: 'binance', updateOrder, store: { orders: [order()] } } as never),
      getStore: () => ({ orders: [order()], markets: [market()] }) as never,
    });

    const result = await createCoreAdapter(host).updateOrder('o1', { update: { price: 60_000.27 } } as never, 'main');

    expect(result).toEqual({});
    const sent = updateOrder.mock.calls[0][0] as { update: Record<string, unknown> };
    expect(sent.update).toEqual({ price: 60_000.5 });
    expect('amount' in sent.update).toBe(false);
  });

  // TEAL-1400: an edit may not make an opening order larger than entered; a close or a stop keeps the nearest step.
  it.each([
    ['opening limit', {}, 1.2],
    ['reduce-only limit', { reduceOnly: true }, 1.3],
    ['stop-loss', { type: OrderType.StopLoss }, 1.3],
  ])('rounds the new size of an amended %s', async (_, over, sent) => {
    const updateOrder = vi.fn(async () => undefined);
    const { host } = fakeHost({
      getExchange: fixedExchange({ name: 'binance', updateOrder } as never),
      getStore: () => ({ orders: [order({ reduceOnly: false, ...over })], markets: [market()] }) as never,
    });
    const result = await createCoreAdapter(host).updateOrder('o1', { update: { amount: 1.29 } } as never, 'main');
    expect(updateOrder.mock.calls[0]).toMatchObject([{ update: { amount: sent } }]);
    expect(result).toEqual({ sentSize: sent });
  });

  it('hands a rounded amend to the host lifetime boundary without a raw write', async () => {
    const raw = vi.fn(async () => undefined);
    const submitOrderAmend = vi.fn(async () => undefined);
    const { host } = fakeHost({
      getExchange: fixedExchange({ name: 'binance', updateOrder: raw } as never),
      getStore: () => ({ orders: [order()], markets: [market()] }) as never,
      submitOrderAmend,
    });
    await createCoreAdapter(host).updateOrder('o1', { update: { price: 60_000.27 } } as never, 'main');
    expect(submitOrderAmend).toHaveBeenCalledExactlyOnceWith(
      'main',
      expect.objectContaining({
        order: expect.objectContaining({ id: 'o1' }),
        update: { price: 60_000.5 },
      }),
    );
    expect(raw).not.toHaveBeenCalled();
  });

  describe('a resized stop never becomes the whole position (TEAL-1165)', () => {
    const resize = async (type: OrderType, amount: number, hosted: boolean) => {
      const updateOrder = vi.fn(async () => undefined);
      const submitOrderAmend = vi.fn(async () => undefined);
      const { host } = fakeHost({
        getExchange: fixedExchange({ name: 'bitget', updateOrder } as never),
        getStore: () => ({ orders: [order({ type, reduceOnly: true })], markets: [market()] }) as never,
        ...(hosted ? { submitOrderAmend } : {}),
      });
      const done = createCoreAdapter(host).updateOrder('o1', { update: { amount } } as never, 'main');
      return { done, sent: hosted ? submitOrderAmend : updateOrder };
    };
    const stops = [OrderType.StopLoss, OrderType.TakeProfit, OrderType.TrailingStopLoss];

    it.each(stops.flatMap((type) => [0.04, 1e-9, -0.04, -1, NaN, Infinity].map((amount) => [type, amount] as const)))(
      'refuses a %s resized to %s and sends nothing',
      async (type, amount) => {
        for (const hosted of [false, true]) {
          const { done, sent } = await resize(type, amount, hosted);
          const why = Number.isFinite(amount) && amount > 0 ? 'below the venue lot step' : 'is not a valid size';
          await expect(done).rejects.toThrow(why);
          expect(sent).not.toHaveBeenCalled();
        }
      },
    );

    it.each(stops)('still sends an explicit 0 on a %s, and a size that rounds up to one lot', async (type) => {
      for (const [asked, amount] of [
        [0, 0],
        [0.06, 0.1],
      ]) {
        const { done, sent } = await resize(type, asked, false);
        await done;
        expect(sent).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ update: { amount } }));
      }
    });

    it('refuses 0 on an order that has no whole-position meaning', async () => {
      const { done, sent } = await resize(OrderType.Limit, 0, false);
      await expect(done).rejects.toThrow('below the venue lot step');
      expect(sent).not.toHaveBeenCalled();
    });
  });

  describe('amendEntryStop (TEAL-541)', () => {
    const entry = () => order({ id: 'entry', type: OrderType.Limit, side: 'buy' as never, amount: 1 });
    const leg = () =>
      order({
        id: 'entry__stop_loss',
        parentId: 'entry',
        type: OrderType.StopLoss,
        side: 'sell',
        amount: 1,
        reduceOnly: false,
      } as never);

    it('amends the entry attached stop row through the host amend boundary', async () => {
      const submitOrderAmend = vi.fn(async () => undefined);
      const { host } = fakeHost({
        getExchange: fixedExchange({ name: 'bybit', updateOrder: vi.fn() } as never),
        getStore: () => ({ orders: [entry(), leg()], markets: [market()] }) as never,
        submitOrderAmend,
      });
      await createCoreAdapter(host).amendEntryStop('entry', 58_000.27, 'main');
      expect(submitOrderAmend).toHaveBeenCalledExactlyOnceWith(
        'main',
        expect.objectContaining({
          order: expect.objectContaining({ id: 'entry__stop_loss' }),
          update: { price: 58_000.5 },
        }),
      );
    });

    it('refuses an entry with no attached stop, or no such entry, and sends nothing', async () => {
      const submitOrderAmend = vi.fn(async () => undefined);
      const { host, writes } = fakeHost({
        getExchange: fixedExchange({ name: 'bybit', updateOrder: vi.fn() } as never),
        getStore: () => ({ orders: [entry()], markets: [market()] }) as never,
        submitOrderAmend,
      });
      const adapter = createCoreAdapter(host);
      await expect(adapter.amendEntryStop('entry', 58_000, 'main')).rejects.toThrow(/no attached stop loss/);
      await expect(adapter.amendEntryStop('missing', 58_000, 'main')).rejects.toThrow(/no order with id 'missing'/);
      expect(submitOrderAmend).not.toHaveBeenCalled();
      expect(writes.every((write) => !write.ok)).toBe(true);
    });
  });

  it('closes each matching position and reports partial ids when a later leg throws', async () => {
    const placeOrder = vi.fn().mockResolvedValueOnce(['id-1']).mockRejectedValueOnce(new Error('venue said no'));
    const positions = [position({ side: 'long' }), position({ side: 'short', contracts: 1 })];
    const exchange = { name: 'binance', placeOrder, store: { positions } };
    const { host, writes } = fakeHost({
      getExchange: () => exchange as never,
      getStore: () => ({ positions, markets: [market()] }) as never,
    });

    await expect(createCoreAdapter(host).closePosition({ symbol: 'BTCUSDT' } as never, 'main')).rejects.toThrow(
      /venue said no/,
    );
    // The first leg is already live — an observer that only saw the throw
    // would report the whole close as having done nothing.
    expect(writes.at(-1)).toMatchObject({ method: 'closePosition', ok: false, orderIds: ['id-1'] });
  });

  it('sizes a bare closePosition in NATIVE contracts, not base', async () => {
    // `position.contracts` is BASE. The fallback used to hand it straight to
    // `placeOrder`, whose `amount` is NATIVE — so on an OKX-shaped market with
    // `contractSize: 1000` a close asked for a thousand times the position.
    const okx = market({ contractSize: 1000 } as never);
    const held = position({ contracts: 2000, notional: 120_000 });
    const { host, placeOrder } = fakeHost({
      getStore: () => ({ positions: [held], markets: [okx] }) as never,
      findMarket: () => okx,
    });

    await createCoreAdapter(host).closePosition({ symbol: 'BTCUSDT' } as never, 'main');

    expect(placeOrder).toHaveBeenCalledWith(expect.objectContaining({ amount: 2, reduceOnly: true }));
  });

  it('refuses a default close when native size evidence disagrees', async () => {
    const positions = [position({ contracts: 2, extra: { contractsNative: 1 } })];
    const { host, placeOrder } = fakeHost({ getStore: () => ({ positions, markets: [market()] }) as never });
    await expect(createCoreAdapter(host).closePosition({ symbol: 'BTCUSDT' } as never, 'main')).rejects.toThrow(
      /unknown/i,
    );
    expect(placeOrder).not.toHaveBeenCalled();
  });

  it('leaves an explicitly supplied close amount alone — it is already native', async () => {
    const okx = market({ contractSize: 1000 } as never);
    const held = position({ contracts: 2000, notional: 120_000 });
    const { host, placeOrder } = fakeHost({
      getStore: () => ({ positions: [held], markets: [okx] }) as never,
      findMarket: () => okx,
    });

    await createCoreAdapter(host).closePosition({ symbol: 'BTCUSDT', amount: 1 } as never, 'main');

    expect(placeOrder).toHaveBeenCalledWith(expect.objectContaining({ amount: 1 }));
  });

  it('asks the host to name the venue before guessing from the exchange handle', () => {
    const readExchangeNameForAccount = vi.fn(() => 'okx' as never);
    const { host } = fakeHost({ readExchangeNameForAccount });
    expect(createCoreAdapter(host).getActiveExchange()).toBe('okx');
    expect(readExchangeNameForAccount).toHaveBeenCalledWith('main');
  });

  it('clamps a reduce-only order on an auto-downsize venue, and not elsewhere', async () => {
    const binance = fakeHost();
    (await binance.host) && null;
    const hyper = fakeHost({ exchangeName: 'hyperliquid' });
    await createCoreAdapter(hyper.host).placeOrder(
      { symbol: 'BTCUSDT', side: 'sell', type: OrderType.Market, amount: 5, reduceOnly: true } as never,
      'main',
    );
    // 5 asked for, 2 contracts held, 1 already resting as a reduce-only sell
    // ahead of it — so 1 is the only size that does not over-reduce.
    expect(hyper.placeOrder.mock.calls[0][0].amount).toBe(1);

    await createCoreAdapter(binance.host).placeOrder(
      { symbol: 'BTCUSDT', side: 'sell', type: OrderType.Market, amount: 5, reduceOnly: true } as never,
      'main',
    );
    expect(binance.placeOrder.mock.calls[0][0].amount).toBe(5);
  });
});

describe('position close hook and id-targeted close', () => {
  const rows = [
    position({ id: 'first' }),
    position({ id: 'second' }),
    position({ id: 'short', side: PositionSide.Short }),
  ];
  const book = () => ({ markets: [market()], positions: rows });

  it('matches id AND symbol/side, with no fallback when the id is absent', async () => {
    const f = fakeHost({ getStore: book as never });
    const adapter = createCoreAdapter(f.host);
    await adapter.closePosition({ symbol: 'BTCUSDT', id: 'second', side: PositionSide.Long }, 'main');
    expect(f.placeOrder).toHaveBeenCalledTimes(1);
    for (const opts of [
      { symbol: 'BTCUSDT', id: 'missing' },
      { symbol: 'BTCUSDT', id: 'second', side: PositionSide.Short },
      { symbol: 'ETHUSDT', id: 'second' },
    ])
      await expect(adapter.closePosition(opts, 'main')).resolves.toEqual({ orderIds: [] });
    expect(f.placeOrder).toHaveBeenCalledTimes(1);
  });

  it('calls the hook once with the candidate batch and returns executed ids and skips', async () => {
    const skipped = [{ id: 'first', symbol: 'BTCUSDT', side: PositionSide.Long, reason: 'locked' as const }];
    const hook: NonNullable<HostBindings['runPositionCloses']> = vi.fn(async (account, positions, execute) => {
      expect(account).toBe('main');
      expect(positions.map((p) => p.id)).toEqual(['first', 'second']);
      return { orderIds: await execute(positions[1]), skipped };
    });
    const f = fakeHost({ getStore: book as never, runPositionCloses: hook });
    await expect(
      createCoreAdapter(f.host).closePosition({ symbol: 'BTCUSDT', side: PositionSide.Long }, 'main'),
    ).resolves.toEqual({ orderIds: ['order-1'], skipped });
    expect(hook).toHaveBeenCalledTimes(1);
    expect(f.placeOrder).toHaveBeenCalledTimes(1);
    expect(f.writes.at(-1)).toMatchObject({ ok: true, orderIds: ['order-1'] });
  });

  it('does not size or send a locked candidate with unknown native size', async () => {
    const f = fakeHost({
      getStore: (() => ({ markets: [market()], positions: [position({ contracts: NaN })] })) as never,
      runPositionCloses: async (_account, positions) => ({
        orderIds: [],
        skipped: positions.map((p) => ({
          id: p.id,
          symbol: p.symbol,
          side: p.side,
          reason: 'locked-group' as const,
        })),
      }),
    });
    const result = await createCoreAdapter(f.host).closePosition({ symbol: 'BTCUSDT' }, 'main');
    expect(result).toMatchObject({ orderIds: [], skipped: [{ reason: 'locked-group' }] });
    expect(f.placeOrder).not.toHaveBeenCalled();
  });

  it('checks the original owner after the hook awaits, before the first send', async () => {
    const f = fakeHost();
    const original = f.host.getExchange('main');
    let current = original;
    const host: HostBindings = {
      ...f.host,
      getExchange: () => current,
      runPositionCloses: async (_account, positions, execute) => {
        await Promise.resolve();
        current = { ...original! };
        return { orderIds: await execute(positions[0]) };
      },
    };
    await expect(createCoreAdapter(host).closePosition({ symbol: 'BTCUSDT' }, 'main')).rejects.toThrow(/changed/i);
    expect(f.placeOrder).not.toHaveBeenCalled();
  });

  it('never returns fabricated ids', async () => {
    const f = fakeHost({
      runPositionCloses: async (_account, positions, execute) => {
        await execute(positions[0]);
        return { orderIds: ['fabricated'] };
      },
    });
    await expect(createCoreAdapter(f.host).closePosition({ symbol: 'BTCUSDT' }, 'main')).resolves.toEqual({
      orderIds: ['order-1'],
    });
    expect(f.placeOrder).toHaveBeenCalledTimes(1);
  });

  it('retains an execute failure even when the hook catches it', async () => {
    const failure = new Error('unknown outcome');
    const f = fakeHost({
      runPositionCloses: async (_account, positions, execute) => {
        await execute(positions[0]).catch(() => {});
        return { orderIds: [] };
      },
    });
    f.placeOrder.mockRejectedValueOnce(failure);
    await expect(createCoreAdapter(f.host).closePosition({ symbol: 'BTCUSDT' }, 'main')).rejects.toBe(failure);
    expect(f.placeOrder).toHaveBeenCalledTimes(1);
    expect(f.writes.at(-1)).toMatchObject({ ok: false, error: 'unknown outcome' });
  });

  it.each(['resolve', 'reject'] as const)('refuses execute after the hook settles: %s', async (outcome) => {
    let late: () => Promise<readonly string[]>;
    const failure = new Error('hook refused');
    const f = fakeHost({
      runPositionCloses: async (_account, positions, execute) => {
        late = () => execute(positions[0]);
        if (outcome === 'reject') throw failure;
        return { orderIds: [] };
      },
    });
    const result = createCoreAdapter(f.host).closePosition({ symbol: 'BTCUSDT' }, 'main');
    if (outcome === 'reject') await expect(result).rejects.toBe(failure);
    else await expect(result).resolves.toEqual({ orderIds: [] });
    await expect(late!()).rejects.toThrow(/closed/);
    expect(f.placeOrder).not.toHaveBeenCalled();
  });

  it('waits for a started execution even if the hook does not await it', async () => {
    let finish: (ids: string[]) => void;
    const f = fakeHost({
      runPositionCloses: async (_account, positions, execute) => {
        void execute(positions[0]);
        return { orderIds: [] };
      },
    });
    f.placeOrder.mockImplementationOnce(
      () =>
        new Promise<string[]>((resolve) => {
          finish = resolve;
        }),
    );
    let settled = false;
    const result = createCoreAdapter(f.host)
      .closePosition({ symbol: 'BTCUSDT' }, 'main')
      .then((value) => {
        settled = true;
        return value;
      });
    await Promise.resolve();
    await Promise.resolve();
    expect(settled).toBe(false);
    expect(f.writes).toEqual([]);
    finish!(['accepted']);
    await expect(result).resolves.toEqual({ orderIds: ['accepted'] });
    expect(f.writes.at(-1)).toMatchObject({ ok: true, orderIds: ['accepted'] });
  });

  it.each([
    ['notSent', 'rejected'],
    ['rejected', 'rejected'],
    ['unknown', 'unknown'],
  ])('a later leg that failed as %s never denies the close already sent', async (own, outcome) => {
    const f = fakeHost({ getStore: book as never });
    const failure = Object.assign(new Error('no'), { venueCode: '110', outcome: own });
    f.placeOrder.mockResolvedValueOnce(['accepted']).mockRejectedValueOnce(failure);
    const error = await createCoreAdapter(f.host)
      .closePosition({ symbol: 'BTCUSDT' }, 'main')
      .catch((thrown: unknown) => thrown);
    expect(error).toMatchObject({
      message: 'no (Orders already sent: accepted)',
      partialOrderIds: ['accepted'],
      partialOrderCount: 1,
      venueCode: '110',
      outcome,
    });
    expect(error).toBe(failure);
  });

  it("keeps a host's own error type and words when the close already sent returned no id", async () => {
    class HostBindingError extends Error {
      readonly outcome = 'notSent';
    }
    const f = fakeHost({ getStore: book as never });
    const failure = new HostBindingError('account changed');
    f.placeOrder.mockResolvedValueOnce([]).mockRejectedValueOnce(failure);
    const error = await createCoreAdapter(f.host)
      .closePosition({ symbol: 'BTCUSDT' }, 'main')
      .catch((thrown: unknown) => thrown);
    expect(error).toBeInstanceOf(HostBindingError);
    expect(error).toMatchObject({ message: 'account changed', outcome: 'rejected', partialOrderCount: 1 });
  });

  it('propagates an unknown send outcome once, retaining earlier ids in the audit', async () => {
    const failure = new Error('unknown outcome');
    const f = fakeHost({
      getStore: book as never,
      runPositionCloses: async (_account, positions, execute) => {
        const ids: string[] = [];
        for (const p of positions) ids.push(...(await execute(p)));
        return { orderIds: ids };
      },
    });
    f.placeOrder.mockResolvedValueOnce(['accepted']).mockRejectedValueOnce(failure);
    await expect(createCoreAdapter(f.host).closePosition({ symbol: 'BTCUSDT' }, 'main')).rejects.toBe(failure);
    expect(f.placeOrder).toHaveBeenCalledTimes(2);
    expect(f.writes.at(-1)).toMatchObject({ ok: false, orderIds: ['accepted'] });
  });
});
