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
});
