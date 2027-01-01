import { describe, expect, it, vi } from 'vitest';
import { OrderSide, OrderStatus, OrderType, PositionSide } from '@tealstreet/safe-cex/src/types';
import { createCoreAdapter } from './createCoreAdapter';

// TEAL-1090: a script close must reach the clamp with the exchange's own account mode.
const fixture = (bitgetAccountMode?: 'classic' | 'uta') => {
  const placeOrder = vi.fn(async () => ['close']);
  const stop = (id: string, price: number) => ({
    id,
    symbol: 'ETHUSDT',
    type: OrderType.StopLoss,
    side: OrderSide.Sell,
    price,
    amount: 10,
    filled: 0,
    status: OrderStatus.Open,
    reduceOnly: true,
  });
  const store = {
    markets: [
      {
        id: 'ETHUSDT',
        symbol: 'ETHUSDT',
        contractSize: 1,
        precision: { amount: 1, price: 0.00001 },
        limits: { amount: { min: 1, max: 1_000_000 } },
      },
    ],
    positions: [{ symbol: 'ETHUSDT', side: PositionSide.Long, contracts: 10 }],
    orders: [stop('sl-1', 0.047), stop('sl-2', 0.046)],
    tickers: [{ symbol: 'ETHUSDT', last: 0.05, mark: 0.05 }],
  };
  const exchange = { name: 'bitget', bitgetAccountMode, placeOrder, store };
  const adapter = createCoreAdapter({ getExchange: () => exchange, getStore: () => store } as never);
  return {
    store,
    placeOrder,
    close: () =>
      adapter.placeOrder(
        { symbol: 'ETHUSDT', side: OrderSide.Sell, type: OrderType.Market, amount: 10, reduceOnly: true } as never,
        'bitget',
      ),
  };
};

describe('CoreAdapter close beside two full-size Bitget stops', () => {
  it('sends the whole position on a detected unified account', async () => {
    const { placeOrder, close } = fixture('uta');
    await close();
    expect(placeOrder).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ amount: 10, reduceOnly: true }));
  });

  it.each(['classic', undefined] as const)(
    'refuses when the mode is %s, as the stops may hold the size',
    async (mode) => {
      const { placeOrder, close } = fixture(mode);
      await expect(close()).rejects.toThrow('10 of your ETHUSDT position is reserved by 2 open close orders');
      expect(placeOrder).not.toHaveBeenCalled();
    },
  );
});

// TEAL-1174: a script that asked for 10 and got 6 sent was told nothing.
describe('CoreAdapter reduce-only orders cut by a resting order', () => {
  const limit = {
    id: 'limit',
    symbol: 'ETHUSDT',
    type: OrderType.Limit,
    side: OrderSide.Sell,
    price: 0.06,
    amount: 4,
    filled: 0,
    status: OrderStatus.Open,
    reduceOnly: true,
  };
  const cut = {
    symbol: 'ETHUSDT',
    requestedSize: 10,
    sentSize: 6,
    reason: 'Reduced from 10 to 6: 4 of your ETHUSDT position is reserved by 1 open close order',
  };

  it('returns and logs the cut on placeOrder and placeOrders', async () => {
    const { store } = fixture();
    const onWrite = vi.fn();
    const exchange = {
      name: 'bitget',
      placeOrder: vi.fn(async () => ['one']),
      placeOrders: vi.fn(async () => ['two']),
      store: { ...store, orders: [limit] },
    };
    const adapter = createCoreAdapter({
      getExchange: () => exchange,
      getStore: () => exchange.store,
      onWrite,
    } as never);
    const order = { symbol: 'ETHUSDT', side: OrderSide.Sell, type: OrderType.Market, amount: 10, reduceOnly: true };
    expect(await adapter.placeOrder(order as never, 'bitget')).toEqual({ orderIds: ['one'], cut });
    expect(await adapter.placeOrders([order] as never, 'bitget')).toEqual({ orderIds: ['two'], cuts: [cut] });
    expect(onWrite.mock.calls.map(([event]) => event.summary)).toEqual([
      expect.stringContaining(cut.reason),
      expect.stringContaining(cut.reason),
    ]);
  });

  // Hyperliquid holds no size, but a limit past the mark fills first.
  describe('beside an order ahead', () => {
    const adapterFor = (admitOpeningOrders?: unknown) => {
      const { store } = fixture();
      const exchange = {
        name: 'hyperliquid',
        placeOrder: vi.fn(async (_order: { amount: number }) => ['one']),
        placeOrders: vi.fn(async (_orders: { amount: number }[]) => ['two']),
        store: { ...store, orders: [{ ...limit, price: 0.04 }] },
      };
      const adapter = createCoreAdapter({
        getExchange: () => exchange,
        getStore: () => exchange.store,
        ...(admitOpeningOrders ? { admitOpeningOrders } : {}),
      } as never);
      return { adapter, exchange };
    };
    const sell = (amount: number) =>
      ({ symbol: 'ETHUSDT', side: OrderSide.Sell, type: OrderType.Market, amount, reduceOnly: true }) as never;

    it.each([
      ['no admission', undefined],
      [
        'an acknowledged admission',
        (_: string, orders: unknown[]) => ({ orders, reserve: () => () => {}, beforeSend: async () => {} }),
      ],
      [
        'a refused admission',
        () => {
          throw new Error('refused');
        },
      ],
    ])('takes it off once, and reports what was sent: %s', async (_, admission) => {
      const { adapter, exchange } = adapterFor(admission);
      expect((await adapter.placeOrder(sell(10), 'hyperliquid')).cut).toMatchObject({ requestedSize: 10, sentSize: 6 });
      expect(exchange.placeOrder.mock.calls[0][0].amount).toBe(6);
      const { cuts } = await adapter.placeOrders([sell(10)], 'hyperliquid');
      expect(cuts).toMatchObject([{ requestedSize: 10, sentSize: 6 }]);
      expect(exchange.placeOrders.mock.calls[0][0][0].amount).toBe(6);
    });

    it('reports no cut for a close that was never sent', async () => {
      const { adapter, exchange } = adapterFor((_: string, orders: unknown[]) => ({
        orders,
        reserve: () => () => {},
        beforeSend: async () => {},
      }));
      exchange.placeOrders.mockRejectedValueOnce(Object.assign(new Error('shutting down'), { outcome: 'notSent' }));
      const { cuts, results } = await adapter.placeOrders([sell(10), sell(8)], 'hyperliquid');
      // Sized together, so the first took all 6 that are free and nothing is left for the second (TEAL-1534).
      // A cut that is reported is covered by "one result per order" below.
      expect(results?.map(({ parts }) => parts[0].outcome)).toEqual(['notSent', 'notSent']);
      expect(exchange.placeOrders).toHaveBeenCalledTimes(1);
      expect(cuts).toBeUndefined();
    });

    it('reports a cut partial close, and none when only the position caps it', async () => {
      const { adapter, exchange } = adapterFor();
      expect((await adapter.placeOrder(sell(8), 'hyperliquid')).cut).toMatchObject({ requestedSize: 8, sentSize: 6 });
      // 6 of the 10 are free, so 5 fits (TEAL-1534): it used to go out as 1.
      expect((await adapter.placeOrder(sell(5), 'hyperliquid')).cut).toBeUndefined();
      expect(exchange.placeOrder.mock.calls[1][0].amount).toBe(5);
      exchange.store.orders = [];
      expect((await adapter.placeOrder(sell(20), 'hyperliquid')).cut).toBeUndefined();
      expect(exchange.placeOrder.mock.calls[2][0].amount).toBe(10);
    });
  });
});

