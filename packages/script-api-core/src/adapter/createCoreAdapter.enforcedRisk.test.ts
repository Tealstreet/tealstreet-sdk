import type { PlaceOrderOpts } from '../../../safe-cex/src/types';
import type { OpeningOrderSizing } from '../api/CoreApi.types';
import type { HostBindings, HostExchange, HostOpeningAdmission } from './HostBindings';

import { describe, expect, it, vi } from 'vitest';

import { nativeFixture } from '../../../safe-cex/src/__tests__/cutover/nativeFixture';
import { capturePlacementIntent, runWithPlacementIntent } from '../../../safe-cex/src/placementIntentContext';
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
      throw new Error('Not sent. Not even one lot fits within the max loss.');
    });
    await expect(f.adapter.placeOrder(limit(2), 'main')).rejects.toThrow('Not even one lot fits');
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
    await expect(f.adapter.placeOrder(limit(2), 'main')).rejects.toThrow('ledger write failed');
    expect(settle).toHaveBeenCalledTimes(1);
    expect(f.sent).toHaveLength(1);
  });

  it('refuses an admission that does not answer every order', async () => {
    const f = fixture((_account, orders) => ({ orders: orders.slice(1), reserve: () => () => {} }));
    await expect(f.adapter.placeOrders([limit(1), limit(2)], 'main')).rejects.toThrow('returned 1 orders for 2');
    expect(f.sent).toEqual([]);
  });
});

describe('durable opening acknowledgements (TEAL-465)', () => {
  it.each(['single', 'batch'] as const)(
    'reserves a %s before awaiting its bracket, and sends only after acknowledgement',
    async (kind) => {
      let acknowledge!: () => void;
      const settle = vi.fn();
      const reserve = vi.fn(() => settle);
      const beforeSend = vi.fn(
        () =>
          new Promise<void>((resolve) => {
            acknowledge = resolve;
          }),
      );
      const f = fixture((_account, orders) => ({ orders, reserve, beforeSend }));
      const pending =
        kind === 'single' ? f.adapter.placeOrder(limit(2), 'main') : f.adapter.placeOrders([limit(2)], 'main');
      expect(reserve).toHaveBeenCalledOnce();
      expect(beforeSend).toHaveBeenCalledOnce();
      expect(f.sent).toEqual([]);
      expect(settle).not.toHaveBeenCalled();
      acknowledge();
      await pending;
      expect(f.sent).toHaveLength(1);
      expect(settle).toHaveBeenCalledOnce();
      expect(settle).toHaveBeenCalledWith({ ids: ['id-1'] });
    },
  );

  it.each(['single', 'batch'] as const)(
    'withholds a %s and releases it as notSent when acknowledgement fails',
    async (kind) => {
      const settle = vi.fn();
      const failure = Object.assign(new Error('Record unavailable'), { outcome: 'unknown' });
      const f = fixture((_account, orders) => ({
        orders,
        reserve: () => settle,
        beforeSend: async () => {
          throw failure;
        },
      }));
      const pending =
        kind === 'single' ? f.adapter.placeOrder(limit(2), 'main') : f.adapter.placeOrders([limit(2)], 'main');
      await expect(pending).rejects.toBe(failure);
      expect(f.sent).toEqual([]);
      expect(settle).toHaveBeenCalledExactlyOnceWith({ error: expect.objectContaining({ outcome: 'notSent' }) });
    },
  );

  it('refuses an account replacement during the await without renewing the engine', async () => {
    let acknowledge!: () => void;
    const settle = vi.fn();
    const f = fixture((_account, orders) => ({
      orders,
      reserve: () => settle,
      beforeSend: () =>
        new Promise<void>((resolve) => {
          acknowledge = resolve;
        }),
    }));
    const pending = f.adapter.placeOrder(limit(2), 'main');
    const successor = { ...f.exchange, placeOrder: vi.fn(async () => ['wrong-owner']) };
    f.host.getExchange = () => successor;
    acknowledge();
    await expect(pending).rejects.toThrow('Account changed before send');
    expect(f.sent).toEqual([]);
    expect(successor.placeOrder).not.toHaveBeenCalled();
    expect(settle).toHaveBeenCalledExactlyOnceWith({ error: expect.objectContaining({ outcome: 'notSent' }) });
  });

  it('keeps the original synchronous dispatch when no acknowledgement hook exists', async () => {
    const f = fixture((_account, orders) => ({ orders, reserve: () => () => {} }));
    const pending = f.adapter.placeOrder(limit(2), 'main');
    expect(f.sent).toHaveLength(1);
    await pending;
  });
});

it.each(['single', 'batch'] as const)(
  'retains the caller placement intent across a %s acknowledgement wait',
  async (kind) => {
    const observed: (string | undefined)[] = [];
    const id = '019a9b43-1000-7000-8000-000000000001';
    const f = fixture(
      (_account, orders) => ({
        orders,
        reserve: () => () => {},
        beforeSend: async () => {
          await Promise.resolve();
        },
      }),
      async () => {
        observed.push(capturePlacementIntent()?.id);
        return ['native'];
      },
    );
    await runWithPlacementIntent(id, () =>
      kind === 'single' ? f.adapter.placeOrder(limit(2), 'main') : f.adapter.placeOrders([limit(2)], 'main'),
    );
    expect(observed).toEqual([id]);
    expect(capturePlacementIntent()).toBeUndefined();
  },
);
