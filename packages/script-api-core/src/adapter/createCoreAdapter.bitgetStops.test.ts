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