// TEAL-1534: the closes of one `placeOrders` call count each other, and the answer names every one of them.
describe('CoreAdapter placeOrders with more closes than the position', () => {
  const sell = (amount: number) =>
    ({ symbol: 'ETHUSDT', side: OrderSide.Sell, type: OrderType.Market, amount, reduceOnly: true }) as never;
  const run = async (host: object, amounts: number[]) => {
    const { store } = fixture();
    const sent: number[] = [];
    const exchange = {
      name: 'hyperliquid',
      placeOrders: vi.fn(async (orders: { amount: number }[]) => orders.map(({ amount }) => `id${sent.push(amount)}`)),
      store: { ...store, orders: [] },
    };
    const adapter = createCoreAdapter({
      getExchange: () => exchange,
      getStore: () => exchange.store,
      ...host,
    } as never);
    return { sent, result: await adapter.placeOrders(amounts.map(sell), 'hyperliquid') };
  };
  const reduced = 'Reduced from 4 to 2: 8 of your ETHUSDT position is reserved by 2 earlier orders of this batch';
  const leftOut = 'Order of 4 not sent: 10 of your ETHUSDT position is reserved by 3 earlier orders of this batch';
  const acknowledging = {
    admitOpeningOrders: (_: string, orders: unknown[]) => ({
      orders,
      reserve: () => () => {},
      beforeSend: async () => {},
    }),
  };
  const policy = {
    openingOrderPolicy: () => ({
      reduceOnlyMarket: () => false,
      admit: () => {
        throw new Error('no opening here');
      },
    }),
  };

  it('sends what fits and names the rest', async () => {
    const { sent, result } = await run({}, [4, 4, 4, 4]);
    expect(sent).toEqual([4, 4, 2]);
    expect(result.cuts).toEqual([
      { symbol: 'ETHUSDT', requestedSize: 4, sentSize: 2, reason: reduced },
      { symbol: 'ETHUSDT', requestedSize: 4, sentSize: 0, reason: leftOut },
    ]);
  });

  it.each([
    ['an acknowledged admission', acknowledging],
    ['an opening policy', policy],
  ])('does the same under %s, one result per order', async (_name, host) => {
    const { sent, result } = await run(host, [4, 4, 4, 4]);
    expect(sent).toEqual([4, 4, 2]);
    expect(result.results?.map(({ index, parts }) => [index, parts[0].outcome, parts[0].error])).toEqual([
      [0, 'accepted', undefined],
      [1, 'accepted', undefined],
      [2, 'accepted', undefined],
      [3, 'notSent', leftOut],
    ]);
    expect(result.cuts).toEqual([{ symbol: 'ETHUSDT', requestedSize: 4, sentSize: 2, reason: reduced }]);
  });

  it.each([
    ['nothing', {}],
    ['an acknowledged admission', acknowledging],
    ['an opening policy', policy],
  ])('leaves closes that fit alone under %s', async (_name, host) => {
    const { sent, result } = await run(host, [4, 4, 2]);
    expect(sent).toEqual([4, 4, 2]);
    expect(result.cuts).toBeUndefined();
  });
});
