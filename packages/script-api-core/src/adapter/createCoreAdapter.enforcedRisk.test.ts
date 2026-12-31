import type { PlaceOrderOpts } from '../../../safe-cex/src/types';
import type { OpeningOrderSizing } from '../api/CoreApi.types';
import type { HostBindings, HostExchange, HostOpeningAdmission } from './HostBindings';

import { describe, expect, it, vi } from 'vitest';

import { nativeFixture } from '../../../safe-cex/src/__tests__/cutover/nativeFixture';
import { FrameStore } from '../../../safe-cex/src/store/frameStore';
import { OrderSide, OrderType } from '../../../safe-cex/src/types';
import { createCoreAdapter } from './createCoreAdapter';

// TEAL-462 (Sam, 2026-12-11): a program's opening order is sized down by the host's gate, never refused for size.
const symbol = 'BTCUSDT';
const sizing = (requestedSize: number, sentSize: number): OpeningOrderSizing => ({
  symbol,
  requestedSize,
  sentSize,
  maxLoss: 100,
  currency: 'USDT',
  reason: `Sized down from ${requestedSize} to ${sentSize} to fit the max loss of 100 USDT.`,
});

function fixture(admit?: HostBindings['admitOpeningOrders'], send?: () => Promise<string[]>) {
  const store = new FrameStore();
  store.apply(
    nativeFixture({
      markets: [
        {
          reduceOnlyMarket: false,
          id: symbol,
          symbol,
          base: 'BTC',
          quote: 'USDT',
          active: true,
          contractSize: 1,
          isSpot: false,
          precision: { amount: 0.1, price: 1 },
          limits: { amount: { min: 0.1, max: 100 }, leverage: { min: 1, max: 100 } },
        },
      ],
    }),
  );
  const sent: PlaceOrderOpts[][] = [];
  const placeOrder = vi.fn(async (order: PlaceOrderOpts) => {
    sent.push([order]);
    return send ? send() : ['id-1'];
  });
  const placeOrders = vi.fn(async (orders: PlaceOrderOpts[]) => {
    sent.push(orders);
    return send ? send() : orders.map((_, i) => `id-${i + 1}`);
  });
  const exchange: HostExchange = { name: 'binance', store, placeOrder, placeOrders };
  const host: HostBindings = {
    getExchange: () => exchange,
    getStore: () => store,
    readActiveAccount: () => 'main',
    readActiveSymbol: () => symbol,
    readStreamingAccounts: () => ['main'],
    readAllAccounts: () => [{ name: 'main', exchange: 'binance' }],
    readOrderbook: () => undefined,
    ...(admit ? { admitOpeningOrders: admit } : {}),
  };
  return { adapter: createCoreAdapter(host), sent, host, exchange };
}

const limit = (amount: number) => ({ symbol, side: OrderSide.Buy, type: OrderType.Limit, amount, price: 100 });

describe('createCoreAdapter enforced risk admission', () => {
  it('sends the sized-down order and reports requested size, sent size and reason', async () => {
    const settle = vi.fn();
    const admit = vi.fn((_account: string, orders: readonly PlaceOrderOpts[]): HostOpeningAdmission => ({
      orders: orders.map((order) => ({ ...order, amount: 0.3 })),
      sizing: [sizing(orders[0].amount, 0.3)],
      reserve: () => settle,
    }));
    const f = fixture(admit);
    const result = await f.adapter.placeOrder(limit(2), 'main');
    expect(f.sent).toEqual([[expect.objectContaining({ amount: 0.3 })]]);
    expect(result).toEqual({ orderIds: ['id-1'], sizing: sizing(2, 0.3) });
    expect(admit).toHaveBeenCalledWith('main', [expect.objectContaining({ amount: 2 })]);
    expect(settle).toHaveBeenCalledWith({ ids: ['id-1'] });
  });

  it('sizes a batch down and returns each sizing', async () => {
    const admit = (_account: string, orders: readonly PlaceOrderOpts[]): HostOpeningAdmission => ({
      orders: orders.map((order) => ({ ...order, amount: order.amount / 2 })),
      sizing: [sizing(3, 1.5)],
      reserve: () => () => {},
    });
    const f = fixture(admit);
    const result = await f.adapter.placeOrders([limit(1), limit(2)], 'main');
    expect(f.sent[0].map((order) => order.amount)).toEqual([0.5, 1]);
    expect(result).toEqual({ orderIds: ['id-1', 'id-2'], sizing: [sizing(3, 1.5)] });
  });

  it('sends nothing when the host refuses (nothing fits)', async () => {
    const f = fixture(() => {
      throw new Error('Not sent. Even the smallest size would take this trade past its max loss.');
    });
    await expect(f.adapter.placeOrder(limit(2), 'main')).rejects.toThrow('Even the smallest size');
    expect(f.sent).toEqual([]);
  });

  it('sends unchanged, with no sizing, when the mode does not govern the order', async () => {
    const f = fixture(() => undefined);
    await expect(f.adapter.placeOrder(limit(2), 'main')).resolves.toEqual({ orderIds: ['id-1'] });
    expect(f.sent).toEqual([[expect.objectContaining({ amount: 2 })]]);
    // a host without the mode (CLI, mobile) is not asked at all
    await expect(fixture().adapter.placeOrder(limit(2), 'main')).resolves.toEqual({ orderIds: ['id-1'] });
  });

  it('settles the reservation with a failed send', async () => {
    const settle = vi.fn();
    const failure = new Error('venue said no');
    const f = fixture(
      (_account, orders) => ({ orders, reserve: () => settle }),
      () => Promise.reject(failure),
    );
    await expect(f.adapter.placeOrder(limit(2), 'main')).rejects.toBe(failure);
    expect(settle).toHaveBeenCalledWith({ error: failure });
  });

  it('a settle that throws after the send settles exactly once', async () => {
    const settle = vi.fn(() => {
      throw new Error('ledger write failed');
    });
    const f = fixture((_account, orders) => ({ orders, reserve: () => settle }));
    // It used to reject here. The order was accepted, so the call now returns it, and the observer gets the error (TEAL-1400).
    await expect(f.adapter.placeOrder(limit(2), 'main')).resolves.toMatchObject({ orderIds: ['id-1'] });
    expect(settle).toHaveBeenCalledTimes(1);
    expect(f.sent).toHaveLength(1);
  });

  it('refuses an admission that does not answer every order', async () => {
    const f = fixture((_account, orders) => ({ orders: orders.slice(1), reserve: () => () => {} }));
    await expect(f.adapter.placeOrders([limit(1), limit(2)], 'main')).rejects.toThrow('returned 1 orders for 2');
    expect(f.sent).toEqual([]);
  });
});
