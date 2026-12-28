import type { ExchangeLike } from '@tealstreet/cli-core';
import type { SpikeAction } from '@tealstreet/script-api-core/src/order/spikeTriggers/engine';

import { beforeEach, describe, expect, it, vi } from 'vitest';

import { MemoryPreprocessStore } from '@tealstreet/cli-core';
import { createCliSpikeOrders } from './orders';

const market = {
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001 } },
};

const setup = () => {
  const state = { simulating: false, autoStop: true, locked: false };
  const limits = new MemoryPreprocessStore();
  const exchange = {
    name: 'bybit',
    store: {
      markets: [market],
      tickers: [{ symbol: 'BTCUSDT', last: 100 }],
      positions: [],
      orders: [],
      socketHealth: { privateInitialized: true, privateHealthy: true },
    },
    placeOrder: vi.fn(async (_order: Record<string, unknown>) => ['o1']),
    cancelOrders: vi.fn(async () => undefined),
  };
  const orders = createCliSpikeOrders({
    account: 'main',
    exchange: exchange as unknown as ExchangeLike,
    limits,
    simulating: () => state.simulating,
    autoStopActive: () => state.autoStop,
    isLocked: () => state.locked,
    notice: vi.fn(),
  });
  return { state, limits, exchange, orders };
};

const action = (over: Partial<SpikeAction> = {}) =>
  ({ kind: 'open', symbol: 'BTCUSDT', side: 'buy', size: 0.0129, ...over }) as SpikeAction;

let the: ReturnType<typeof setup>;
beforeEach(() => {
  the = setup();
});

describe('a spike rule’s orders', () => {
  it('sends the order rounded, and says the size it sent', async () => {
    await expect(the.orders.market(action())).resolves.toMatchObject({ ids: ['o1'], sent: 0.013 });
    expect(the.exchange.placeOrder.mock.calls[0][0]).toMatchObject({ side: 'buy', amount: 0.013, reduceOnly: false });
  });

  it('sends a close reduce-only', async () => {
    await the.orders.market(action({ kind: 'reduceOnly', side: 'sell' }));
    expect(the.exchange.placeOrder.mock.calls[0][0]).toMatchObject({ side: 'sell', reduceOnly: true });
  });

  it('sends nothing while simulating', async () => {
    the.state.simulating = true;
    await expect(the.orders.market(action())).rejects.toMatchObject({ outcome: 'notSent' });
    await expect(the.orders.cancel([{ id: 'o1', symbol: 'BTCUSDT' }] as never)).rejects.toMatchObject({
      outcome: 'notSent',
    });
    expect(the.exchange.placeOrder).not.toHaveBeenCalled();
    expect(the.exchange.cancelOrders).not.toHaveBeenCalled();
  });

  it('holds an opening to the trader’s fat finger and budget limits, and never a close', async () => {
    the.limits.setFatfinger('BTCUSDT', 0.001);
    await expect(the.orders.market(action())).rejects.toMatchObject({ outcome: 'notSent' });
    await the.orders.market(action({ kind: 'reduceOnly', side: 'sell' }));
    expect(the.exchange.placeOrder).toHaveBeenCalledTimes(1);
  });

  it('refuses an opening without Auto SL or on a degraded connection, and no close', () => {
    expect(the.orders.refusal(action(), market as never)).toBeUndefined();
    the.exchange.store.socketHealth.privateHealthy = false;
    expect(the.orders.refusal(action(), market as never)).toContain('degraded');
    the.state.autoStop = false;
    expect(the.orders.refusal(action(), market as never)).toContain('Auto SL');
    expect(the.orders.refusal(action({ kind: 'reduceOnly' }), market as never)).toBeUndefined();
  });

  it('refuses to close a locked position', () => {
    const close = { symbol: 'BTCUSDT', positionSide: 'long' } as Parameters<typeof the.orders.closeRefusal>[0];
    expect(the.orders.closeRefusal(close, market as never)).toBeUndefined();
    the.state.locked = true;
    expect(the.orders.closeRefusal(close, market as never)).toContain('locked');
  });
});
