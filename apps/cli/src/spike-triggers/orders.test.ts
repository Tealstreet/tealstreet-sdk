import type { ExchangeLike } from '@tealstreet/cli-core';
import type { SpikeAction } from '@tealstreet/script-api-core/src/order/spikeTriggers/engine';

import { beforeEach, describe, expect, it, vi } from 'vitest';

import { MemoryPreprocessStore } from '@tealstreet/cli-core';
import { setCliEnforcedRiskHost } from '@tealstreet/cli-core/src/order/enforcedRisk/host';
import { setEnforcedRiskPolicy } from '@tealstreet/cli-core/src/order/enforcedRisk/policy';
import { recordSpikeEvent } from '../audit-log';
import { createCliSpikeOrders } from './orders';

vi.mock('../audit-log', () => ({ recordSpikeEvent: vi.fn() }));

const market = {
  symbol: 'BTCUSDT',
  base: 'BTC',
  quote: 'USDT',
  precision: { amount: 0.001, price: 0.1 },
  limits: { amount: { min: 0.001 } },
};

const setup = () => {
  const state = { simulating: false, autoStop: true, locked: false, ceiling: 0, stalled: false };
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
    fatFingerCeiling: () => state.ceiling,
    autoStopActive: () => state.autoStop,
    priceStalled: (_symbol, ruleId) => ruleId === 'r1' && state.stalled,
    isLocked: () => state.locked,
    notice: vi.fn(),
  });
  return { state, limits, exchange, orders };
};

const action = (over: Partial<SpikeAction> = {}) =>
  ({ kind: 'open', symbol: 'BTCUSDT', side: 'buy', size: 0.0129, ...over }) as SpikeAction;

let the: ReturnType<typeof setup>;
const sendMarket = (sent: SpikeAction) => the.orders.market(sent, 'r1');
beforeEach(() => {
  vi.clearAllMocks();
  the = setup();
});

