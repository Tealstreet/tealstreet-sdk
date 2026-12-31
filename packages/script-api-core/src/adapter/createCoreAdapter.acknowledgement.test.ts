import type { OrderPartResult } from '../api/CoreApi.types';
import type { HostAcknowledgedOpening, HostBindings, HostExchange, HostOpeningOrderPolicy } from './HostBindings';
import type { Order, PlaceOrderOpts, Position } from '../../../safe-cex/src/types';

import { afterEach, describe, expect, it, vi } from 'vitest';

import { nativeFixture } from '../../../safe-cex/src/__tests__/cutover/nativeFixture';
import {
  capturePlacementIntent,
  placementLegIntent,
  runWithPlacementIntent,
} from '../../../safe-cex/src/placementIntentContext';
import { FrameStore } from '../../../safe-cex/src/store/frameStore';
import { OrderSide, OrderType, PositionSide } from '../../../safe-cex/src/types';
import { InProcessProxy } from '../proxy/InProcessProxy';
import { createCoreAdapter } from './createCoreAdapter';

const symbol = 'BTCUSDT';
const limit = (amount = 2): PlaceOrderOpts => ({
  symbol,
  type: OrderType.Limit,
  side: OrderSide.Buy,
  amount,
  price: 100,
});
const close = (amount = 2): PlaceOrderOpts => ({
  symbol,
  type: OrderType.Market,
  side: OrderSide.Sell,
  amount,
  reduceOnly: true,
});
const flip = (amount = 15): PlaceOrderOpts => ({
  symbol,
  type: OrderType.Market,
  side: OrderSide.Sell,
  amount,
  stopLoss: 110,
});
const position: Position = {
  id: 'long',
  symbol,
  side: PositionSide.Long,
  contracts: 10,
  notional: 1000,
  entryPrice: 100,
  leverage: 1,
  unrealizedPnl: 0,
  liquidationPrice: null,
};

const deferred = () => {
  let resolve!: () => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<void>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
};

const allowed = (
  order: PlaceOrderOpts,
  beforeSend: HostAcknowledgedOpening['beforeSend'] = async () => {},
): HostAcknowledgedOpening => ({
  order,
  beforeSend,
  reserve: () => () => {},
});

function fixture(policy?: HostOpeningOrderPolicy) {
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
      positions: [position],
      tickers: [{ symbol, last: 100, mark: 100 }],
      orders: [
        {
          id: 'resting',
          symbol,
          type: OrderType.Limit,
          side: OrderSide.Buy,
          amount: 1,
          remaining: 1,
          filled: 0,
          price: 100,
          reduceOnly: false,
          status: 'open',
        } as Order,
      ],
    }),
  );
  const sent: PlaceOrderOpts[][] = [];
  const intents: (string | undefined)[] = [];
  const send = (orders: PlaceOrderOpts[]) => {
    sent.push(orders.map((order) => ({ ...order })));
    intents.push(capturePlacementIntent()?.id);
    return Promise.resolve([`venue-${sent.length}`]);
  };
  const placeOrder = vi.fn((order: PlaceOrderOpts) => send([order]));
  const placeOrders = vi.fn(send);
  const cancelOrders = vi.fn(async () => {});
  const exchange: HostExchange = {
    name: 'binance',
    capabilities: { enforcesReduceOnly: true },
    store,
    placeOrder,
    placeOrders,
    cancelOrders,
  };
  const host: HostBindings = {
    getExchange: () => exchange,
    getStore: () => store,
    readActiveAccount: () => 'main',
    readActiveSymbol: () => symbol,
    readStreamingAccounts: () => ['main'],
    readAllAccounts: () => [{ name: 'main' }],
    readOrderbook: () => undefined,
    ...(policy ? { openingOrderPolicy: () => policy } : {}),
  };
  return {
    adapter: createCoreAdapter(host),
    host,
    exchange,
    store,
    sent,
    intents,
    placeOrder,
    placeOrders,
    cancelOrders,
  };
}

const policy = (admit: HostOpeningOrderPolicy['admit'], timeoutMs?: number): HostOpeningOrderPolicy => ({
  admit,
  reduceOnlyMarket: () => true,
  ...(timeoutMs === undefined ? {} : { timeoutMs }),
});
const part = (
  kind: OrderPartResult['kind'],
  amount: number,
  outcome: OrderPartResult['outcome'],
  orderIds: string[] = [],
) => ({
  kind,
  amount,
  outcome,
  orderIds,
});

afterEach(() => vi.useRealTimers());

describe('acknowledged program dispatch', () => {
  it('the existing beforeSend contract also dispatches mixed closes before its shared acknowledgement', async () => {
    const ack = deferred();
    const beforeSend = vi.fn(() => ack.promise);
    const reserve = vi.fn(() => vi.fn());
    const f = fixture();
    f.host.admitOpeningOrders = (_account, orders) => ({ orders, beforeSend, reserve });
    const pending = f.adapter.placeOrders([limit(), close(), flip()], 'main');
    expect(f.sent).toEqual([[close()], [close(8)]]);
    expect(reserve).toHaveBeenCalledOnce();
    await vi.waitFor(() => expect(beforeSend).toHaveBeenCalledOnce());
    ack.resolve();
    const result = await pending;
    expect(f.sent.slice(2)).toEqual([[limit()], [{ ...flip(), amount: 7 }]]);
    expect(result.results?.[0].parts[0].outcome).toBe('accepted');
    expect(result.results?.[1].parts[0].outcome).toBe('accepted');
    expect(result.results?.[2].parts.map((part) => [part.kind, part.amount, part.outcome])).toEqual([
      ['closing', 8, 'accepted'],
      ['opening', 7, 'accepted'],
    ]);
    expect(beforeSend).toHaveBeenCalledOnce();
  });

  // review of #4355: the hook admits the opening leg it is about to send, not the unsplit order, and the terms it
  // admits at the send (a size cut, the stop it priced) are the ones that go
  it('hands the existing hook each opening leg after its close, and sends the terms it admits', async () => {
    const f = fixture();
    const admittedSizing = {
      symbol,
      requestedSize: 5,
      sentSize: 3,
      maxLoss: 100,
      currency: 'USDT',
      reason: 'Sized down from 5 to 3.',
    };
    const legs: unknown[] = [];
    f.host.admitOpeningOrders = (_account, orders) => ({
      orders,
      reserve: () => vi.fn(),
      beforeSend: async (opening) => {
        legs.push(...opening);
        return opening.map((leg) => ({ order: { ...leg.order, amount: 3, stopLoss: 110 }, sizing: admittedSizing }));
      },
    });
    const sell: PlaceOrderOpts = { symbol, type: OrderType.Market, side: OrderSide.Sell, amount: 15 };
    const result = await f.adapter.placeOrders([sell], 'main');
    expect(legs).toEqual([{ index: 0, order: { ...sell, amount: 5 } }]);
    expect(f.sent).toEqual([[close(10)], [{ ...sell, amount: 3, stopLoss: 110 }]]);
    expect(result.results?.[0].parts).toEqual([
      part('closing', 10, 'accepted', ['venue-1']),
      { ...part('opening', 3, 'accepted', ['venue-2']), sizing: admittedSizing },
    ]);
  });

  it('sends a flat opening with the stop admitted at the send, and withholds one admitted larger', async () => {
    const f = fixture();
    f.host.admitOpeningOrders = (_account, orders) => ({
      orders,
      reserve: () => vi.fn(),
      beforeSend: async (opening) => opening.map((leg) => ({ order: { ...leg.order, stopLoss: 90 } })),
    });
    await f.adapter.placeOrders([limit()], 'main');
    expect(f.sent).toEqual([[{ ...limit(), stopLoss: 90 }]]);

    const grown = fixture();
    grown.host.admitOpeningOrders = (_account, orders) => ({
      orders,
      reserve: () => vi.fn(),
      beforeSend: async (opening) => opening.map((leg) => ({ order: { ...leg.order, amount: 5 } })),
    });
    const result = await grown.adapter.placeOrders([limit()], 'main');
    expect(grown.sent).toEqual([]);
    expect(result.results?.[0].parts).toEqual([
      { ...part('opening', 2, 'notSent'), error: 'Opening admission changed the order identity or increased its size' },
    ]);
  });

  it('a refusal through the existing hook returns per-order results beside the accepted close', async () => {
    const settle = vi.fn();
    const f = fixture();
    f.host.admitOpeningOrders = (_account, orders) => ({
      orders,
      reserve: () => settle,
      beforeSend: async () => {
        throw new Error('Shared fold refused');
      },
    });
    const result = await f.adapter.placeOrders([limit(), close()], 'main');
    expect(f.sent).toEqual([[close()]]);
    expect(result.results?.[0].parts[0]).toMatchObject({ outcome: 'notSent', error: 'Shared fold refused' });
    expect(result.results?.[1].parts[0].outcome).toBe('accepted');
    expect(settle).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ error: expect.objectContaining({ outcome: 'unknown' }) }),
    );
  });

  it('settles an existing admission for an all-closing batch without awaiting its hook', async () => {
    const settle = vi.fn();
    const reserve = vi.fn(() => settle);
    const beforeSend = vi.fn(() => new Promise<void>(() => {}));
    const f = fixture();
    f.host.admitOpeningOrders = (_account, orders) => ({ orders, reserve, beforeSend });
    const pending = f.adapter.placeOrders([close()], 'main');
    expect(f.sent).toEqual([[close()]]);
    const result = await pending;
    expect(result.results?.[0].parts[0]).toEqual(part('closing', 2, 'accepted', ['venue-1']));
    expect(beforeSend).not.toHaveBeenCalled();
    expect(reserve).toHaveBeenCalledOnce();
    expect(settle).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ error: expect.objectContaining({ outcome: 'unknown' }) }),
    );
  });

  it.each([
    [[], ['entry-b', 'stop-b']],
    [['entry-a', 'stop-a'], ['entry-b']],
  ])('retains a shared reservation when per-order receipts cannot map to original legs: %j / %j', async (a, b) => {
    const settle = vi.fn();
    const f = fixture();
    f.placeOrders.mockResolvedValueOnce(a).mockResolvedValueOnce(b);
    f.host.admitOpeningOrders = (_account, orders) => ({ orders, reserve: () => settle, beforeSend: async () => {} });
    const result = await f.adapter.placeOrders([limit(), limit(3)], 'main');
    expect(result.results?.[0].parts[0].outcome).toBe(a.length ? 'accepted' : 'unknown');
    expect(result.results?.[1].parts[0]).toEqual(part('opening', 3, 'accepted', b));
    expect(settle).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ error: expect.objectContaining({ outcome: 'unknown' }) }),
    );
  });

  it('settles a shared reservation with proven one-ID-per-original-opening receipts', async () => {
    const settle = vi.fn();
    const f = fixture();
    f.host.admitOpeningOrders = (_account, orders) => ({ orders, reserve: () => settle, beforeSend: async () => {} });
    const result = await f.adapter.placeOrders([limit(), limit(3)], 'main');
    expect(settle).toHaveBeenCalledExactlyOnceWith(expect.objectContaining({ ids: ['venue-1', 'venue-2'] }));
    // each original order's own receipt travels with the shared answer
    expect(settle.mock.calls[0][0].results).toEqual(result.results);
  });

  it('keeps an empty individual native receipt unknown and retains its reservation', async () => {
    const settle = vi.fn();
    const f = fixture(policy((orders) => orders.map((order) => ({ ...allowed(order), reserve: () => settle }))));
    f.placeOrders.mockResolvedValueOnce([]);
    const result = await f.adapter.placeOrders([limit()], 'main');
    expect(result.results?.[0].parts[0]).toMatchObject({
      outcome: 'unknown',
      orderIds: [],
      error: 'No order receipt returned; order may still be open',
    });
    expect(settle).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ error: expect.objectContaining({ outcome: 'unknown' }) }),
    );
  });

  it('a synchronous existing admission refusal cannot hold a mixed close or a flip close', async () => {
    const f = fixture();
    f.host.admitOpeningOrders = () => {
      throw new Error('Opening refused');
    };
    const result = await f.adapter.placeOrders([limit(), close(), flip()], 'main');
    expect(f.sent).toEqual([[close()], [close(8)]]);
    expect(result.results?.[0].parts[0]).toMatchObject({ outcome: 'notSent', error: 'Opening refused' });
    expect(result.results?.[2].parts.map((part) => [part.kind, part.outcome])).toEqual([
      ['closing', 'accepted'],
      ['opening', 'notSent'],
    ]);
  });

  it('the existing hook times out without sending late openings or holding the close', async () => {
    vi.useFakeTimers();
    const ack = deferred();
    const settle = vi.fn();
    const f = fixture();
    f.host.admitOpeningOrders = (_account, orders) => ({
      orders,
      reserve: () => settle,
      beforeSend: () => ack.promise,
    });
    const pending = f.adapter.placeOrders([close(), limit()], 'main');
    expect(f.sent).toEqual([[close()]]);
    await vi.advanceTimersByTimeAsync(5_000);
    const result = await pending;
    expect(result.results?.[1].parts[0]).toMatchObject({
      outcome: 'notSent',
      error: 'Opening acknowledgement timed out; order not sent',
    });
    ack.resolve();
    await Promise.resolve();
    expect(f.sent).toEqual([[close()]]);
    expect(settle).toHaveBeenCalledOnce();
  });

  it('dispatches closes immediately while each opening waits, and reports each input through the proxy', async () => {
    const ack = deferred();
    const settle = vi.fn();
    const reserve = vi.fn(() => settle);
    const admit = vi.fn((orders: readonly PlaceOrderOpts[]) =>
      orders.map((order) => ({ ...allowed(order, () => ack.promise), reserve })),
    );
    const f = fixture(policy(admit));
    const pending = new InProcessProxy(f.adapter).callWrite('placeOrders', [
      [
        { ...limit(), account: 'main' },
        { ...close(), account: 'main' },
        { ...limit(3), account: 'main' },
      ],
    ]);
    expect(f.sent).toEqual([[close()]]);
    expect(admit).toHaveBeenCalledWith([limit(), limit(3)]);
    expect(reserve).toHaveBeenCalledTimes(2);
    await f.adapter.cancelOrder('resting', { account: 'main' });
    expect(f.cancelOrders).toHaveBeenCalledOnce();
    expect(f.sent).toHaveLength(1);
    ack.resolve();
    await expect(pending).resolves.toEqual({
      orderIds: ['venue-2', 'venue-1', 'venue-3'],
      results: [
        { index: 0, parts: [part('opening', 2, 'accepted', ['venue-2'])] },
        { index: 1, parts: [part('closing', 2, 'accepted', ['venue-1'])] },
        { index: 2, parts: [part('opening', 3, 'accepted', ['venue-3'])] },
      ],
    });
    expect(settle.mock.calls.map(([value]) => value.ids)).toEqual([['venue-2'], ['venue-3']]);
  });

  it('retains an accepted close when synchronous admission refuses the openings', async () => {
    const f = fixture(
      policy(() => {
        throw new Error('No stop is available');
      }),
    );
    const pending = f.adapter.placeOrders([limit(), close()], 'main');
    expect(f.sent).toEqual([[close()]]);
    await expect(pending).resolves.toMatchObject({
      orderIds: ['venue-1'],
      results: [
        { index: 0, parts: [{ ...part('opening', 2, 'notSent'), error: 'No stop is available' }] },
        { index: 1, parts: [part('closing', 2, 'accepted', ['venue-1'])] },
      ],
    });
  });

  it.each(['refusal', 'error'] as const)('an acknowledgement %s withholds only that opening', async (kind) => {
    const failure = Object.assign(new Error(kind === 'refusal' ? 'Opening exceeds max loss' : 'Record unavailable'), {
      outcome: 'unknown',
    });
    const settle = vi.fn();
    const f = fixture(
      policy((orders) =>
        orders.map((order, i) => ({
          ...allowed(order, async () => {
            if (i === 0) throw failure;
          }),
          reserve: () => settle,
        })),
      ),
    );
    const pending = f.adapter.placeOrders([limit(), close(), limit(3)], 'main');
    expect(f.sent).toEqual([[close()]]);
    const result = await pending;
    expect(result.results?.[0].parts).toEqual([{ ...part('opening', 2, 'notSent'), error: failure.message }]);
    expect(result.results?.[1].parts).toEqual([part('closing', 2, 'accepted', ['venue-1'])]);
    expect(result.results?.[2].parts).toEqual([part('opening', 3, 'accepted', ['venue-2'])]);
    expect(settle).toHaveBeenCalledTimes(2);
    expect(settle).toHaveBeenCalledWith({
      error: expect.objectContaining({ outcome: 'notSent', message: failure.message }),
    });
  });

  it('times out a hung hook, aborts it and never sends after a late acknowledgement', async () => {
    vi.useFakeTimers();
    const ack = deferred();
    const settle = vi.fn();
    let signal: AbortSignal | undefined;
    const f = fixture(
      policy(
        (orders) =>
          orders.map((order) => ({
            ...allowed(order, (incoming) => {
              signal = incoming;
              return ack.promise;
            }),
            reserve: () => settle,
          })),
        25,
      ),
    );
    const pending = f.adapter.placeOrders([limit(), close()], 'main');
    expect(f.sent).toEqual([[close()]]);
    await vi.advanceTimersByTimeAsync(25);
    const result = await pending;
    expect(signal?.aborted).toBe(true);
    expect(result.results?.[0].parts).toEqual([
      { ...part('opening', 2, 'notSent'), error: 'Opening acknowledgement timed out; order not sent' },
    ]);
    expect(result.results?.[1].parts[0].outcome).toBe('accepted');
    ack.resolve();
    await Promise.resolve();
    expect(f.sent).toEqual([[close()]]);
    expect(settle).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ error: expect.objectContaining({ outcome: 'notSent' }) }),
    );
    expect(vi.getTimerCount()).toBe(0);
  });

  it('sends a flip close as reduce-only without entry brackets, then its opening after acknowledgement', async () => {
    const ack = deferred();
    const admit = vi.fn((orders: readonly PlaceOrderOpts[]) =>
      orders.map((order) => allowed(order, () => ack.promise)),
    );
    const f = fixture(policy(admit));
    const pending = f.adapter.placeOrders([flip()], 'main');
    expect(f.sent).toEqual([[close(10)]]);
    expect(admit).toHaveBeenCalledWith([{ ...flip(), amount: 5 }]);
    ack.resolve();
    await expect(pending).resolves.toEqual({
      orderIds: ['venue-1', 'venue-2'],
      results: [
        {
          index: 0,
          parts: [part('closing', 10, 'accepted', ['venue-1']), part('opening', 5, 'accepted', ['venue-2'])],
        },
      ],
    });
    expect(f.sent[1]).toEqual([{ ...flip(), amount: 5 }]);
  });

  it('reports a refused flip opening beside its already dispatched close', async () => {
    const f = fixture(
      policy((orders) =>
        orders.map((order) =>
          allowed(order, async () => {
            throw new Error('No opening fits');
          }),
        ),
      ),
    );
    const result = await f.adapter.placeOrders([flip()], 'main');
    expect(f.sent).toEqual([[close(10)]]);
    expect(result.results?.[0].parts).toEqual([
      part('closing', 10, 'accepted', ['venue-1']),
      { ...part('opening', 5, 'notSent'), error: 'No opening fits' },
    ]);
  });

  it('gives a later opposite market order no closing credit already sent by this batch', async () => {
    const ack = deferred();
    const admit = vi.fn((orders: readonly PlaceOrderOpts[]) =>
      orders.map((order) => allowed(order, () => ack.promise)),
    );
    const f = fixture(policy(admit));
    const pending = f.adapter.placeOrders([close(8), flip()], 'main');
    expect(f.sent).toEqual([[close(8)], [close(2)]]);
    expect(admit).toHaveBeenCalledWith([{ ...flip(), amount: 13 }]);
    ack.resolve();
    await pending;
  });

  it('does not give resting opposite entries the market close exemption', async () => {
    const ack = deferred();
    const f = fixture(policy((orders) => orders.map((order) => allowed(order, () => ack.promise))));
    const pending = f.adapter.placeOrders([{ ...limit(), side: OrderSide.Sell }], 'main');
    expect(f.sent).toEqual([]);
    ack.resolve();
    await pending;
  });

  it.each([OrderType.StopLoss, OrderType.TakeProfit, OrderType.TrailingStopLoss])(
    'a sized non-reduce-only %s waits for acknowledgement and respects refusal',
    async (type) => {
      const ack = deferred();
      const admit = vi.fn((orders: readonly PlaceOrderOpts[]) =>
        orders.map((order) => allowed(order, () => ack.promise)),
      );
      const f = fixture(policy(admit));
      const stop = { ...limit(), type, reduceOnly: false };
      const pending = f.adapter.placeOrders([stop, close()], 'main');
      expect(f.sent).toEqual([[close()]]);
      expect(admit).toHaveBeenCalledWith([stop]);
      ack.reject(new Error('Stop opening refused'));
      const result = await pending;
      expect(f.sent).toEqual([[close()]]);
      expect(result.results?.[0].parts[0]).toMatchObject({
        kind: 'opening',
        outcome: 'notSent',
        error: 'Stop opening refused',
      });
    },
  );

  it.each([OrderType.StopLoss, OrderType.TakeProfit, OrderType.TrailingStopLoss])(
    'a zero-sized full-position %s bypasses opening admission',
    async (type) => {
      const admit = vi.fn(() => {
        throw new Error('must not gate closes');
      });
      const f = fixture(policy(admit));
      const stop = { ...limit(0), type };
      const pending = f.adapter.placeOrders([stop], 'main');
      expect(f.sent).toEqual([[stop]]);
      expect(admit).not.toHaveBeenCalled();
      expect((await pending).results?.[0].parts[0]).toEqual(part('closing', 0, 'accepted', ['venue-1']));
    },
  );

  it('an invalid opening does not prevent later valid closes', async () => {
    const f = fixture(policy((orders) => orders.map((order) => allowed(order))));
    const result = await f.adapter.placeOrders([limit(NaN), close()], 'main');
    expect(f.sent).toEqual([[close()]]);
    expect(result.results?.[0].parts[0].outcome).toBe('notSent');
    expect(result.results?.[1].parts[0].outcome).toBe('accepted');
  });

  it('close-only calls do not consult admission or construct an acknowledgement timer', async () => {
    vi.useFakeTimers();
    const admit = vi.fn(() => {
      throw new Error('must not gate closes');
    });
    const f = fixture(policy(admit));
    const pending = f.adapter.placeOrders([close()], 'main');
    expect(f.sent).toEqual([[close()]]);
    expect(admit).not.toHaveBeenCalled();
    await pending;
    expect(vi.getTimerCount()).toBe(0);
  });

  it('an ordinary market closer goes immediately as reduce-only without consulting admission', async () => {
    const admit = vi.fn(() => {
      throw new Error('must not gate closes');
    });
    const f = fixture(policy(admit));
    const pending = f.adapter.placeOrders(
      [{ symbol, type: OrderType.Market, side: OrderSide.Sell, amount: 8 }],
      'main',
    );
    expect(f.sent).toEqual([[close(8)]]);
    expect(admit).not.toHaveBeenCalled();
    await expect(pending).resolves.toMatchObject({
      results: [{ index: 0, parts: [part('closing', 8, 'accepted', ['venue-1'])] }],
    });
  });

  it('retains venue uncertainty and known child IDs on its own part', async () => {
    const f = fixture(policy((orders) => orders.map((order) => allowed(order))));
    f.placeOrders.mockRejectedValueOnce(
      Object.assign(new Error('Reply lost; close may still be open'), {
        outcome: 'unknown',
        partialOrderIds: ['known-child'],
      }),
    );
    const result = await f.adapter.placeOrders([close(), limit()], 'main');
    expect(result.results?.[0].parts).toEqual([
      { ...part('closing', 2, 'unknown', ['known-child']), error: 'Reply lost; close may still be open' },
    ]);
    expect(result.results?.[1].parts[0].outcome).toBe('accepted');
    expect(result.orderIds).toEqual(['known-child', 'venue-1']);
  });

  it('tells the observer what the write threw, each order’s result, and an unconfirmed part behind a refused one', async () => {
    const refused = Object.assign(new Error('Too small'), { outcome: 'notSent' });
    const lost = Object.assign(new Error('Timed out'), { outcome: 'unknown' });
    for (const [errors, outcome] of [
      [[refused, lost], 'unknown'],
      [[refused, refused], undefined],
    ] as const) {
      const f = fixture({ reduceOnlyMarket: () => true, admit: (orders) => orders.map((order) => allowed(order)) });
      const onWrite = vi.fn();
      for (const error of errors) f.exchange.placeOrders.mockRejectedValueOnce(error);
      const result = await createCoreAdapter({ ...f.host, onWrite }).placeOrders([limit(), limit(3), limit(4)], 'main');
      expect(onWrite).toHaveBeenCalledOnce();
      const event = onWrite.mock.calls[0][0];
      expect(event).toMatchObject({ ok: false, error: 'Too small', orderIds: ['venue-1'], results: result.results });
      expect(event.failure).toBe(refused);
      expect(event.outcome).toBe(outcome);
      expect(event.results.map((row: { parts: OrderPartResult[] }) => row.parts[0].outcome)).toEqual([
        'notSent',
        outcome ?? 'notSent',
        'accepted',
      ]);
    }
  });

  it.each(['placeOrder', 'placeOrders'] as const)(
    '%s reports an accepted order as accepted, with its IDs, when settling its reservation fails',
    async (method) => {
      const f = fixture();
      const failure = new Error('Reservation is gone');
      const settle = vi.fn(() => {
        throw failure;
      });
      f.host.admitOpeningOrders = (_account, orders) => ({ orders, reserve: () => settle });
      const onWrite = vi.fn();
      const adapter = createCoreAdapter({ ...f.host, onWrite });
      const sent =
        method === 'placeOrder' ? adapter.placeOrder(limit(), 'main') : adapter.placeOrders([limit()], 'main');
      expect((await sent).orderIds).toEqual(['venue-1']);
      expect(settle).toHaveBeenCalledExactlyOnceWith({ ids: ['venue-1'] });
      expect(onWrite).toHaveBeenCalledOnce();
      expect(onWrite.mock.calls[0][0]).toMatchObject({
        method,
        ok: true,
        orderIds: ['venue-1'],
        error: 'Reservation is gone',
        failure,
      });
    },
  );

  describe.each(['plain', 'policy', 'admission'] as const)('a failed send whose settling fails too, %s', (through) => {
    it.each(['placeOrder', 'placeOrders'] as const)('%s keeps the error of the send', async (method) => {
      const lost = new Error('socket closed');
      const settle = vi.fn(() => {
        throw Object.assign(new Error('Reservation is gone'), { outcome: 'rejected' });
      });
      const f = fixture(
        through === 'policy'
          ? policy((orders) => orders.map((order) => ({ ...allowed(order), reserve: () => settle })))
          : undefined,
      );
      if (through !== 'policy')
        f.host.admitOpeningOrders = (_account, orders) => ({
          orders,
          reserve: () => settle,
          ...(through === 'admission' && { beforeSend: async () => {} }),
        });
      f[method].mockRejectedValueOnce(lost);
      const onWrite = vi.fn();
      const adapter = createCoreAdapter({ ...f.host, onWrite });
      const sent =
        method === 'placeOrder' ? adapter.placeOrder(limit(), 'main') : adapter.placeOrders([limit()], 'main');
      if (through === 'plain' || method === 'placeOrder') await expect(sent).rejects.toBe(lost);
      else expect((await sent).orderIds).toEqual([]);

      expect(settle).toHaveBeenCalledOnce();
      expect(onWrite).toHaveBeenCalledOnce();
      const event = onWrite.mock.calls[0][0];
      expect(event).toMatchObject({ ok: false, error: 'socket closed', settlingError: 'Reservation is gone' });
      expect(event.failure).toBe(lost);
      expect(event.outcome).toBe(through === 'plain' ? undefined : 'unknown');
    });
  });

  describe.each(['policy', 'admission'] as const)('a single order through the %s', (through) => {
    const placeOne = async (error: Error) => {
      const f = fixture(through === 'policy' ? policy((orders) => orders.map((order) => allowed(order))) : undefined);
      if (through === 'admission')
        f.host.admitOpeningOrders = (_account, orders) => ({
          orders,
          reserve: () => () => {},
          beforeSend: async () => {},
        });
      f.placeOrder.mockRejectedValueOnce(error);
      const onWrite = vi.fn();
      await expect(createCoreAdapter({ ...f.host, onWrite }).placeOrder(limit(), 'main')).rejects.toBe(error);
      expect(onWrite).toHaveBeenCalledOnce();
      return onWrite.mock.calls[0][0];
    };

    it.each([
      ['a dropped connection', new Error('socket closed')],
      ['a timeout', Object.assign(new Error('Request timed out'), { name: 'TimeoutError' })],
    ])('a lost answer is reported as unknown: %s', async (_label, error) => {
      const event = await placeOne(error);
      expect(event).toMatchObject({ ok: false, outcome: 'unknown', error: error.message, orderIds: [] });
      expect(event.failure).toBe(error);
      expect(event.results[0].parts).toMatchObject([{ kind: 'opening', outcome: 'unknown' }]);
    });

    it('a refusal keeps its own outcome', async () => {
      const event = await placeOne(Object.assign(new Error('Too small'), { outcome: 'rejected' }));
      expect(event).toMatchObject({ ok: false, error: 'Too small' });
      expect(event).not.toHaveProperty('outcome');
      expect(event.results[0].parts).toMatchObject([{ outcome: 'rejected' }]);
    });
  });

  it('owner replacement withholds openings without discarding an earlier close receipt', async () => {
    const ack = deferred();
    const f = fixture(policy((orders) => orders.map((order) => allowed(order, () => ack.promise))));
    const pending = f.adapter.placeOrders([close(), limit()], 'main');
    const successor = { ...f.exchange, placeOrders: vi.fn(async () => ['wrong-owner']) };
    f.host.getExchange = () => successor;
    ack.resolve();
    const result = await pending;
    expect(result.results?.[0].parts[0]).toEqual(part('closing', 2, 'accepted', ['venue-1']));
    expect(result.results?.[1].parts[0]).toMatchObject({ outcome: 'notSent', error: 'Account changed before send' });
    expect(successor.placeOrders).not.toHaveBeenCalled();
  });

  it.each(['single', 'batch'] as const)(
    'retains distinct caller placement identities through a %s flip wait',
    async (kind) => {
      const id = '019a9b43-1000-7000-8000-000000000001';
      const f = fixture(
        policy((orders) =>
          orders.map((order) =>
            allowed(order, async () => {
              await Promise.resolve();
            }),
          ),
        ),
      );
      await runWithPlacementIntent(id, () =>
        kind === 'single' ? f.adapter.placeOrder(flip(), 'main') : f.adapter.placeOrders([flip()], 'main'),
      );
      // Capture the timestamp from the shared parser instead of inferring UUID encoding in this fixture.
      const captured = runWithPlacementIntent(id, () => capturePlacementIntent()!);
      expect(f.intents).toEqual([
        placementLegIntent(captured, 'order:0:closing').id,
        placementLegIntent(captured, 'order:0:opening').id,
      ]);
      expect(capturePlacementIntent()).toBeUndefined();
    },
  );

  it('a failed single opening keeps its original refusal as a rejected promise', async () => {
    const failure = new Error('No stop available');
    const f = fixture(
      policy((orders) =>
        orders.map((order) =>
          allowed(order, async () => {
            throw failure;
          }),
        ),
      ),
    );
    await expect(f.adapter.placeOrder(limit(), 'main')).rejects.toBe(failure);
    expect(f.sent).toEqual([]);
  });

  it('reports the admitted size and sizing reason when a capped opening is withheld', async () => {
    const sizing = {
      symbol,
      requestedSize: 2,
      sentSize: 0.5,
      maxLoss: 100,
      currency: 'USDT',
      reason: 'Sized down to 0.5',
    };
    const f = fixture(
      policy((orders) =>
        orders.map((order) => ({
          ...allowed({ ...order, amount: 0.5 }, async () => {
            throw new Error('Fold unavailable');
          }),
          sizing,
        })),
      ),
    );
    const result = await f.adapter.placeOrders([limit(), close()], 'main');
    expect(result.results?.[0].parts).toEqual([
      { ...part('opening', 0.5, 'notSent'), error: 'Fold unavailable', sizing },
    ]);
    expect(f.sent).toEqual([[close()]]);
  });

  it('rejects a noncanonical host size without withholding a valid sibling opening or close', async () => {
    const f = fixture(
      policy((orders) => orders.map((order, i) => allowed({ ...order, amount: i === 0 ? 0.54 : order.amount }))),
    );
    const result = await f.adapter.placeOrders([limit(), close(), limit(3)], 'main');
    expect(result.results?.[0].parts[0]).toMatchObject({
      outcome: 'notSent',
      error: 'Opening admission returned an unrounded order',
    });
    expect(result.results?.[1].parts[0].outcome).toBe('accepted');
    expect(result.results?.[2].parts[0].outcome).toBe('accepted');
    expect(f.sent).toEqual([[close()], [limit(3)]]);
  });

  // review of #4355 at 29b47fe9: a host's lot arithmetic leaves float noise, and the close has already gone
  it('sends a host size that differs from its part only by float noise, rounded', async () => {
    const f = fixture(policy((orders) => orders.map((order) => allowed({ ...order, amount: 3 * 0.1 }))));
    const result = await f.adapter.placeOrders([limit(0.3), close()], 'main');
    expect(result.results?.[0].parts[0].outcome).toBe('accepted');
    expect(f.sent).toEqual([[close()], [limit(0.3)]]);
  });

  // review of #4355 at f5f80306: subtracting a large close from its order leaves far more than float noise
  it('opens exactly the part a batch admission left at its size, beside a large close', async () => {
    const f = fixture();
    f.host.admitOpeningOrders = (_account, orders) => ({ orders, reserve: () => () => {}, beforeSend: async () => {} });
    // 1e9 + 0.1 - 1e9 is 0.10000002384185791
    f.host.classifyExposure = () => ({
      reducingSize: 1_000_000_000,
      openingSize: 0.1,
      openingSide: 'long',
      unknown: false,
    });
    const result = await f.adapter.placeOrders([limit(1_000_000_000.1)], 'main');
    expect(result.results?.[0].parts.map((p) => [p.kind, p.outcome])).toEqual([
      ['closing', 'accepted'],
      ['opening', 'accepted'],
    ]);
  });

  // review of #4355 at f8d62d42: one more lot is an increase at any size, noise in a split part is not
  it('refuses one more lot however large the order, and sends a noisy split part as its lot', async () => {
    const grown = fixture(policy((orders) => orders.map((order) => allowed({ ...order, amount: order.amount + 0.1 }))));
    const refused = await grown.adapter.placeOrders([limit(1_000_000_000)], 'main');
    expect(refused.results?.[0].parts[0]).toMatchObject({ outcome: 'notSent' });
    expect(grown.sent).toEqual([]);
    // review of eac8974b: a sliver above the part is no noise either, whatever the order's size
    const sliver = fixture(
      policy((orders) => orders.map((order) => allowed({ ...order, amount: order.amount + 1e-8 }))),
    );
    const refusedSliver = await sliver.adapter.placeOrders([limit(20_000)], 'main');
    expect(refusedSliver.results?.[0].parts[0]).toMatchObject({ outcome: 'notSent' });
    expect(sliver.sent).toEqual([]);

    const f = fixture();
    f.host.admitOpeningOrders = (_account, orders) => ({ orders, reserve: () => () => {}, beforeSend: async () => {} });
    f.host.classifyExposure = () => ({
      reducingSize: 10_000_000,
      openingSize: 0.09999999962747097,
      openingSide: 'long',
      unknown: false,
    });
    const result = await f.adapter.placeOrders([limit(10_000_000.1)], 'main');
    expect(result.results?.[0].parts.map((p) => [p.kind, p.outcome, p.amount])).toEqual([
      ['closing', 'accepted', 10_000_000],
      ['opening', 'accepted', 0.1],
    ]);
  });

  // review of #4355 at 19d7d6a2: a fraction of a lot is not noise, and is never rounded up
  it('withholds an opening whose split part is off the lot rather than rounding it up', async () => {
    const f = fixture();
    f.host.admitOpeningOrders = (_account, orders) => ({ orders, reserve: () => () => {}, beforeSend: async () => {} });
    f.host.classifyExposure = () => ({ reducingSize: 0.35, openingSize: 1.65, openingSide: 'long', unknown: false });
    const result = await f.adapter.placeOrders([limit(2)], 'main');
    expect(result.results?.[0].parts.map((p) => [p.kind, p.outcome])).toEqual([
      ['closing', 'accepted'],
      ['opening', 'notSent'],
    ]);
  });

  it('retains an accepted receipt and settles once if its reservation publication throws', async () => {
    const settle = vi.fn(() => {
      throw new Error('Ledger publication failed');
    });
    const f = fixture(policy((orders) => orders.map((order) => ({ ...allowed(order), reserve: () => settle }))));
    const result = await f.adapter.placeOrders([limit()], 'main');
    expect(result.results?.[0].parts).toEqual([
      {
        ...part('opening', 2, 'accepted', ['venue-1']),
        error: 'Order accepted; reservation settlement failed: Ledger publication failed',
      },
    ]);
    expect(settle).toHaveBeenCalledOnce();
    expect(f.sent).toHaveLength(1);
  });

  it('one stalled acknowledgement does not hold another opening after its own acknowledgement', async () => {
    const slow = deferred();
    const fast = deferred();
    const f = fixture(
      policy((orders) => orders.map((order, i) => allowed(order, () => (i === 0 ? slow.promise : fast.promise)))),
    );
    const pending = f.adapter.placeOrders([limit(), close(), limit(3)], 'main');
    fast.resolve();
    await vi.waitFor(() => expect(f.sent).toEqual([[close()], [limit(3)]]));
    slow.resolve();
    await pending;
    expect(f.sent).toEqual([[close()], [limit(3)], [limit()]]);
  });

  it.each(['absent', 'off'] as const)(
    'with policy %s, preserves master batch bytes, dispatch timing and aggregate receipt',
    async (mode) => {
      const f = fixture();
      if (mode === 'off') f.host.openingOrderPolicy = () => undefined;
      const orders = [limit(2.09), close(), flip()];
      const pending = f.adapter.placeOrders(orders, 'main');
      expect(JSON.stringify(f.sent)).toBe(JSON.stringify([[limit(2), close(), flip()]]));
      expect(f.placeOrders).toHaveBeenCalledOnce();
      expect(f.placeOrder).not.toHaveBeenCalled();
      expect(JSON.stringify(await pending)).toBe('{"orderIds":["venue-1"]}');
    },
  );
});