describe('a spike rule’s orders', () => {
  it('sends the order rounded, and says the size it sent', async () => {
    await expect(sendMarket(action())).resolves.toMatchObject({ ids: ['o1'], sent: 0.013 });
    expect(the.exchange.placeOrder.mock.calls[0][0]).toMatchObject({ side: 'buy', amount: 0.013, reduceOnly: false });
  });

  it.each([
    ['contracts of 1000 coins', { contractSize: 1000, precision: { amount: 0.01, price: 0.1 } }, 0.02, '20'],
    ['contracts of 100 dollars', { contractSize: 100, isInverse: true, precision: { amount: 1, price: 0.1 } }, 3, '3'],
  ])('logs coins where the exchange takes %s, and sends its own size', async (_name, over, size, shown) => {
    the.exchange.store.markets = [{ ...market, ...over }];
    await sendMarket(action({ size }));
    expect(the.exchange.placeOrder.mock.calls[0][0]).toMatchObject({ amount: size });
    expect(recordSpikeEvent).toHaveBeenLastCalledWith('main', `buy ${shown} BTCUSDT market`, { orderIds: ['o1'] });
  });

  it('sends a close reduce-only', async () => {
    await sendMarket(action({ kind: 'reduceOnly', side: 'sell' }));
    expect(the.exchange.placeOrder.mock.calls[0][0]).toMatchObject({ side: 'sell', reduceOnly: true });
  });

  it('sends nothing while simulating', async () => {
    the.state.simulating = true;
    await expect(sendMarket(action())).rejects.toMatchObject({ outcome: 'notSent' });
    await expect(the.orders.cancel([{ id: 'o1', symbol: 'BTCUSDT' }] as never)).rejects.toMatchObject({
      outcome: 'notSent',
    });
    expect(the.exchange.placeOrder).not.toHaveBeenCalled();
    expect(the.exchange.cancelOrders).not.toHaveBeenCalled();
  });

  it('cancels a rule’s own resting limit while simulating, and nothing else', async () => {
    await the.orders.limit(action(), 99);
    the.state.simulating = true;
    await the.orders.cancel([{ id: 'o1', symbol: 'BTCUSDT' }] as never);
    expect(the.exchange.cancelOrders).toHaveBeenCalledExactlyOnceWith([{ id: 'o1', symbol: 'BTCUSDT' }]);
    await expect(the.orders.cancel([{ id: 'o1' }, { id: 'other' }] as never)).rejects.toMatchObject({
      outcome: 'notSent',
    });
    expect(the.exchange.cancelOrders).toHaveBeenCalledTimes(1);
  });

  it('checks the USD fat finger ceiling as it sends an opening, and never on a close', async () => {
    the.state.ceiling = 1.5;
    await sendMarket(action());
    the.exchange.store.tickers[0].last = 200;
    for (const send of [() => sendMarket(action()), () => the.orders.limit(action(), 150)])
      await expect(send()).rejects.toMatchObject({
        outcome: 'notSent',
        message: expect.stringContaining('Max allowed order size is $1.5'),
      });
    the.exchange.store.tickers = [];
    await expect(sendMarket(action())).rejects.toMatchObject({ outcome: 'notSent' });
    expect(the.exchange.placeOrder).toHaveBeenCalledTimes(1);
    await sendMarket(action({ kind: 'reduceOnly', side: 'sell' }));
    expect(the.exchange.placeOrder).toHaveBeenCalledTimes(2);
  });

  it('refuses a market opening at a stalled price with every limit off, and never a close or a limit order', async () => {
    the.state.stalled = true;
    await expect(sendMarket(action())).rejects.toMatchObject({
      outcome: 'notSent',
      message: expect.stringContaining('The price is out of date'),
    });
    the.limits.setBudget(1);
    await expect(sendMarket(action())).rejects.toThrow('The price is out of date');
    expect(the.exchange.placeOrder).not.toHaveBeenCalled();
    the.limits.setBudget(0);
    await sendMarket(action({ kind: 'reduceOnly', side: 'sell' }));
    await the.orders.limit(action(), 99);
    await the.orders.market(action(), 'another rule');
    expect(the.exchange.placeOrder).toHaveBeenCalledTimes(3);
  });

  it('checks the ceiling again once Auto SL has admitted the order, at the price of that moment', async () => {
    let whileWaiting = () => undefined as void;
    setEnforcedRiskPolicy(() => ({}) as never);
    setCliEnforcedRiskHost({
      readSettings: () => ({ status: 'on', settings: { enabled: true } }),
      accountOf: () => 'main',
      report: vi.fn(),
      autoStop: {
        active: () => true,
        tightenThenAdmit: async ({ apply }: { apply: (outcome: object) => unknown }) => {
          await Promise.resolve();
          whileWaiting();
          return apply({ kind: 'ungoverned' });
        },
      },
    } as never);
    try {
      const { placeOrder } = the.exchange;
      the.state.ceiling = 1.5;
      await sendMarket(action());
      expect(placeOrder).toHaveBeenCalledTimes(1);
      whileWaiting = () => void (the.exchange.store.tickers[0].last = 120);
      await expect(sendMarket(action())).rejects.toMatchObject({
        outcome: 'notSent',
        message: expect.stringContaining('Max allowed order size is $1.5'),
      });
      the.exchange.store.tickers[0].last = 100;
      the.state.ceiling = 0;
      whileWaiting = () => void (the.state.stalled = true);
      await expect(sendMarket(action())).rejects.toMatchObject({
        outcome: 'notSent',
        message: expect.stringContaining('The price is out of date'),
      });
      the.state.stalled = false;
      the.state.ceiling = 0;
      whileWaiting = () => void (the.state.simulating = true);
      await expect(sendMarket(action())).rejects.toMatchObject({ outcome: 'notSent' });
      expect(placeOrder).toHaveBeenCalledTimes(1);
    } finally {
      setCliEnforcedRiskHost(undefined as never);
      setEnforcedRiskPolicy(undefined as never);
    }
  });

  it('never holds up a close on a TradFi market, and refuses an opening there', async () => {
    const stock = { ...market, symbol: 'SHOPUSDT', info: { symbolType: 'stock', underlyingTicker: 'SHOP' } };
    the.exchange.store.markets = [stock];
    const opening = action({ symbol: 'SHOPUSDT' });
    const closing = action({ symbol: 'SHOPUSDT', kind: 'reduceOnly', side: 'sell' });
    expect(the.orders.refusal(opening, stock as never)).toContain('agreement');
    expect(the.orders.refusal(closing, stock as never)).toBeUndefined();
    await sendMarket(closing);
    await the.orders.limit(closing, 100);
    await the.orders.stop('SHOPUSDT', 'sell' as never, 90, 0.01);
    expect(the.exchange.placeOrder).toHaveBeenCalledTimes(3);
  });

  it('records an order answered without an id as sent, not confirmed', async () => {
    await sendMarket(action());
    expect(recordSpikeEvent).toHaveBeenLastCalledWith('main', expect.any(String), { orderIds: ['o1'] });
    the.exchange.placeOrder.mockResolvedValueOnce([]);
    await sendMarket(action());
    expect(recordSpikeEvent).toHaveBeenLastCalledWith('main', expect.any(String), {
      ok: false,
      error: 'sent, not confirmed',
    });
  });

  it('holds an opening to the trader’s fat finger and budget limits, and never a close', async () => {
    the.limits.setFatfinger('BTCUSDT', 0.001);
    await expect(sendMarket(action())).rejects.toMatchObject({ outcome: 'notSent' });
    await sendMarket(action({ kind: 'reduceOnly', side: 'sell' }));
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
